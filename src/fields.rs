//! 智邦自定义字段下拉选项：只读「合同添加」页，解析整份 PageInitParams 后按 dbname 提供选项。
//!
//! 数据来源固定为 `GET /SYSN/view/sales/contract/contract.ashx?view=Add`。这个页面只读，
//! 不加锁、不产生单据；**绝不能**改成 `view=Modify`，那是写操作会话，会给合同加锁。
//!
//! 一次抓取解析整页，缓存 300 秒（`ZB_FIELD_OPTIONS_TTL_SECONDS` 可配，0 = 不缓存），
//! 并发请求单飞；刷新失败时回退到上次成功值并标记 `stale`。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use axum::http::StatusCode;
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::{watch, Mutex};

use crate::config::Config;
use crate::error::ApiError;
use crate::upstream::Upstream;

/// 合同添加页：只读，页面内联 window.PageInitParams[0]。
pub const CONTRACT_ADD_PATH: &str = "/SYSN/view/sales/contract/contract.ashx?view=Add";

/// 页面里内联数据的标记；`PageInitParams[0]` 前面可能带 `window.`，用后缀匹配即可。
const PAGE_PARAMS_MARKER: &str = "PageInitParams[0]=";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldOption {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDefinition {
    /// 字段 title；页面没给 title 时为空串。
    pub label: String,
    /// 保持页面顺序。
    pub options: Vec<FieldOption>,
}

/// 整份添加页的解析结果：一次抓取服务所有 dbname。
#[derive(Debug, Default)]
pub struct FieldCatalog {
    fields: HashMap<String, FieldDefinition>,
    /// 命中的下拉字段数，用于判定页面结构是否变化。
    dropdowns: usize,
}

impl FieldCatalog {
    pub fn field(&self, dbname: &str) -> Option<&FieldDefinition> {
        self.fields.get(dbname)
    }

    pub fn dropdowns(&self) -> usize {
        self.dropdowns
    }
}

/// 解析添加页 HTML：提取 PageInitParams[0]，递归索引所有带 `source.options` 的字段。
///
/// 字段可能出现在 groups/fields、listview/headers、children 等任意嵌套位置，
/// 这里不假设路径，统一深度优先遍历；同名 dbname 保留第一个带 options 的定义。
pub fn parse_catalog(html: &str) -> Result<FieldCatalog> {
    let root = extract_page_params(html)?;
    let mut catalog = FieldCatalog::default();
    index_fields(&root, &mut catalog);
    if catalog.dropdowns == 0 {
        bail!("合同添加页里找不到任何字段下拉选项（source.options），页面结构可能已变化");
    }
    Ok(catalog)
}

fn extract_page_params(html: &str) -> Result<Value> {
    let index = html.find(PAGE_PARAMS_MARKER).ok_or_else(|| {
        anyhow!("合同添加页里没有 window.PageInitParams[0]，页面结构可能已变化或会话已失效")
    })?;
    let tail = &html[index + PAGE_PARAMS_MARKER.len()..];
    // PageInitParams 后面跟着 `;`，页面里还可能嵌套 __json 字符串，交给流式 JSON 解析器
    // 只读一个完整值，不按分号或正则截断。
    let parsed = serde_json::Deserializer::from_str(tail)
        .into_iter::<Value>()
        .next()
        .transpose()
        .context("合同添加页 PageInitParams 不是合法 JSON")?;
    let root = parsed.ok_or_else(|| anyhow!("合同添加页 PageInitParams 为空"))?;
    if !root.is_object() {
        bail!("合同添加页 PageInitParams 不是对象");
    }
    Ok(root)
}

fn index_fields(value: &Value, catalog: &mut FieldCatalog) {
    match value {
        Value::Object(map) => {
            if let Some(dbname) = object_dbname(map) {
                if let Some(options) = field_options(map) {
                    let label = map.get("title").and_then(scalar_text).unwrap_or_default();
                    match catalog.fields.get_mut(dbname) {
                        Some(existing) => {
                            // 同一字段可能重复出现在表头/隐藏定义里，保留第一个非空 title。
                            if existing.label.is_empty() && !label.is_empty() {
                                existing.label = label;
                            }
                        }
                        None => {
                            catalog
                                .fields
                                .insert(dbname.to_string(), FieldDefinition { label, options });
                            catalog.dropdowns += 1;
                        }
                    }
                }
            }
            for child in map.values() {
                index_fields(child, catalog);
            }
        }
        Value::Array(items) => {
            for child in items {
                index_fields(child, catalog);
            }
        }
        _ => {}
    }
}

fn object_dbname(map: &Map<String, Value>) -> Option<&str> {
    map.get("dbname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// 字段的 source.options；缺失、空数组或元素不完整都视为「不是下拉」。
fn field_options(map: &Map<String, Value>) -> Option<Vec<FieldOption>> {
    let raw = map.get("source")?.get("options")?.as_array()?;
    let options: Vec<FieldOption> = raw
        .iter()
        .filter_map(|entry| {
            let entry = entry.as_object()?;
            let value = entry.get("v").and_then(scalar_text)?;
            let label = entry.get("n").and_then(scalar_text)?;
            Some(FieldOption { value, label })
        })
        .collect();
    (!options.is_empty()).then_some(options)
}

/// 页面里的文本可能是字符串、数字或布尔；null/对象/数组不算有效值。
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(if *flag { "1" } else { "0" }.to_string()),
        _ => None,
    }
}

/// RFC3339，带 ERP 本地偏移（+08:00，与价格方案的时间口径一致）。
fn now_rfc3339() -> String {
    let offset = chrono::FixedOffset::east_opt(crate::schemes::ERP_UTC_OFFSET_HOURS * 3600)
        .expect("固定偏移必然合法");
    chrono::Utc::now()
        .with_timezone(&offset)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

#[derive(Debug)]
struct CachedCatalog {
    catalog: FieldCatalog,
    /// 上次成功抓取时间；stale 回退时保持不变。
    fetched_at: String,
}

/// 抓取一次合同添加页并返回 HTML。
pub type FetchFuture = Pin<Box<dyn Future<Output = Result<String>> + Send + 'static>>;
pub type Fetcher = Arc<dyn Fn() -> FetchFuture + Send + Sync>;

pub struct FieldOptions {
    ttl: Duration,
    fetcher: Fetcher,
    state: Mutex<State>,
}

struct State {
    last_success: Option<Arc<CachedCatalog>>,
    /// None 表示 TTL 内也不复用（TTL=0），但 last_success 仍保留给 stale 回退。
    expires_at: Option<Instant>,
    inflight: bool,
    /// 已完成的抓取次数，用于让等待者共享同一次抓取结果。
    attempts: u64,
    /// 最近一次成功抓取对应的 attempts。
    success_attempt: u64,
    last_error: Option<String>,
    revision: u64,
    changed: watch::Sender<u64>,
}

impl State {
    fn new() -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            last_success: None,
            expires_at: None,
            inflight: false,
            attempts: 0,
            success_attempt: 0,
            last_error: None,
            revision: 0,
            changed,
        }
    }
}

impl FieldOptions {
    pub fn new(cfg: Arc<Config>, upstream: Arc<Upstream>) -> Self {
        let ttl = cfg.field_options_ttl;
        let fetcher: Fetcher = Arc::new(move || {
            let upstream = upstream.clone();
            Box::pin(async move {
                let page = upstream
                    .web_get(CONTRACT_ADD_PATH)
                    .await
                    .context("抓取智邦合同添加页失败")?;
                if page.status != 200 {
                    bail!("智邦合同添加页返回 HTTP {}", page.status);
                }
                Ok(page.body)
            })
        });
        Self::with_fetcher(ttl, fetcher)
    }

    fn with_fetcher(ttl: Duration, fetcher: Fetcher) -> Self {
        Self {
            ttl,
            fetcher,
            state: Mutex::new(State::new()),
        }
    }

    /// 按 dbname 返回下拉选项；`refresh=true` 绕过 TTL 强制抓取一次。
    pub async fn options(
        &self,
        dbname: &str,
        refresh: bool,
    ) -> std::result::Result<FieldOptionsReply, FieldOptionsError> {
        let (cached, stale) = self.catalog(refresh).await?;
        let field = cached
            .catalog
            .field(dbname)
            .ok_or_else(|| FieldOptionsError::NotFound {
                dbname: dbname.to_string(),
            })?;
        Ok(FieldOptionsReply {
            dbname: dbname.to_string(),
            label: field.label.clone(),
            options: field.options.clone(),
            fetched_at: cached.fetched_at.clone(),
            stale,
        })
    }

    async fn catalog(
        &self,
        force: bool,
    ) -> std::result::Result<(Arc<CachedCatalog>, bool), FieldOptionsError> {
        let mut waited_attempt: Option<u64> = None;
        loop {
            let decision = {
                let mut state = self.state.lock().await;

                if !force {
                    if let Some(cache) = state.last_success.clone() {
                        if state
                            .expires_at
                            .is_some_and(|expires| expires > Instant::now())
                        {
                            tracing::info!(
                                target: "fields",
                                fetched_at = %cache.fetched_at,
                                "字段选项缓存命中（TTL 内）"
                            );
                            return Ok((cache, false));
                        }
                    }
                }

                // 醒来后先看等待期间是否已有一次抓取完成：是则共享它的结果，避免 refresh=1
                // 并发时每个请求各抓一次。
                if let Some(seen) = waited_attempt {
                    if state.attempts > seen {
                        if state.success_attempt > seen {
                            if let Some(cache) = state.last_success.clone() {
                                return Ok((cache, false));
                            }
                        }
                        if let Some(cache) = state.last_success.clone() {
                            tracing::info!(
                                target: "fields",
                                fetched_at = %cache.fetched_at,
                                "字段选项刷新失败，返回上次成功值（stale）"
                            );
                            return Ok((cache, true));
                        }
                        return Err(FieldOptionsError::Upstream(
                            state
                                .last_error
                                .clone()
                                .unwrap_or_else(|| "抓取智邦合同添加页失败".into()),
                        ));
                    }
                }

                if state.inflight {
                    let seen = state.attempts;
                    (Some(state.changed.subscribe()), seen)
                } else {
                    state.inflight = true;
                    (None, state.attempts)
                }
            };

            match decision {
                (Some(mut changed), seen) => {
                    // 发送端在锁内更新 revision，这里订阅也发生在锁内，不会漏掉通知。
                    let _ = changed.changed().await;
                    waited_attempt = Some(seen);
                }
                (None, _) => return self.fetch_and_store().await,
            }
        }
    }

    async fn fetch_and_store(
        &self,
    ) -> std::result::Result<(Arc<CachedCatalog>, bool), FieldOptionsError> {
        let started = Instant::now();
        let fetched = (self.fetcher)().await;
        let mut state = self.state.lock().await;
        state.attempts += 1;
        let attempt = state.attempts;
        let mut fresh: Option<Arc<CachedCatalog>> = None;

        match fetched {
            Ok(html) => match parse_catalog(&html) {
                Ok(catalog) => {
                    let cached = Arc::new(CachedCatalog {
                        catalog,
                        fetched_at: now_rfc3339(),
                    });
                    let dropdowns = cached.catalog.dropdowns();
                    state.last_success = Some(cached.clone());
                    state.expires_at = if self.ttl.is_zero() {
                        None
                    } else {
                        Some(Instant::now() + self.ttl)
                    };
                    state.success_attempt = attempt;
                    state.last_error = None;
                    tracing::info!(
                        target: "fields",
                        bytes = html.len(),
                        dropdowns,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "合同添加页字段选项抓取成功"
                    );
                    fresh = Some(cached);
                }
                Err(err) => {
                    let message = format!("{err:#}");
                    state.last_error = Some(message.clone());
                    tracing::warn!(
                        target: "fields",
                        error = %message,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "合同添加页字段选项抓取失败"
                    );
                }
            },
            Err(err) => {
                let message = format!("{err:#}");
                state.last_error = Some(message.clone());
                tracing::warn!(
                    target: "fields",
                    error = %message,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "合同添加页字段选项抓取失败"
                );
            }
        }

        state.inflight = false;
        state.revision = attempt;
        let _ = state.changed.send(attempt);

        if let Some(cache) = fresh {
            return Ok((cache, false));
        }
        match state.last_success.clone() {
            Some(cache) => {
                tracing::info!(
                    target: "fields",
                    fetched_at = %cache.fetched_at,
                    "字段选项刷新失败，返回上次成功值（stale）"
                );
                Ok((cache, true))
            }
            None => Err(FieldOptionsError::Upstream(
                state
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "抓取智邦合同添加页失败".into()),
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FieldOptionsReply {
    pub dbname: String,
    pub label: String,
    pub options: Vec<FieldOption>,
    pub fetched_at: String,
    pub stale: bool,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FieldOptionsError {
    /// 字段不存在，或存在但没有 source.options（不是下拉）。
    #[error("字段 {dbname} 不存在或不是下拉")]
    NotFound { dbname: String },
    #[error("{0}")]
    Upstream(String),
}

impl From<FieldOptionsError> for ApiError {
    fn from(err: FieldOptionsError) -> Self {
        match err {
            FieldOptionsError::NotFound { dbname } => ApiError::new(
                StatusCode::NOT_FOUND,
                "field_not_found",
                format!("字段 {dbname} 不存在或不是下拉（合同添加页没有该字段，或该字段没有 source.options）"),
            ),
            FieldOptionsError::Upstream(message) => ApiError::upstream(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;

    const BUSINESS_TYPE: &str = "sysIcusIInheritIdIidI4102";
    const FREIGHT_BEARER: &str = "!B__SysCusmf_0_11001_3974_0";

    fn option(value: &str) -> Value {
        json!({ "n": value, "v": value })
    }

    fn business_type_options() -> Vec<Value> {
        [
            "正常",
            "赠送",
            "样品",
            "促销",
            "客情关系",
            "补损",
            "市场活动",
            "展会样品",
        ]
        .into_iter()
        .map(option)
        .collect()
    }

    fn freight_bearer_options() -> Vec<Value> {
        ["我方承担", "对方承担", "各自承担", "其他"]
            .into_iter()
            .map(option)
            .collect()
    }

    fn fixture_json() -> Value {
        json!({
            "name": "合同添加",
            "groups": [
                {
                    "title": "基本信息",
                    "fields": [
                        {
                            "dbname": FREIGHT_BEARER,
                            "title": "运费承担方式",
                            "value": "",
                            "source": { "options": freight_bearer_options() }
                        },
                        {
                            "dbname": "invoiceType",
                            "title": "票据类型",
                            "source": {
                                "options": (1..=18)
                                    .map(|i| option(&format!("票据{i}")))
                                    .collect::<Vec<_>>()
                            }
                        },
                        {
                            "dbname": "remark",
                            "title": "备注"
                        },
                        {
                            "dbname": "emptyOptions",
                            "title": "空下拉",
                            "source": { "options": [] }
                        }
                    ]
                },
                {
                    "title": "明细",
                    "fields": [
                        {
                            "dbname": "contractlist",
                            "listview": {
                                "headers": [
                                    {
                                        "dbname": BUSINESS_TYPE,
                                        "title": "业务类型",
                                        "source": { "options": business_type_options() }
                                    },
                                    {
                                        "dbname": "productName",
                                        "title": "商品名称"
                                    }
                                ],
                                "rows": []
                            }
                        }
                    ]
                }
            ],
            "children": [
                {
                    "fields": [
                        {
                            "dbname": "nestedDropdown",
                            "title": "嵌套下拉",
                            "source": { "options": [option("甲"), option("乙")] }
                        }
                    ]
                }
            ]
        })
    }

    fn fixture_html() -> String {
        format!(
            "<html><script>window.PageInitParams[0]={};</script></html>",
            fixture_json()
        )
    }

    fn html_without_params() -> String {
        "<html><body>login required</body></html>".to_string()
    }

    struct FakeFetcher {
        responses: Arc<Mutex<VecDeque<std::result::Result<String, String>>>>,
        calls: Arc<AtomicUsize>,
        delay: Duration,
    }

    impl FakeFetcher {
        fn new(responses: Vec<std::result::Result<String, String>>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(responses.into())),
                calls: Arc::new(AtomicUsize::new(0)),
                delay: Duration::ZERO,
            }
        }

        fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn fetcher(&self) -> Fetcher {
            let responses = self.responses.clone();
            let calls = self.calls.clone();
            let delay = self.delay;
            Arc::new(move || {
                let responses = responses.clone();
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let next = responses
                        .lock()
                        .await
                        .pop_front()
                        .expect("fake fetcher 的响应队列已耗尽");
                    next.map_err(anyhow::Error::msg)
                })
            })
        }
    }

    fn service(ttl: Duration, fake: &FakeFetcher) -> FieldOptions {
        FieldOptions::with_fetcher(ttl, fake.fetcher())
    }

    #[test]
    fn parses_detail_custom_field_in_page_order() {
        let catalog = parse_catalog(&fixture_html()).unwrap();
        let field = catalog.field(BUSINESS_TYPE).unwrap();
        assert_eq!(field.label, "业务类型");
        assert_eq!(field.options.len(), 8);
        let labels: Vec<&str> = field.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "正常",
                "赠送",
                "样品",
                "促销",
                "客情关系",
                "补损",
                "市场活动",
                "展会样品"
            ]
        );
        assert_eq!(
            field.options[0],
            FieldOption {
                value: "正常".into(),
                label: "正常".into()
            }
        );
        assert!(field.options.iter().all(|o| o.value == o.label));
    }

    #[test]
    fn parses_header_custom_field() {
        let catalog = parse_catalog(&fixture_html()).unwrap();
        let field = catalog.field(FREIGHT_BEARER).unwrap();
        assert_eq!(field.label, "运费承担方式");
        assert_eq!(field.options.len(), 4);
        assert_eq!(field.options[3].label, "其他");
    }

    #[test]
    fn finds_builtin_field_and_ignores_non_dropdowns() {
        let catalog = parse_catalog(&fixture_html()).unwrap();
        assert_eq!(catalog.field("invoiceType").unwrap().options.len(), 18);
        assert!(catalog.field("remark").is_none());
        assert!(catalog.field("emptyOptions").is_none());
    }

    #[test]
    fn finds_dropdown_nested_in_children_anywhere() {
        let catalog = parse_catalog(&fixture_html()).unwrap();
        let field = catalog.field("nestedDropdown").unwrap();
        assert_eq!(field.label, "嵌套下拉");
        let labels: Vec<&str> = field.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, ["甲", "乙"]);
    }

    #[tokio::test]
    async fn unknown_dbname_is_field_not_found() {
        let fake = FakeFetcher::new(vec![Ok(fixture_html())]);
        let service = service(Duration::from_secs(300), &fake);
        let err = service.options("noSuchField", false).await.unwrap_err();
        assert_eq!(
            err,
            FieldOptionsError::NotFound {
                dbname: "noSuchField".into()
            }
        );
    }

    #[tokio::test]
    async fn field_without_options_is_field_not_found() {
        let fake = FakeFetcher::new(vec![Ok(fixture_html())]);
        let service = service(Duration::from_secs(300), &fake);
        for dbname in ["remark", "emptyOptions"] {
            let err = service.options(dbname, false).await.unwrap_err();
            assert_eq!(
                err,
                FieldOptionsError::NotFound {
                    dbname: dbname.into()
                }
            );
        }
    }

    #[test]
    fn page_without_page_params_is_upstream_error() {
        let err = parse_catalog(&html_without_params()).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("PageInitParams"), "{message}");
    }

    #[test]
    fn page_without_any_options_is_upstream_error() {
        let page = json!({
            "groups": [
                { "fields": [{ "dbname": "remark", "title": "备注" }] }
            ]
        });
        let html = format!("<script>window.PageInitParams[0]={page};</script>");
        let err = parse_catalog(&html).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("source.options"), "{message}");
    }

    #[tokio::test]
    async fn ttl_hit_does_not_refetch_and_refresh_forces_fetch() {
        let fake = FakeFetcher::new(vec![Ok(fixture_html()), Ok(fixture_html())]);
        let service = service(Duration::from_secs(300), &fake);

        let first = service.options(BUSINESS_TYPE, false).await.unwrap();
        let second = service.options(BUSINESS_TYPE, false).await.unwrap();
        assert_eq!(fake.calls(), 1);
        assert!(!first.stale);
        assert!(!second.stale);
        assert_eq!(first.fetched_at, second.fetched_at);

        let refreshed = service.options(BUSINESS_TYPE, true).await.unwrap();
        assert_eq!(fake.calls(), 2);
        assert!(!refreshed.stale);
    }

    #[tokio::test]
    async fn zero_ttl_fetches_every_time() {
        let fake = FakeFetcher::new(vec![Ok(fixture_html()), Ok(fixture_html())]);
        let service = service(Duration::ZERO, &fake);
        service.options(BUSINESS_TYPE, false).await.unwrap();
        service.options(BUSINESS_TYPE, false).await.unwrap();
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn refresh_failure_returns_stale_cache() {
        let fake = FakeFetcher::new(vec![Ok(fixture_html()), Err("上游 502".to_string())]);
        let service = service(Duration::ZERO, &fake);
        let first = service.options(BUSINESS_TYPE, false).await.unwrap();
        let stale = service.options(BUSINESS_TYPE, false).await.unwrap();
        assert!(!first.stale);
        assert!(stale.stale);
        assert_eq!(stale.fetched_at, first.fetched_at);
        assert_eq!(stale.options, first.options);
    }

    #[tokio::test]
    async fn refresh_failure_without_previous_success_is_upstream_error() {
        let fake = FakeFetcher::new(vec![Err("上游 502".to_string())]);
        let service = service(Duration::from_secs(300), &fake);
        let err = service.options(BUSINESS_TYPE, false).await.unwrap_err();
        match err {
            FieldOptionsError::Upstream(message) => assert!(message.contains("上游 502")),
            other => panic!("期望 upstream_error，实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn refresh_failure_after_parse_error_keeps_stale_value() {
        let fake = FakeFetcher::new(vec![Ok(fixture_html()), Ok(html_without_params())]);
        let service = service(Duration::ZERO, &fake);
        let first = service.options(BUSINESS_TYPE, false).await.unwrap();
        let stale = service.options(BUSINESS_TYPE, false).await.unwrap();
        assert!(stale.stale);
        assert_eq!(stale.fetched_at, first.fetched_at);
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_fetch() {
        let fake = FakeFetcher::new(vec![Ok(fixture_html())]).with_delay(Duration::from_millis(50));
        let service = Arc::new(service(Duration::from_secs(300), &fake));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let service = service.clone();
            tasks.push(tokio::spawn(async move {
                service.options(BUSINESS_TYPE, false).await.unwrap()
            }));
        }
        for task in tasks {
            let reply = task.await.unwrap();
            assert_eq!(reply.options.len(), 8);
        }
        assert_eq!(fake.calls(), 1);
    }

    #[tokio::test]
    async fn concurrent_forced_refreshes_share_one_fetch() {
        let fake = FakeFetcher::new(vec![Ok(fixture_html())]).with_delay(Duration::from_millis(50));
        let service = Arc::new(service(Duration::from_secs(300), &fake));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let service = service.clone();
            tasks.push(tokio::spawn(async move {
                service.options(BUSINESS_TYPE, true).await.unwrap()
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(fake.calls(), 1);
    }

    #[test]
    fn fetched_at_has_local_offset() {
        let stamp = now_rfc3339();
        assert!(stamp.ends_with("+08:00"), "{stamp}");
        assert_eq!(stamp.len(), "+08:00".len() + 19, "{stamp}");
    }

    #[test]
    fn error_maps_to_404_field_not_found() {
        let err: ApiError = FieldOptionsError::NotFound {
            dbname: BUSINESS_TYPE.into(),
        }
        .into();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        assert_eq!(err.code, "field_not_found");
        assert!(err.message.contains(BUSINESS_TYPE));
        assert!(err.message.contains("不是下拉"));
    }

    #[test]
    fn upstream_error_maps_to_502() {
        let err: ApiError = FieldOptionsError::Upstream("页面结构变化".into()).into();
        assert_eq!(err.status, StatusCode::BAD_GATEWAY);
        assert_eq!(err.code, "upstream_error");
        assert_eq!(err.message, "页面结构变化");
    }
}
