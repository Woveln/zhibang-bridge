//! 智邦接入网关：把智邦的 OpenAPI 与逆向接口收敛成一个本地进程。
//!
//! 主系统（销售开单）只与本进程交互，不再直接访问智邦。

mod cache;
mod config;
mod crypto;
mod error;
mod routes;
mod schemes;
mod session;
mod upstream;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

pub use crate::config::Config;
use crate::schemes::{Mirror, Syncer};
use crate::session::SessionManager;
use crate::upstream::Upstream;

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = Arc::new(Config::from_env()?);
    init_logging(&cfg);

    let http = reqwest::Client::builder()
        .timeout(cfg.http_timeout)
        .pool_idle_timeout(Duration::from_secs(90))
        .user_agent("zhibang-bridge/0.1")
        .build()
        .context("构建 HTTP 客户端失败")?;

    let session = Arc::new(SessionManager::new(cfg.clone(), http.clone()));
    let upstream = Arc::new(Upstream::new(cfg.clone(), http, session));
    let mirror = Mirror::new(&cfg.state_dir);
    if let Err(err) = mirror.load_from_disk().await {
        tracing::warn!(error = %format!("{err:#}"), "载入本地镜像失败，将从空镜像启动");
    }
    let syncer = Arc::new(Syncer::new(cfg.clone(), upstream.clone(), mirror.clone()));

    let state = Arc::new(routes::AppState {
        cfg: cfg.clone(),
        upstream,
        syncer: syncer.clone(),
        started: std::time::Instant::now(),
    });

    spawn_sync_loop(syncer.clone(), cfg.clone());

    let app = routes::router(state);
    let listener = TcpListener::bind(&cfg.bind)
        .await
        .with_context(|| format!("监听 {} 失败", cfg.bind))?;

    tracing::info!(
        target: "bridge",
        version = env!("CARGO_PKG_VERSION"),
        bind = %cfg.bind,
        base_url = %cfg.base_url,
        account = %session_account(&cfg),
        openapi_identity = cfg.has_api_credentials(),
        cache_ttl_s = cfg.forward_cache_ttl.as_secs(),
        "智邦接入网关已启动"
    );
    for (method, path) in routes::route_list() {
        tracing::info!(target: "bridge", "  {method:<4} {path}");
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP 服务异常退出")?;
    Ok(())
}

fn session_account(cfg: &Config) -> String {
    let chars: Vec<char> = cfg.web_user.chars().collect();
    let keep: String = chars.iter().take(2).collect();
    format!("{keep}***")
}

fn init_logging(cfg: &Config) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,zhibang_bridge=debug"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .with_thread_ids(false);
    if cfg.log_json {
        builder.json().init();
    } else {
        builder.compact().init();
    }
}

fn spawn_sync_loop(syncer: Arc<Syncer>, cfg: Arc<Config>) {
    tokio::spawn(async move {
        match syncer.refresh("startup").await {
            Ok(summary) => tracing::info!(
                target: "mirror",
                schemes = summary.schemes,
                duration_ms = summary.duration_ms,
                "启动刷新完成"
            ),
            Err(err) => {
                tracing::warn!(error = %format!("{err:#}"), "启动刷新失败，继续使用本地镜像")
            }
        }

        if cfg.scheme_sync_interval.is_zero() {
            tracing::info!(target: "mirror", "定时刷新已关闭（ZB_SCHEME_SYNC_SECONDS=0）");
            return;
        }
        let mut ticker = tokio::time::interval(cfg.scheme_sync_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // 第一次立即触发，启动刷新已经做过
        loop {
            ticker.tick().await;
            if let Err(err) = syncer.refresh("interval").await {
                tracing::warn!(error = %format!("{err:#}"), "定时刷新失败，保留旧镜像");
            }
        }
    });
}

async fn shutdown_signal() {
    // 容器里 docker stop 发的是 SIGTERM，只等 Ctrl-C 会让进程在 10 秒后被 SIGKILL。
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "注册 SIGTERM 失败，只响应 Ctrl-C");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    tracing::info!(target: "bridge", "收到退出信号，正在关闭");
}
