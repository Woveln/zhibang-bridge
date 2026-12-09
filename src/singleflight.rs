//! 只读逆向数据的通用缓存层：TTL + 单飞（single-flight）+ stale 回退。
//!
//! 抓取放在 `tokio::spawn` 的独立任务里完成：请求 handler 被客户端断连丢弃时，
//! 抓取任务仍会跑完，并在锁内复位 `inflight`、`send` 通知等待方——不会出现
//! 「领队被取消 → inflight 永不复位 → 端点永久挂死」。
//!
//! 约定：
//! - `ttl == 0` 表示不复用缓存，但上次成功值仍保留给 stale 回退；
//! - 单次抓取有总预算（`fetch_budget`），等待方另有等待上限，都不能无限挂起；
//! - 抓取失败不会清掉旧值，下一次请求会继续尝试刷新。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{watch, Mutex};

use crate::config::Config;

pub type FetchFuture<T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'static>>;
pub type Fetcher<T> = Arc<dyn Fn() -> FetchFuture<T> + Send + Sync>;

/// 一次抓取的总预算：`http_timeout × 6`（最低 60s）。
///
/// 智邦页面 GET 最多重试 2 次、带调用方会话的列表 POST 只重试 1 次，所以默认 30s 超时下
/// 180s 大致够 3–4 页；列表更大或链路更慢会在这里判失败（有旧值返回 stale，没有则 502），
/// 需要更长预算时调大 `ZB_HTTP_TIMEOUT_SECONDS`。等待方的上限再比它多 30s。
pub fn fetch_budget(cfg: &Config) -> Duration {
    cfg.http_timeout
        .saturating_mul(6)
        .max(Duration::from_secs(60))
}

/// 等待上限比抓取预算多留一点余量，保证正常情况下等待方先拿到结果。
fn wait_budget(fetch_timeout: Duration) -> Duration {
    fetch_timeout + Duration::from_secs(30)
}

/// 一次可用结果；`stale=true` 表示刷新失败、返回的是上次成功值。
#[derive(Debug)]
pub struct Snapshot<T> {
    pub value: Arc<T>,
    pub fetched_at: String,
    pub stale: bool,
}

struct Cached<T> {
    value: Arc<T>,
    fetched_at: String,
}

struct State<T> {
    last_success: Option<Arc<Cached<T>>>,
    /// None 表示 TTL 内也不复用（TTL=0），但 last_success 仍保留给 stale 回退。
    expires_at: Option<Instant>,
    inflight: bool,
    /// 已完成的抓取次数，用于让等待者共享同一次抓取结果。
    generation: u64,
    /// 最近一次成功抓取对应的 generation。
    success_generation: u64,
    last_error: Option<String>,
    changed: watch::Sender<u64>,
}

pub struct TtlSingleFlight<T> {
    scope: &'static str,
    ttl: Duration,
    fetch_timeout: Duration,
    wait_timeout: Duration,
    fetcher: Fetcher<T>,
    state: Arc<Mutex<State<T>>>,
}

impl<T: Send + Sync + 'static> TtlSingleFlight<T> {
    pub fn new(
        scope: &'static str,
        ttl: Duration,
        fetch_timeout: Duration,
        fetcher: Fetcher<T>,
    ) -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            scope,
            ttl,
            fetch_timeout,
            wait_timeout: wait_budget(fetch_timeout),
            fetcher,
            state: Arc::new(Mutex::new(State {
                last_success: None,
                expires_at: None,
                inflight: false,
                generation: 0,
                success_generation: 0,
                last_error: None,
                changed,
            })),
        }
    }

    /// 取一份数据；`refresh=true` 绕过 TTL 强制抓取一次。
    pub async fn get(&self, refresh: bool) -> std::result::Result<Snapshot<T>, String> {
        let mut waited: Option<u64> = None;
        loop {
            let (mut receiver, seen) = {
                let mut state = self.state.lock().await;

                if !refresh {
                    if let Some(cache) = state.last_success.clone() {
                        if state
                            .expires_at
                            .is_some_and(|expires| expires > Instant::now())
                        {
                            tracing::info!(
                                scope = self.scope,
                                fetched_at = %cache.fetched_at,
                                "缓存命中（TTL 内）"
                            );
                            return Ok(snapshot(cache, false));
                        }
                    }
                }

                // 醒来后先看等待期间是否已有一次抓取完成：是则共享它的结果，避免
                // refresh=1 并发时每个请求各抓一次。
                if let Some(seen) = waited {
                    if let Some(reply) = resolve(&state, seen, self.scope) {
                        return reply;
                    }
                }

                // 先在锁内订阅，再（可能）启动抓取：抓取任务的完成通知也发生在锁内，
                // 不会漏掉。
                let receiver = state.changed.subscribe();
                let seen = state.generation;
                if state.inflight {
                    (receiver, seen)
                } else {
                    state.inflight = true;
                    self.spawn_fetch();
                    (receiver, seen)
                }
            };

            match tokio::time::timeout(self.wait_timeout, receiver.changed()).await {
                Ok(_) => waited = Some(seen),
                Err(_) => {
                    let state = self.state.lock().await;
                    if let Some(reply) = resolve(&state, seen, self.scope) {
                        return reply;
                    }
                    if let Some(cache) = state.last_success.clone() {
                        tracing::warn!(scope = self.scope, "等待刷新超时，返回上次成功值（stale）");
                        return Ok(snapshot(cache, true));
                    }
                    return Err(format!("等待{}抓取超时", self.scope));
                }
            }
        }
    }

    /// 把抓取放到独立任务：handler 被取消不影响它跑完并复位 inflight。
    fn spawn_fetch(&self) {
        let state = self.state.clone();
        let fetcher = self.fetcher.clone();
        let ttl = self.ttl;
        let budget = self.fetch_timeout;
        let scope = self.scope;
        tokio::spawn(async move {
            let started = Instant::now();
            // 抓取再套一层任务：fetcher 里 panic 会被收成 JoinError，外层任务仍会
            // 走到复位 inflight + send，不会让单飞永久卡在 inflight=true。
            let mut handle = tokio::spawn(async move { (fetcher)().await });
            let fetched: anyhow::Result<T> = match tokio::time::timeout(budget, &mut handle).await {
                Ok(Ok(result)) => result,
                Ok(Err(join)) => Err(anyhow::anyhow!("抓取任务异常结束：{join}")),
                Err(_) => {
                    handle.abort();
                    let _ = handle.await;
                    Err(anyhow::anyhow!("抓取超时（{}s）", budget.as_secs()))
                }
            };
            let mut state = state.lock().await;
            state.generation += 1;
            let generation = state.generation;

            let error = match fetched {
                Ok(value) => {
                    let cached = Arc::new(Cached {
                        value: Arc::new(value),
                        fetched_at: now_rfc3339(),
                    });
                    state.last_success = Some(cached);
                    state.expires_at = if ttl.is_zero() {
                        None
                    } else {
                        Some(Instant::now() + ttl)
                    };
                    state.success_generation = generation;
                    state.last_error = None;
                    tracing::info!(
                        scope,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "抓取成功"
                    );
                    None
                }
                Err(err) => Some(format!("{err:#}")),
            };

            if let Some(message) = error {
                tracing::warn!(
                    scope,
                    error = %message,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "抓取失败"
                );
                state.last_error = Some(message);
            }

            state.inflight = false;
            let _ = state.changed.send(generation);
        });
    }
}

fn snapshot<T>(cache: Arc<Cached<T>>, stale: bool) -> Snapshot<T> {
    Snapshot {
        value: cache.value.clone(),
        fetched_at: cache.fetched_at.clone(),
        stale,
    }
}

/// 等待期间已有抓取完成时给出结论；`None` 表示还需要继续等。
fn resolve<T>(
    state: &State<T>,
    seen: u64,
    scope: &'static str,
) -> Option<std::result::Result<Snapshot<T>, String>> {
    if state.generation <= seen {
        return None;
    }
    if state.success_generation > seen {
        if let Some(cache) = state.last_success.clone() {
            return Some(Ok(snapshot(cache, false)));
        }
    }
    Some(match state.last_success.clone() {
        Some(cache) => {
            tracing::info!(scope, fetched_at = %cache.fetched_at, "刷新失败，返回上次成功值（stale）");
            Ok(snapshot(cache, true))
        }
        None => Err(state
            .last_error
            .clone()
            .unwrap_or_else(|| format!("抓取{scope}失败"))),
    })
}

/// RFC3339，带 ERP 本地偏移（+08:00，与价格方案的时间口径一致）。
fn now_rfc3339() -> String {
    let offset = chrono::FixedOffset::east_opt(crate::schemes::ERP_UTC_OFFSET_HOURS * 3600)
        .expect("固定偏移必然合法");
    chrono::Utc::now()
        .with_timezone(&offset)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::time::{Duration, Instant};

    use super::*;

    struct FakeFetcher {
        results: StdMutex<Vec<anyhow::Result<String>>>,
        calls: AtomicUsize,
        delay: Duration,
    }

    impl FakeFetcher {
        fn new(results: Vec<anyhow::Result<String>>, delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                results: StdMutex::new(results),
                calls: AtomicUsize::new(0),
                delay,
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn fetcher(self: &Arc<Self>) -> Fetcher<String> {
            let this = self.clone();
            Arc::new(move || {
                this.calls.fetch_add(1, Ordering::SeqCst);
                let this = this.clone();
                Box::pin(async move {
                    if !this.delay.is_zero() {
                        tokio::time::sleep(this.delay).await;
                    }
                    let mut results = this.results.lock().expect("测试锁未中毒");
                    if results.is_empty() {
                        anyhow::bail!("测试脚本里没有更多结果");
                    }
                    results.remove(0)
                })
            })
        }
    }

    fn flight(fake: &Arc<FakeFetcher>, ttl: Duration, budget: Duration) -> TtlSingleFlight<String> {
        TtlSingleFlight::new("测试数据", ttl, budget, fake.fetcher())
    }

    #[tokio::test]
    async fn ttl_hit_skips_second_fetch() {
        let fake = FakeFetcher::new(vec![Ok("a".into())], Duration::ZERO);
        let flight = flight(&fake, Duration::from_secs(300), Duration::from_secs(30));
        let first = flight.get(false).await.unwrap();
        let second = flight.get(false).await.unwrap();
        assert_eq!(fake.calls(), 1);
        assert_eq!(*second.value, "a");
        assert!(!second.stale);
        assert_eq!(first.fetched_at, second.fetched_at);
    }

    #[tokio::test]
    async fn zero_ttl_fetches_every_time() {
        let fake = FakeFetcher::new(vec![Ok("a".into()), Ok("b".into())], Duration::ZERO);
        let flight = flight(&fake, Duration::ZERO, Duration::from_secs(30));
        assert_eq!(*flight.get(false).await.unwrap().value, "a");
        assert_eq!(*flight.get(false).await.unwrap().value, "b");
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn failure_falls_back_to_stale() {
        let fake = FakeFetcher::new(
            vec![Ok("a".into()), Err(anyhow::anyhow!("上游 502"))],
            Duration::ZERO,
        );
        let flight = flight(&fake, Duration::ZERO, Duration::from_secs(30));
        let first = flight.get(false).await.unwrap();
        let second = flight.get(false).await.unwrap();
        assert!(second.stale);
        assert_eq!(second.fetched_at, first.fetched_at);
        assert_eq!(*second.value, "a");
    }

    #[tokio::test]
    async fn failure_without_cache_is_an_error() {
        let fake = FakeFetcher::new(vec![Err(anyhow::anyhow!("上游 502"))], Duration::ZERO);
        let flight = flight(&fake, Duration::from_secs(300), Duration::from_secs(30));
        assert!(flight.get(false).await.unwrap_err().contains("上游 502"));
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_fetch() {
        let fake = FakeFetcher::new(vec![Ok("a".into())], Duration::from_millis(50));
        let flight = Arc::new(flight(
            &fake,
            Duration::from_secs(300),
            Duration::from_secs(30),
        ));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let flight = flight.clone();
            handles.push(tokio::spawn(
                async move { flight.get(false).await.unwrap() },
            ));
        }
        for handle in handles {
            assert_eq!(*handle.await.unwrap().value, "a");
        }
        assert_eq!(fake.calls(), 1);
    }

    /// 领队请求被取消（客户端断连、handler future 被 drop）后，inflight 必须复位，
    /// 后续请求不能挂死。
    #[tokio::test]
    async fn cancelled_leader_does_not_wedge_the_cache() {
        let fake = FakeFetcher::new(
            vec![Ok("a".into()), Ok("b".into())],
            Duration::from_millis(120),
        );
        let flight = Arc::new(flight(&fake, Duration::ZERO, Duration::from_secs(30)));
        let leader = {
            let flight = flight.clone();
            tokio::spawn(async move { flight.get(false).await })
        };
        // 等抓取任务真正开始，再模拟客户端断连。
        tokio::time::sleep(Duration::from_millis(20)).await;
        leader.abort();
        let _ = leader.await;

        let snapshot = tokio::time::timeout(Duration::from_secs(5), flight.get(false))
            .await
            .expect("领队被取消后不应挂死")
            .expect("第二次请求应拿到结果");
        assert!(["a", "b"].contains(&snapshot.value.as_str()));
    }

    /// fetcher panic 不能把单飞卡死：join 错误要转成普通失败，inflight 必须复位。
    #[tokio::test]
    async fn panicking_fetcher_does_not_wedge_the_cache() {
        let calls = Arc::new(AtomicUsize::new(0));
        let this_calls = calls.clone();
        let fetcher: Fetcher<String> = Arc::new(move || {
            let attempt = this_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if attempt == 0 {
                    panic!("测试用的抓取 panic");
                }
                Ok("恢复".to_string())
            })
        });
        let flight =
            TtlSingleFlight::new("测试列表", Duration::ZERO, Duration::from_secs(5), fetcher);

        let started = Instant::now();
        let first = flight.get(false).await;
        assert!(first.is_err(), "panic 应按抓取失败返回：{first:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "panic 后应立即失败，而不是等满等待上限：{:?}",
            started.elapsed()
        );

        let reply = tokio::time::timeout(Duration::from_secs(3), flight.get(false))
            .await
            .expect("panic 后不应挂死");
        assert_eq!(reply.expect("第二次抓取应成功").value.as_str(), "恢复");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "panic 之后必须重新发起抓取"
        );
    }

    /// 抓取预算到点就返回，不会无限等待。
    #[tokio::test]
    async fn fetch_timeout_is_enforced() {
        let fake = FakeFetcher::new(vec![Ok("a".into())], Duration::from_millis(500));
        let flight = flight(&fake, Duration::from_secs(300), Duration::from_millis(50));
        let started = Instant::now();
        let err = flight.get(false).await.unwrap_err();
        assert!(err.contains("抓取超时"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn fetched_at_uses_erp_offset() {
        let fake = FakeFetcher::new(vec![Ok("a".into())], Duration::ZERO);
        let flight = flight(&fake, Duration::from_secs(300), Duration::from_secs(30));
        let stamp = flight.get(false).await.unwrap().fetched_at;
        assert!(stamp.ends_with("+08:00"), "{stamp}");
        assert_eq!(stamp.len(), 25, "{stamp}");
    }
}
