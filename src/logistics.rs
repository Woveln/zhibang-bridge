//! 智邦物流公司列表：只读「设置物流公司」页 + `?jax=zb` 列表回调。
//!
//! 协议是两步（见 `docs/REVERSE-ENGINEERING.md`）：
//! 1. `GET /SYSN/view/store/sent/ExpressCompany.ashx` 取列表状态
//!    `__viewstate_lvw_MainList`（页面内联在 `PageInitParams[0].listview.viewstate`）；
//! 2. `POST 同路径?jax=zb`，回填 viewstate 换取服务端渲染好的行 JSON。
//!
//! **列顺序不固定**（随 pagesize 变化），必须按响应 `headers[].dbname` 建索引，
//! 不能写死下标。一次抓取分页取完整个列表，缓存 300 秒
//! （`ZB_LOGISTICS_TTL_SECONDS` 可配，0 = 每次重抓），并发单飞；
//! 刷新失败时回退到上次成功值并标记 `stale`。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::Config;
use crate::error::ApiError;
use crate::singleflight::{fetch_budget, Fetcher, TtlSingleFlight};
use crate::upstream::Upstream;

/// 物流公司列表页：只读，POST 时带 `?jax=zb` 走列表回调。
pub const EXPRESS_COMPANY_PATH: &str = "/SYSN/view/store/sent/ExpressCompany.ashx";
pub const EXPRESS_COMPANY_AJAX_PATH: &str = "/SYSN/view/store/sent/ExpressCompany.ashx?jax=zb";

/// 列表控件 id；POST 时回填 `__ListViewID`。
const LIST_VIEW_ID: &str = "MainList";
/// 列表状态的隐藏域名（DOM 里由页面脚本生成，页面模型里叫 `listview.viewstate`）。
const VIEW_STATE_NAME: &str = "__viewstate_lvw_MainList";
/// 一次取 500 行；列表更大时按 pageindex 翻页取完。
const PAGE_SIZE: u32 = 500;
/// 翻页上限，防止分页参数异常时无限请求。
const MAX_PAGES: u32 = 50;
const PAGE_PARAMS_MARKER: &str = "PageInitParams[0]=";

/// 一个物流公司；`manual`/`connected` 来自名称后缀「（手动）」「（未对接）」：
/// 只有**没有**任何后缀的记录才算已对接（`connected=true`），手工维护与未对接都是 false。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogisticsCompany {
    pub id: u64,
    pub name: String,
    pub code: String,
    pub importance: i64,
    pub enabled: bool,
    pub manual: bool,
    pub connected: bool,
}

/// 页面里的列表状态：POST 时回填 `__ViewState` / `__ListViewID`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListState {
    pub view_state: String,
    pub list_view_id: String,
}

/// 分页信息；`recordcount` 会回填到下一页的 `__ListViewPageInfo`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageMeta {
    pub recordcount: u64,
    pub pagesize: u64,
    pub pageindex: u64,
    pub pagecount: u64,
}

/// 解析列表页 HTML，取回填用的 viewstate。
///
/// 优先读 DOM 里的隐藏域（`__viewstate_lvw_MainList`），页面没渲染隐藏域时回退到
/// 内联的 `PageInitParams[0].listview`——实测该页面只有页面模型，没有隐藏域。
pub fn parse_list_state(html: &str) -> Result<ListState> {
    // 隐藏域可能是空串或模板占位值（例如未渲染的 `{{...}}`），不可用就回退到页面模型。
    if let Some(view_state) =
        input_value(html, VIEW_STATE_NAME).filter(|value| usable_view_state(value))
    {
        return Ok(ListState {
            view_state: view_state.trim().to_string(),
            list_view_id: LIST_VIEW_ID.to_string(),
        });
    }
    let root = extract_page_params(html)?;
    let listview = root
        .get("listview")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("物流公司页没有 listview，页面结构可能已变化或会话已失效"))?;
    let view_state = listview
        .get("viewstate")
        .and_then(scalar_text)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("物流公司页 listview 没有 viewstate，页面结构可能已变化"))?;
    let list_view_id = listview
        .get("id")
        .and_then(scalar_text)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| LIST_VIEW_ID.to_string());
    Ok(ListState {
        view_state,
        list_view_id,
    })
}

fn extract_page_params(html: &str) -> Result<Value> {
    let index = html.find(PAGE_PARAMS_MARKER).ok_or_else(|| {
        anyhow!("物流公司页里没有 window.PageInitParams[0]，页面结构可能已变化或会话已失效")
    })?;
    let tail = &html[index + PAGE_PARAMS_MARKER.len()..];
    // 页面里嵌套 __json 字符串，交给流式 JSON 解析器只读一个完整值，不按分号截断。
    let parsed = serde_json::Deserializer::from_str(tail)
        .into_iter::<Value>()
        .next()
        .transpose()
        .context("物流公司页 PageInitParams 不是合法 JSON")?;
    let root = parsed.ok_or_else(|| anyhow!("物流公司页 PageInitParams 为空"))?;
    if !root.is_object() {
        bail!("物流公司页 PageInitParams 不是对象");
    }
    Ok(root)
}

/// 智邦列表 viewstate 一定以 `GZ$` 开头；其余（空串、模板占位值）都不可用。
fn usable_view_state(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with("GZ$") && trimmed.len() > 4
}

/// 在 `<input ...>` 标签里找 name/id 等于 `name` 的隐藏域，返回它的 value。
fn input_value(html: &str, name: &str) -> Option<String> {
    let quoted = format!("\"{name}\"");
    for (start, _) in html.match_indices("<input") {
        let rest = &html[start..];
        let Some(end) = rest.find('>') else {
            continue;
        };
        let tag = &rest[..end];
        if !tag.contains(&quoted) {
            continue;
        }
        let Some(value_at) = tag.find("value=\"") else {
            continue;
        };
        let after = &tag[value_at + "value=\"".len()..];
        let Some(value_end) = after.find('"') else {
            continue;
        };
        return Some(after[..value_end].to_string());
    }
    None
}

/// 构造列表回调的 POST 表单。
///
/// 第一页 `recordcount=0`、`pagecount=1`；后续页回填第一页的 `recordcount` 与响应给的
/// `pagecount`，`endpos` 始终按实际请求的 `pagesize` 计算。
pub fn build_form(
    state: &ListState,
    pageindex: u32,
    recordcount: u64,
    pagecount: u64,
) -> Vec<(String, String)> {
    let page_info = json!({
        "selpos": 0,
        "isdbsize": true,
        "recordcount": recordcount,
        "pagesize": PAGE_SIZE,
        "pageindex": pageindex,
        "pagecount": pagecount,
        "IsApplyFormuled": 1,
        "NullDataNeedFormuled": 0,
        "endpos": pageindex * PAGE_SIZE - 1,
    });
    let page_info = serde_json::to_string(&page_info).expect("固定结构必然可序列化");
    [
        ("__Command", String::new()),
        ("__ViewState", state.view_state.clone()),
        ("__ListViewID", state.list_view_id.clone()),
        ("__HeadersConfig", "[]".to_string()),
        ("__ListViewPageInfo", page_info),
        ("__ListViewSubtotal", String::new()),
        ("__ListViewUiInfo", "{}".to_string()),
        ("__ajaxsign", "1".to_string()),
        ("__sys_msgid", "sdk_sys_ListViewCallBack".to_string()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect()
}

struct Columns {
    id: usize,
    name: usize,
    code: usize,
    importance: usize,
    stop: usize,
    /// `Stoptxt`（启用/停用文本）；`isStop` 异常时用它兜底判断。
    stop_text: Option<usize>,
}

/// 解析一页回调 JSON：按 `headers[].dbname` 建索引后逐行取值。
pub fn parse_rows(value: &Value) -> Result<Vec<LogisticsCompany>> {
    let headers = value
        .get("headers")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("物流公司列表响应里没有 headers，页面结构可能已变化"))?;
    let mut index: HashMap<&str, usize> = HashMap::new();
    for (position, header) in headers.iter().enumerate() {
        if let Some(dbname) = header
            .get("dbname")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            index.entry(dbname).or_insert(position);
        }
    }
    let columns = Columns {
        id: column(&index, "id")?,
        name: column(&index, "sort1")?,
        code: column(&index, "creditCode")?,
        importance: column(&index, "gate1")?,
        stop: column(&index, "isStop")?,
        stop_text: index.get("Stoptxt").copied(),
    };
    let rows = value
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("物流公司列表响应里没有 rows，页面结构可能已变化"))?;
    if rows.is_empty() {
        bail!("物流公司列表返回 0 行（列表为空或页面结构已变化）");
    }
    rows.iter()
        .enumerate()
        .map(|(offset, row)| {
            let cells = row
                .as_array()
                .ok_or_else(|| anyhow!("物流公司列表第 {} 行不是数组", offset + 1))?;
            parse_row(cells, &columns, offset + 1)
        })
        .collect()
}

fn column(index: &HashMap<&str, usize>, dbname: &str) -> Result<usize> {
    index.get(dbname).copied().ok_or_else(|| {
        anyhow!("物流公司列表缺少 {dbname} 列，页面结构可能已变化（列顺序按 dbname 取，不按下标）")
    })
}

fn parse_row(cells: &[Value], columns: &Columns, position: usize) -> Result<LogisticsCompany> {
    let id_text = cell_text(cells, columns.id, position, "id")?;
    let id: u64 = id_text
        .trim()
        .parse()
        .with_context(|| format!("物流公司列表第 {position} 行 id 不是正整数：{id_text}"))?;
    let raw_name = cell_text(cells, columns.name, position, "sort1")?;
    let (name, manual, connected) = clean_name(&raw_name);
    if name.is_empty() {
        bail!("物流公司列表第 {position} 行名称为空");
    }
    // 统一社会信用代码：列必须存在（缺列与其它列一样报错），值允许是 null（页面上就是空）。
    let code = {
        let value = cells
            .get(columns.code)
            .ok_or_else(|| anyhow!("物流公司列表第 {position} 行缺少 creditCode 列"))?;
        match value {
            Value::Null => String::new(),
            other => scalar_text(other)
                .ok_or_else(|| anyhow!("物流公司列表第 {position} 行 creditCode 不是标量"))?
                .trim()
                .to_string(),
        }
    };
    let importance_text = cell_text(cells, columns.importance, position, "gate1")?;
    let importance = match parse_importance(&importance_text) {
        Some(value) => value,
        None => {
            tracing::warn!(
                target: "logistics",
                position,
                raw = %importance_text,
                "重要指数不是数字，按 0 处理"
            );
            0
        }
    };
    let stop_text = cell_text(cells, columns.stop, position, "isStop")?;
    let display_stop = columns
        .stop_text
        .and_then(|at| cells.get(at))
        .and_then(scalar_text);
    let enabled = parse_enabled(&stop_text, display_stop.as_deref(), position)?;
    Ok(LogisticsCompany {
        id,
        name,
        code,
        importance,
        enabled,
        manual,
        connected,
    })
}

/// 重要指数偶发空串/`null`/小数写法（如 `389.0`），都不该让整份列表 502：非数字按 0。
fn parse_importance(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    if let Ok(value) = trimmed.parse::<i64>() {
        return Some(value);
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .map(|value| value as i64)
}

/// `isStop` 是主判据；异常值（例如升级后变成别的文本）回退到 `Stoptxt`，仍无法判定才报错。
fn parse_enabled(stop: &str, display: Option<&str>, position: usize) -> Result<bool> {
    match stop.trim() {
        "0" => Ok(true),
        "1" => Ok(false),
        other => match display.map(str::trim) {
            Some("启用") => {
                tracing::warn!(
                    target: "logistics",
                    position,
                    raw = %other,
                    "isStop 不是 0/1，按 Stoptxt=启用 处理"
                );
                Ok(true)
            }
            Some("停用") => {
                tracing::warn!(
                    target: "logistics",
                    position,
                    raw = %other,
                    "isStop 不是 0/1，按 Stoptxt=停用 处理"
                );
                Ok(false)
            }
            _ => bail!(
                "物流公司列表第 {position} 行 isStop 不是 0/1，Stoptxt 也不是启用/停用：{other}"
            ),
        },
    }
}

fn cell_text(cells: &[Value], at: usize, position: usize, dbname: &str) -> Result<String> {
    let value = cells
        .get(at)
        .ok_or_else(|| anyhow!("物流公司列表第 {position} 行缺少 {dbname} 列"))?;
    // null 按空串处理：important/isStop 的空值有专门的容错分支，id 空值仍会在解析时报错。
    match value {
        Value::Null => Ok(String::new()),
        other => scalar_text(other)
            .ok_or_else(|| anyhow!("物流公司列表第 {position} 行 {dbname} 不是标量")),
    }
}

/// 名称清洗：去 HTML 标签，剥离结尾的「（手动）」「（未对接）」后缀。
///
/// 「手动」= 人工维护（`manual=true`），「未对接」= 没有对接第三方运单接口
/// （`connected=false`）。只有完全没有后缀的记录才算已对接；手工维护的同样没有
/// 运单接口，所以 `manual=true` 时 `connected` 也是 false。
fn clean_name(raw: &str) -> (String, bool, bool) {
    let mut text = strip_tags(raw);
    let mut manual = false;
    let mut connected = true;
    while let Some(rest) = strip_suffix(&text, &mut manual, &mut connected) {
        text = rest;
    }
    if manual {
        connected = false;
    }
    (text.trim().to_string(), manual, connected)
}

fn strip_suffix(text: &str, manual: &mut bool, connected: &mut bool) -> Option<String> {
    let trimmed = text.trim_end();
    for suffix in ["（手动）", "(手动)"] {
        if let Some(rest) = trimmed.strip_suffix(suffix) {
            *manual = true;
            return Some(rest.to_string());
        }
    }
    for suffix in ["（未对接）", "(未对接)"] {
        if let Some(rest) = trimmed.strip_suffix(suffix) {
            *connected = false;
            return Some(rest.to_string());
        }
    }
    None
}

fn strip_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(if *flag { "1" } else { "0" }.to_string()),
        _ => None,
    }
}

/// 末页或服务端钳制时 pagesize 可以更小；为 0 或大于请求值才说明分页异常。
fn check_page_size(pagesize: u64) -> Result<()> {
    if pagesize == 0 || pagesize > u64::from(PAGE_SIZE) {
        bail!(
            "智邦物流公司列表 pagesize={pagesize}，超出请求的 {PAGE_SIZE}（末页可以更小），分页可能异常"
        );
    }
    Ok(())
}

fn parse_page_meta(value: &Value) -> Result<PageMeta> {
    let page = value
        .get("page")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("物流公司列表响应里没有 page，页面结构可能已变化"))?;
    let number = |name: &str| -> Result<u64> {
        page.get(name)
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("物流公司列表 page 缺少 {name}"))
    };
    Ok(PageMeta {
        recordcount: number("recordcount")?,
        pagesize: number("pagesize")?,
        pageindex: number("pageindex")?,
        pagecount: number("pagecount")?,
    })
}

/// 抓取一次完整列表：先 GET 页面取 viewstate，再按请求的 pageindex 翻页 POST `?jax=zb`。
async fn fetch_companies(upstream: &Upstream) -> Result<Vec<LogisticsCompany>> {
    let page = upstream
        .web_get(EXPRESS_COMPANY_PATH)
        .await
        .context("抓取智邦物流公司页失败")?;
    if page.status != 200 {
        bail!("智邦物流公司页返回 HTTP {}", page.status);
    }
    let state = parse_list_state(&page.body)?;

    let mut companies: Vec<LogisticsCompany> = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    // 第一页的 recordcount 是基准；后续页变小或为 0 都不覆盖它。
    let mut baseline: Option<u64> = None;
    let mut pagecount = 1u64;
    let mut pageindex = 1u32;
    loop {
        let form = build_form(&state, pageindex, baseline.unwrap_or(0), pagecount);
        let response = upstream
            .web_post_form_with(upstream.session(), EXPRESS_COMPANY_AJAX_PATH, &form)
            .await
            .with_context(|| format!("抓取智邦物流公司列表第 {pageindex} 页失败"))?;
        if response.status != 200 {
            bail!("智邦物流公司列表返回 HTTP {}", response.status);
        }
        // 错误信息只带状态码/类型/长度：上游 body 可能是登录页或含会话信息，落日志不安全。
        let value: Value = serde_json::from_str(&response.body).with_context(|| {
            format!(
                "智邦物流公司列表不是 JSON（HTTP {}，content-type={}，{} 字节）",
                response.status,
                response.content_type.as_deref().unwrap_or("未知"),
                response.body.len()
            )
        })?;
        let meta = parse_page_meta(&value)?;
        check_page_size(meta.pagesize)?;
        if meta.pageindex != u64::from(pageindex) {
            tracing::warn!(
                target: "logistics",
                requested = pageindex,
                echoed = meta.pageindex,
                "物流公司列表回显页号与请求不一致，按请求页号继续"
            );
        }
        baseline.get_or_insert(meta.recordcount);
        pagecount = meta.pagecount.max(1);
        for company in parse_rows(&value)? {
            if seen.insert(company.id) {
                companies.push(company);
            }
        }
        // 用「本次请求的 pageindex」推进，不信响应回显的页号。
        if u64::from(pageindex) >= pagecount {
            break;
        }
        if pageindex >= MAX_PAGES {
            bail!("物流公司列表分页超过 {MAX_PAGES} 页，分页参数可能异常");
        }
        pageindex += 1;
    }

    if companies.len() as u64 != baseline.unwrap_or(0) {
        bail!(
            "物流公司列表去重后 {} 行，recordcount={}（有重复行或分页取不全）",
            companies.len(),
            baseline.unwrap_or(0)
        );
    }
    Ok(companies)
}

pub struct Logistics {
    flight: TtlSingleFlight<Vec<LogisticsCompany>>,
}

/// 测试/默认抓取预算；生产路径按 `ZB_HTTP_TIMEOUT_SECONDS` 推算（含分页与重试余量）。
#[cfg(test)]
const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(120);

impl Logistics {
    pub fn new(cfg: Arc<Config>, upstream: Arc<Upstream>) -> Self {
        let ttl = cfg.logistics_ttl;
        let fetcher: Fetcher<Vec<LogisticsCompany>> = Arc::new(move || {
            let upstream = upstream.clone();
            Box::pin(async move {
                let companies = fetch_companies(&upstream).await?;
                tracing::info!(
                    target: "logistics",
                    count = companies.len(),
                    enabled = companies.iter().filter(|company| company.enabled).count(),
                    "物流公司列表解析成功"
                );
                Ok(companies)
            })
        });
        Self::with_timeouts(ttl, fetch_budget(&cfg), fetcher)
    }

    #[cfg(test)]
    fn with_fetcher(ttl: Duration, fetcher: Fetcher<Vec<LogisticsCompany>>) -> Self {
        Self::with_timeouts(ttl, DEFAULT_FETCH_TIMEOUT, fetcher)
    }

    fn with_timeouts(
        ttl: Duration,
        fetch_timeout: Duration,
        fetcher: Fetcher<Vec<LogisticsCompany>>,
    ) -> Self {
        Self {
            flight: TtlSingleFlight::new("物流公司列表", ttl, fetch_timeout, fetcher),
        }
    }

    /// 返回完整列表；`refresh=true` 绕过 TTL 强制抓取一次。
    pub async fn companies(
        &self,
        refresh: bool,
    ) -> std::result::Result<CompaniesReply, LogisticsError> {
        let snapshot = self
            .flight
            .get(refresh)
            .await
            .map_err(LogisticsError::Upstream)?;
        let companies = snapshot.value;
        Ok(CompaniesReply {
            enabled_count: companies.iter().filter(|company| company.enabled).count(),
            count: companies.len(),
            fetched_at: snapshot.fetched_at,
            stale: snapshot.stale,
            companies,
        })
    }
}

#[derive(Debug, Clone)]
pub struct CompaniesReply {
    pub count: usize,
    pub enabled_count: usize,
    pub fetched_at: String,
    pub stale: bool,
    /// 整份列表用 `Arc` 共享，普通请求不再克隆；只有 `enabled_only=1` 需要过滤时才复制。
    pub companies: Arc<Vec<LogisticsCompany>>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum LogisticsError {
    #[error("{0}")]
    Upstream(String),
}

impl From<LogisticsError> for ApiError {
    fn from(err: LogisticsError) -> Self {
        match err {
            LogisticsError::Upstream(message) => ApiError::upstream(message).with_hint(
                "确认智邦实例可访问、Web 会话有效（GET /v1/session）；恢复前若已有上次成功值会返回 stale:true",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;

    use super::*;

    const COLUMNS: [&str; 10] = [
        "id",
        "sort1",
        "creditCode",
        "gate1",
        "isStop",
        "Stoptxt",
        "Stopbtn",
        "Stopbtntips",
        "delShow",
        "detailShow",
    ];

    fn company(id: u64, name: &str, importance: i64, enabled: bool) -> LogisticsCompany {
        LogisticsCompany {
            id,
            name: name.to_string(),
            code: String::new(),
            importance,
            enabled,
            manual: false,
            connected: true,
        }
    }

    fn page_html(view_state: &str) -> String {
        format!(
            r#"<html><script>window.PageInitParams[0]={{"title":"设置物流公司","listview":{{"id":"MainList","viewstate":"{view_state}","loadstate":"noload","headers":[],"rows":[]}}}};</script></html>"#
        )
    }

    fn list_json(
        columns: &[&str],
        rows: &[Vec<Value>],
        recordcount: u64,
        pageindex: u64,
        pagecount: u64,
    ) -> Value {
        json!({
            "headers": columns
                .iter()
                .map(|dbname| json!({ "dbname": dbname, "title": dbname }))
                .collect::<Vec<_>>(),
            "rows": rows,
            "page": {
                "recordcount": recordcount,
                "pagesize": PAGE_SIZE,
                "pageindex": pageindex,
                "pagecount": pagecount,
            },
        })
    }

    fn row(id: Value, name: &str, code: Value, importance: Value, stop: Value) -> Vec<Value> {
        vec![
            id,
            json!(name),
            code,
            importance,
            stop,
            json!("启用"),
            json!("停用"),
            json!("您确定要停用此物流公司吗？"),
            json!(""),
            json!("none"),
        ]
    }

    #[test]
    fn reads_view_state_from_page_params() {
        let state = parse_list_state(&page_html("GZ$abc")).expect("页面模型里有 viewstate");
        assert_eq!(
            state,
            ListState {
                view_state: "GZ$abc".to_string(),
                list_view_id: "MainList".to_string(),
            }
        );
    }

    #[test]
    fn reads_view_state_from_hidden_input() {
        let html = r#"<html><body><input type="hidden" id="__viewstate_lvw_MainList"
            name="__viewstate_lvw_MainList" value="GZ$hidden"></body></html>"#;
        assert_eq!(
            parse_list_state(html).unwrap().view_state,
            "GZ$hidden".to_string()
        );
    }

    #[test]
    fn missing_view_state_is_an_error() {
        let err = parse_list_state("<html>login.ashx</html>").unwrap_err();
        assert!(
            format!("{err:#}").contains("PageInitParams"),
            "错误要指向页面结构：{err:#}"
        );
    }

    #[test]
    fn builds_the_measured_callback_form() {
        let state = ListState {
            view_state: "GZ$abc".to_string(),
            list_view_id: "MainList".to_string(),
        };
        let form = build_form(&state, 1, 0, 1);
        let map: HashMap<&str, &str> = form
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        assert_eq!(map["__Command"], "");
        assert_eq!(map["__ViewState"], "GZ$abc");
        assert_eq!(map["__ListViewID"], "MainList");
        assert_eq!(map["__HeadersConfig"], "[]");
        assert_eq!(map["__ListViewSubtotal"], "");
        assert_eq!(map["__ListViewUiInfo"], "{}");
        assert_eq!(map["__ajaxsign"], "1");
        assert_eq!(map["__sys_msgid"], "sdk_sys_ListViewCallBack");
        assert!(!map.contains_key("__SearchRecordID"));
        let info: Value = serde_json::from_str(map["__ListViewPageInfo"]).unwrap();
        assert_eq!(
            info,
            json!({
                "selpos": 0,
                "isdbsize": true,
                "recordcount": 0,
                "pagesize": 500,
                "pageindex": 1,
                "pagecount": 1,
                "IsApplyFormuled": 1,
                "NullDataNeedFormuled": 0,
                "endpos": 499,
            })
        );
    }

    #[test]
    fn later_pages_carry_record_count_and_end_position() {
        let state = ListState {
            view_state: "GZ$abc".to_string(),
            list_view_id: "MainList".to_string(),
        };
        let form = build_form(&state, 2, 387, 2);
        let info = form
            .iter()
            .find(|(key, _)| key == "__ListViewPageInfo")
            .map(|(_, value)| value)
            .expect("一定包含分页信息");
        let info: Value = serde_json::from_str(info).unwrap();
        assert_eq!(info["pageindex"], json!(2));
        assert_eq!(info["recordcount"], json!(387));
        assert_eq!(info["endpos"], json!(999));
    }

    #[test]
    fn indexes_columns_by_dbname_not_position() {
        let columns = ["isStop", "creditCode", "gate1", "sort1", "id", "Stoptxt"];
        let rows = vec![vec![
            json!(0),
            json!(""),
            json!(389),
            json!("示例物流<font color=red>（手动）</font>"),
            json!(974),
            json!("启用"),
        ]];
        let companies = parse_rows(&list_json(&columns, &rows, 1, 1, 1)).unwrap();
        assert_eq!(
            companies,
            vec![LogisticsCompany {
                id: 974,
                name: "示例物流".to_string(),
                code: String::new(),
                importance: 389,
                enabled: true,
                manual: true,
                connected: false,
            }]
        );
    }

    #[test]
    fn keeps_blank_code_and_disabled_flag() {
        let rows = vec![row(json!(7), "示例快递", json!(""), json!(0), json!(1))];
        let companies = parse_rows(&list_json(&COLUMNS, &rows, 1, 1, 1)).unwrap();
        assert_eq!(companies[0].code, "");
        assert!(!companies[0].enabled);
        assert_eq!(companies[0].importance, 0);
    }

    #[test]
    fn cleans_names_and_flags() {
        let cases = [
            (
                "示例物流<font color=red>（手动）</font>",
                "示例物流",
                true,
                false,
            ),
            ("示例快递（未对接）", "示例快递", false, false),
            ("示例快运", "示例快运", false, true),
            ("  <b>示例物流</b>（手动） ", "示例物流", true, false),
            ("示例物流(手动)", "示例物流", true, false),
            ("示例物流（手动）（未对接）", "示例物流", true, false),
            ("A&amp;B 物流", "A&B 物流", false, true),
        ];
        for (raw, name, manual, connected) in cases {
            assert_eq!(
                clean_name(raw),
                (name.to_string(), manual, connected),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn page_size_check_allows_smaller_last_pages_only() {
        assert!(check_page_size(500).is_ok());
        assert!(check_page_size(187).is_ok(), "末页可以更小");
        assert!(check_page_size(0).is_err());
        assert!(check_page_size(1000).is_err());
    }

    #[test]
    fn null_cells_use_fallbacks_while_null_id_still_fails() {
        let columns = ["id", "sort1", "creditCode", "gate1", "isStop", "Stoptxt"];
        let rows = vec![vec![
            json!(7),
            json!("示例物流"),
            json!(null),
            json!(null),
            json!(null),
            json!("停用"),
        ]];
        let companies = parse_rows(&list_json(&columns, &rows, 1, 1, 1)).unwrap();
        assert_eq!(companies[0].importance, 0, "gate1=null 按 0");
        assert!(!companies[0].enabled, "isStop=null 回退 Stoptxt=停用");
        assert_eq!(companies[0].code, "");

        let rows = vec![vec![
            json!(null),
            json!("示例物流"),
            json!(""),
            json!(1),
            json!(0),
            json!("启用"),
        ]];
        let err = parse_rows(&list_json(&columns, &rows, 1, 1, 1)).unwrap_err();
        assert!(format!("{err:#}").contains("id"), "{err:#}");
    }

    #[test]
    fn missing_column_is_an_error() {
        let columns = ["id", "sort1", "creditCode", "isStop"];
        let rows = vec![row(json!(1), "示例物流", json!(""), json!(0), json!(0))];
        let err = parse_rows(&list_json(&columns, &rows, 1, 1, 1)).unwrap_err();
        assert!(format!("{err:#}").contains("gate1"), "{err:#}");
    }

    #[test]
    fn empty_rows_is_an_error() {
        let err = parse_rows(&list_json(&COLUMNS, &[], 0, 1, 1)).unwrap_err();
        assert!(format!("{err:#}").contains("0 行"), "{err:#}");
    }

    #[test]
    fn blank_hidden_view_state_falls_back_to_page_params() {
        // 隐藏域存在但没渲染出值（空串/占位），必须回退到页面模型。
        let model = json!({"listview": {"id": "MainList", "viewstate": "GZ$fromparams"}});
        for value in ["", "{{viewstate}}"] {
            let html = format!(
                r#"<html><body><input type="hidden" name="__viewstate_lvw_MainList" value="{value}"></body><script>window.PageInitParams[0]={model};</script></html>"#
            );
            assert_eq!(parse_list_state(&html).unwrap().view_state, "GZ$fromparams");
        }
    }

    #[test]
    fn missing_credit_code_cell_is_an_error() {
        let columns = ["id", "sort1", "creditCode", "gate1", "isStop"];
        let rows = vec![vec![json!(1), json!("示例物流")]];
        let err = parse_rows(&list_json(&columns, &rows, 1, 1, 1)).unwrap_err();
        assert!(format!("{err:#}").contains("creditCode"), "{err:#}");
    }

    #[test]
    fn missing_rows_is_an_error() {
        let headers: Vec<Value> = ["id", "sort1", "creditCode", "gate1", "isStop"]
            .iter()
            .map(|dbname| json!({ "dbname": dbname }))
            .collect();
        let value = json!({
            "headers": headers,
            "page": { "recordcount": 0, "pagesize": 500, "pageindex": 1, "pagecount": 1 },
        });
        let err = parse_rows(&value).unwrap_err();
        assert!(format!("{err:#}").contains("rows"), "{err:#}");
    }

    #[test]
    fn odd_importance_values_do_not_fail_the_list() {
        let rows = vec![
            row(json!(1), "示例物流", json!(""), json!(""), json!(0)),
            row(json!(2), "示例快递", json!(""), json!("389.0"), json!(0)),
            row(json!(3), "示例快运", json!(""), json!("很高"), json!(0)),
        ];
        let companies = parse_rows(&list_json(&COLUMNS, &rows, 3, 1, 1)).unwrap();
        assert_eq!(
            companies
                .iter()
                .map(|company| company.importance)
                .collect::<Vec<_>>(),
            vec![0, 389, 0]
        );
    }

    #[test]
    fn unexpected_stop_flag_falls_back_to_stop_text() {
        // isStop 异常时按 Stoptxt 判定，不整份失败。
        let rows = vec![row(json!(1), "示例物流", json!(""), json!(1), json!("2"))];
        let companies = parse_rows(&list_json(&COLUMNS, &rows, 1, 1, 1)).unwrap();
        assert!(companies[0].enabled, "Stoptxt=启用 应当判为启用");

        // Stoptxt 也判不出来才报错。
        let rows = vec![vec![
            json!(2),
            json!("示例快递"),
            json!(""),
            json!(1),
            json!("??"),
            json!("??"),
        ]];
        let err = parse_rows(&list_json(&COLUMNS, &rows, 1, 1, 1)).unwrap_err();
        assert!(format!("{err:#}").contains("Stoptxt"), "{err:#}");
    }

    #[test]
    fn non_numeric_id_is_an_error() {
        let rows = vec![row(json!("abc"), "示例物流", json!(""), json!(1), json!(0))];
        let err = parse_rows(&list_json(&COLUMNS, &rows, 1, 1, 1)).unwrap_err();
        assert!(format!("{err:#}").contains("id"), "{err:#}");
    }

    #[tokio::test]
    async fn fetched_at_uses_erp_offset() {
        let fake = FakeFetcher::new(vec![Ok(vec![company(1, "示例物流", 1, true)])]);
        let logistics = fresh_logistics(&fake, Duration::from_secs(300));
        let stamp = logistics.companies(false).await.unwrap().fetched_at;
        assert!(stamp.ends_with("+08:00"), "{stamp}");
        assert_eq!(stamp.len(), 25, "{stamp}");
    }

    struct FakeFetcher {
        results: StdMutex<VecDeque<Result<Vec<LogisticsCompany>>>>,
        calls: AtomicUsize,
        delay_ms: AtomicU64,
    }

    impl FakeFetcher {
        fn new(results: Vec<Result<Vec<LogisticsCompany>>>) -> Arc<Self> {
            Arc::new(Self {
                results: StdMutex::new(results.into()),
                calls: AtomicUsize::new(0),
                delay_ms: AtomicU64::new(0),
            })
        }

        fn with_delay(self: Arc<Self>, delay: Duration) -> Arc<Self> {
            self.delay_ms
                .store(delay.as_millis() as u64, Ordering::SeqCst);
            self
        }

        fn fetcher(self: &Arc<Self>) -> Fetcher<Vec<LogisticsCompany>> {
            let this = self.clone();
            Arc::new(move || {
                this.calls.fetch_add(1, Ordering::SeqCst);
                let this = this.clone();
                Box::pin(async move {
                    let delay_ms = this.delay_ms.load(Ordering::SeqCst);
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    match this.results.lock().expect("测试锁未中毒").pop_front() {
                        Some(result) => result,
                        None => bail!("测试脚本里没有更多结果"),
                    }
                })
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    fn fresh_logistics(fake: &Arc<FakeFetcher>, ttl: Duration) -> Logistics {
        Logistics::with_fetcher(ttl, fake.fetcher())
    }

    #[tokio::test]
    async fn ttl_hit_skips_second_fetch() {
        let fake = FakeFetcher::new(vec![Ok(vec![
            company(1, "示例物流", 1, true),
            company(2, "示例快递", 0, false),
        ])]);
        let logistics = fresh_logistics(&fake, Duration::from_secs(300));

        let first = logistics.companies(false).await.unwrap();
        let second = logistics.companies(false).await.unwrap();
        assert_eq!(fake.calls(), 1);
        assert_eq!(first.count, 2);
        assert_eq!(first.enabled_count, 1);
        assert!(!second.stale);
        assert_eq!(first.fetched_at, second.fetched_at);
    }

    #[tokio::test]
    async fn refresh_bypasses_ttl() {
        let fake = FakeFetcher::new(vec![
            Ok(vec![company(1, "示例物流", 1, true)]),
            Ok(vec![company(2, "示例快递", 2, true)]),
        ]);
        let logistics = fresh_logistics(&fake, Duration::from_secs(300));
        assert_eq!(logistics.companies(false).await.unwrap().companies[0].id, 1);
        assert_eq!(logistics.companies(true).await.unwrap().companies[0].id, 2);
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn zero_ttl_always_fetches() {
        let fake = FakeFetcher::new(vec![
            Ok(vec![company(1, "示例物流", 1, true)]),
            Ok(vec![company(1, "示例物流", 1, true)]),
        ]);
        let logistics = fresh_logistics(&fake, Duration::ZERO);
        logistics.companies(false).await.unwrap();
        logistics.companies(false).await.unwrap();
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn refresh_failure_returns_stale_with_original_timestamp() {
        let fake = FakeFetcher::new(vec![
            Ok(vec![company(1, "示例物流", 1, true)]),
            Err(anyhow!("上游 502")),
        ]);
        let logistics = fresh_logistics(&fake, Duration::ZERO);
        let first = logistics.companies(false).await.unwrap();
        let second = logistics.companies(false).await.unwrap();
        assert!(second.stale);
        assert_eq!(second.fetched_at, first.fetched_at);
        assert_eq!(second.companies, first.companies);
    }

    #[tokio::test]
    async fn failure_without_cache_is_upstream_error() {
        let fake = FakeFetcher::new(vec![Err(anyhow!("上游 502"))]);
        let logistics = fresh_logistics(&fake, Duration::from_secs(300));
        match logistics.companies(false).await {
            Err(LogisticsError::Upstream(message)) => assert!(message.contains("上游 502")),
            other => panic!("应当返回上游错误：{other:?}"),
        }
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_fetch() {
        let fake = FakeFetcher::new(vec![Ok(vec![company(1, "示例物流", 1, true)])])
            .with_delay(Duration::from_millis(50));
        let logistics = Arc::new(fresh_logistics(&fake, Duration::from_secs(300)));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let logistics = logistics.clone();
            handles.push(tokio::spawn(async move {
                logistics.companies(false).await.unwrap().count
            }));
        }
        for handle in handles {
            assert_eq!(handle.await.unwrap(), 1);
        }
        assert_eq!(fake.calls(), 1);
    }

    /// 领队请求被取消（客户端断连、handler future 被 drop）后，inflight 必须复位：
    /// 后续请求能正常拿到列表，不能永久挂起。
    #[tokio::test]
    async fn cancelled_leader_does_not_wedge_the_list() {
        let fake = FakeFetcher::new(vec![
            Ok(vec![company(1, "示例物流", 1, true)]),
            Ok(vec![company(1, "示例物流", 1, true)]),
        ])
        .with_delay(Duration::from_millis(120));
        let logistics = Arc::new(fresh_logistics(&fake, Duration::ZERO));
        let leader = {
            let logistics = logistics.clone();
            tokio::spawn(async move { logistics.companies(false).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        leader.abort();
        let _ = leader.await;

        let reply = tokio::time::timeout(Duration::from_secs(5), logistics.companies(false))
            .await
            .expect("领队被取消后不应挂死")
            .expect("第二次请求应拿到列表");
        assert_eq!(reply.count, 1);
        assert!(fake.calls() <= 2, "最多重抓一次：{}", fake.calls());
    }

    #[tokio::test]
    async fn concurrent_forced_refreshes_share_one_fetch() {
        let fake = FakeFetcher::new(vec![Ok(vec![company(1, "示例物流", 1, true)])])
            .with_delay(Duration::from_millis(50));
        let logistics = Arc::new(fresh_logistics(&fake, Duration::from_secs(300)));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let logistics = logistics.clone();
            handles.push(tokio::spawn(async move {
                logistics.companies(true).await.unwrap().count
            }));
        }
        for handle in handles {
            assert_eq!(handle.await.unwrap(), 1);
        }
        assert_eq!(fake.calls(), 1);
    }

    #[test]
    fn upstream_error_maps_to_502_with_hint() {
        let err = ApiError::from(LogisticsError::Upstream("抓取失败".into()));
        assert_eq!(err.status, axum::http::StatusCode::BAD_GATEWAY);
        assert_eq!(err.code, "upstream_error");
        assert_eq!(err.message, "抓取失败");
        assert!(err.hint.is_some(), "502 要带排查 hint");
    }
}
