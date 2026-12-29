//! 智邦接入网关：把智邦的 OpenAPI 与逆向接口收敛成一个本地进程。
//!
//! 主系统（销售开单）只与本进程交互，不再直接访问智邦。

mod cache;
mod config;
mod contracts;
mod crypto;
mod error;
mod fields;
mod invoice_types;
mod logistics;
mod routes;
mod schemes;
mod session;
mod shipping;
mod singleflight;
mod upstream;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

pub use crate::config::Config;
use crate::fields::FieldOptions;
use crate::logistics::Logistics;
use crate::schemes::{Mirror, Syncer};
use crate::session::SessionManager;
use crate::upstream::Upstream;

#[tokio::main]
async fn main() -> Result<()> {
    if cfg!(feature = "shipping-readonly") {
        let contract = std::env::args()
            .skip(1)
            .eq(["--shipping-readonly", "--contract-loopback"]);
        anyhow::ensure!(
            contract || std::env::args().skip(1).eq(["--shipping-readonly"]),
            "只读构建参数无效"
        );
        return shipping::readonly::run(contract).await;
    }
    anyhow::ensure!(
        !std::env::args().any(|arg| arg == "--shipping-readonly"),
        "需要 shipping-readonly 构建"
    );
    // 容器是 scratch，没有 shell 也没有 curl，HEALTHCHECK 直接调这个子命令。
    if std::env::args().skip(1).any(|arg| arg == "--healthcheck") {
        std::process::exit(run_healthcheck());
    }

    let shipping_simulator_requested = std::env::args()
        .skip(1)
        .any(|arg| arg == "--shipping-simulator");
    #[cfg(not(feature = "shipping-simulator"))]
    if shipping_simulator_requested {
        anyhow::bail!(
            "当前二进制未启用 shipping-simulator 特性，不能启动离线收货地址模拟器；请用 `cargo build --features shipping-simulator` 构建隔离回环二进制"
        );
    }
    #[allow(unused_mut)]
    let mut cfg = Config::from_env()?;
    #[cfg(feature = "shipping-simulator")]
    if shipping_simulator_requested {
        anyhow::ensure!(
            is_loopback_base_url(&cfg.base_url) && cfg.bind.parse::<std::net::SocketAddr>().is_ok_and(|a| a.ip().is_loopback()),
            "--shipping-simulator 仅允许 ZB_BASE_URL 指向本机回环 mock（127.0.0.1/::1，ZB_BIND 也须为回环地址），禁止连接真实智邦实例"
        );
        cfg.enable_shipping_simulator();
    }
    let cfg = Arc::new(cfg);
    init_logging(&cfg);
    #[cfg(feature = "shipping-simulator")]
    if shipping_simulator_requested {
        tracing::warn!(
            target: "bridge",
            "离线收货地址模拟器已启用（--shipping-simulator，仅限隔离回环联调；禁止连接真实上游）"
        );
    }

    let builder = reqwest::Client::builder();
    let builder = if cfg.shipping_simulator() {
        builder
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
    } else {
        builder
    };
    let http = builder
        .timeout(cfg.http_timeout)
        .pool_idle_timeout(Duration::from_secs(90))
        .user_agent("zhibang-bridge/0.1")
        .build()
        .context("构建 HTTP 客户端失败")?;

    let session = Arc::new(SessionManager::new(cfg.clone(), http.clone()));
    // 合同明细写入账号：只在配置了 ZB_SAVE_USER 时创建，读接口仍用 ZB_WEB_USER。
    let save_session = cfg.save_credentials().map(|(user, password)| {
        Arc::new(SessionManager::with_credentials(
            cfg.clone(),
            http.clone(),
            user,
            password,
        ))
    });
    let upstream = Arc::new(Upstream::new(cfg.clone(), http, session));
    // 字段下拉选项：只读合同添加页，整页缓存；启动时不预热。
    let fields = Arc::new(FieldOptions::new(cfg.clone(), upstream.clone()));
    // 物流公司列表：只读「设置物流公司」页 + ?jax=zb 回调，同样整列表缓存 + 单飞。
    let logistics = Arc::new(Logistics::new(cfg.clone(), upstream.clone()));
    let mirror = Mirror::new(&cfg.state_dir);
    if let Err(err) = mirror.load_from_disk().await {
        tracing::warn!(error = %format!("{err:#}"), "载入本地镜像失败，将从空镜像启动");
    }
    let syncer = Arc::new(Syncer::new(cfg.clone(), upstream.clone(), mirror.clone()));

    let state = Arc::new(routes::AppState {
        cfg: cfg.clone(),
        upstream,
        syncer: syncer.clone(),
        save_session,
        fields,
        logistics,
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
        contract_save = cfg.save_credentials().is_some(),
        cache_ttl_s = cfg.forward_cache_ttl.as_secs(),
        field_options_ttl_s = cfg.field_options_ttl.as_secs(),
        logistics_ttl_s = cfg.logistics_ttl.as_secs(),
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

fn is_loopback_base_url(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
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

/// 探活：连自己的 /healthz，200 退出码 0，其余一律 1。
///
/// 不加载 `Config`——探活不该因为缺 `ZB_BASE_URL` 之类的配置就报错。
fn run_healthcheck() -> i32 {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;

    let bind = std::env::var("ZB_BIND").unwrap_or_else(|_| "127.0.0.1:8099".to_string());
    let addr = healthcheck_addr(&bind);
    let Ok(mut addrs) = addr.to_socket_addrs() else {
        return 1;
    };
    let Some(target) = addrs.next() else {
        return 1;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&target, Duration::from_secs(3)) else {
        return 1;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    if stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return 1;
    }
    let mut head = [0u8; 16];
    match stream.read(&mut head) {
        Ok(n) if n >= 12 && head.starts_with(b"HTTP/1.1 200") => 0,
        Ok(n) if n >= 12 && head.starts_with(b"HTTP/1.0 200") => 0,
        _ => 1,
    }
}

/// 把 `ZB_BIND` 归一成回环地址：容器里监听 `0.0.0.0:8099`，探活要连 `127.0.0.1:8099`。
fn healthcheck_addr(bind: &str) -> String {
    let port = bind
        .rsplit(':')
        .next()
        .filter(|port| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or("8099");
    format!("127.0.0.1:{port}")
}

#[cfg(test)]
mod tests {
    use super::{healthcheck_addr, is_loopback_base_url};

    #[test]
    fn healthcheck_addr_always_targets_loopback() {
        assert_eq!(healthcheck_addr("0.0.0.0:8099"), "127.0.0.1:8099");
        assert_eq!(healthcheck_addr("127.0.0.1:9000"), "127.0.0.1:9000");
        assert_eq!(healthcheck_addr("[::]:8099"), "127.0.0.1:8099");
    }

    #[test]
    fn shipping_simulator_flag_only_accepts_loopback_base_url() {
        assert!(is_loopback_base_url("http://127.0.0.1:9"));
        assert!(is_loopback_base_url("http://127.0.0.1:9/"));
        assert!(!is_loopback_base_url("http://localhost:8080"));
        assert!(!is_loopback_base_url("http://127.0.0.1:9@example.test"));
        assert!(is_loopback_base_url("https://[::1]:8443/base"));
        assert!(!is_loopback_base_url("http://192.168.2.49:2022"));
        assert!(!is_loopback_base_url("https://erp.example.com"));
        assert!(!is_loopback_base_url("http://localhost.evil.test"));
    }

    #[test]
    fn healthcheck_addr_falls_back_when_bind_is_unusable() {
        assert_eq!(healthcheck_addr("garbage"), "127.0.0.1:8099");
        assert_eq!(healthcheck_addr(""), "127.0.0.1:8099");
        assert_eq!(healthcheck_addr("0.0.0.0:"), "127.0.0.1:8099");
    }
}
