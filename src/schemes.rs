//! 价格方案（客户价格策略）镜像：抓取、解析、缓存、按客户/商品/单位查询。
//!
//! 数据来源是智邦 Web 端方案详情页内联的 window.PageInitParams[0]（详见 docs/REVERSE-ENGINEERING.md）。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::RwLock;

use crate::config::Config;
use crate::crypto;
use crate::upstream::Upstream;

const CUSTOMER_SCHEME_LIST_PATH: &str =
    "/SYSN/view/sales/ladderPrice/CustomerPriceSchemesList.ashx";
const CUSTOMER_SCHEME_LIST_AJAX_PATH: &str =
    "/SYSN/view/sales/ladderPrice/CustomerPriceSchemesList.ashx?jax=zb";
const CUSTOMER_SCHEME_PAGE_SIZE: u32 = 100;
const CUSTOMER_SCHEME_MAX_PAGES: u32 = 50;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UnitOption {
    pub unit_id: u64,
    pub unit_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchemeCustomer {
    pub customer_id: u64,
    pub customer_name: String,
    pub customer_code: String,
    pub contact: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchemeItem {
    pub product_id: u64,
    pub product_name: String,
    pub product_code: String,
    pub product_model: String,
    pub unit_id: u64,
    pub unit_name: String,
    pub units: Vec<UnitOption>,
    pub purchase_price: Option<String>,
    pub suggested_price: Option<String>,
    pub sale_price: Option<String>,
    /// 实际取价值：销售单价非空时用它，否则用建议售价
    pub price: Option<String>,
    pub remark: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Scheme {
    pub id: u64,
    pub title: String,
    pub is_tax: bool,
    pub customer_dimension: i64,
    pub ladder_price: bool,
    pub effect_time: String,
    pub effect_from: Option<String>,
    pub effect_to: Option<String>,
    pub order_index: i64,
    pub creator: String,
    pub created_at: String,
    pub remark: String,
    pub customers: Vec<SchemeCustomer>,
    pub items: Vec<SchemeItem>,
    #[serde(default)]
    pub fetched_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Mirrored {
    pub refreshed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub schemes: Vec<Scheme>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SyncSummary {
    pub reason: String,
    pub scanned: usize,
    pub parsed: usize,
    pub skipped: usize,
    pub failures: usize,
    pub schemes: usize,
    pub duration_ms: u64,
    pub refreshed_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Lookup {
    pub customer_id: u64,
    pub product_id: u64,
    pub unit_id: u64,
    pub found: bool,
    pub price: Option<String>,
    pub price_e4: Option<i64>,
    pub unit_name: Option<String>,
    pub scheme_id: Option<u64>,
    pub scheme_title: Option<String>,
    pub effect_from: Option<String>,
    pub effect_to: Option<String>,
    pub effective_now: bool,
    pub source: &'static str,
    pub refreshed_at: Option<DateTime<Utc>>,
}

pub struct Mirror {
    data: RwLock<Mirrored>,
    last_error: RwLock<Option<String>>,
    path: PathBuf,
}

impl Mirror {
    pub fn new(state_dir: &Path) -> Arc<Self> {
        let path = state_dir.join("price-schemes.json");
        let mirror = Self {
            data: RwLock::new(Mirrored::default()),
            last_error: RwLock::new(None),
            path,
        };
        Arc::new(mirror)
    }

    /// 启动时加载上次镜像，先服务再刷新。
    pub async fn load_from_disk(&self) -> Result<bool> {
        if !self.path.exists() {
            return Ok(false);
        }
        let text = tokio::fs::read_to_string(&self.path)
            .await
            .with_context(|| format!("读取镜像失败：{}", self.path.display()))?;
        let data: Mirrored = serde_json::from_str(&text)
            .with_context(|| format!("镜像文件不是合法 JSON：{}", self.path.display()))?;
        let count = data.schemes.len();
        *self.data.write().await = data;
        tracing::info!(target: "mirror", count, path = %self.path.display(), "已载入本地价格方案镜像");
        Ok(true)
    }

    pub async fn snapshot(&self) -> Mirrored {
        self.data.read().await.clone()
    }

    pub async fn scheme(&self, id: u64) -> Option<Scheme> {
        self.data
            .read()
            .await
            .schemes
            .iter()
            .find(|s| s.id == id)
            .cloned()
    }

    pub async fn last_error(&self) -> Option<String> {
        self.last_error.read().await.clone()
    }

    async fn replace(&self, schemes: Vec<Scheme>, refreshed_at: DateTime<Utc>) -> Result<()> {
        let data = Mirrored {
            refreshed_at: Some(refreshed_at),
            schemes,
        };
        if let Some(dir) = self.path.parent() {
            tokio::fs::create_dir_all(dir)
                .await
                .with_context(|| format!("创建状态目录失败：{}", dir.display()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let text = serde_json::to_vec_pretty(&data)?;
        tokio::fs::write(&tmp, &text).await?;
        tokio::fs::rename(&tmp, &self.path).await?;
        *self.data.write().await = data;
        *self.last_error.write().await = None;
        Ok(())
    }

    pub async fn lookup(&self, customer_id: u64, product_id: u64, unit_id: u64) -> Lookup {
        let data = self.data.read().await;
        let now = erp_now();
        // 排序键：(是否在有效期内, 方案重要指数)，有效期内的方案优先，其次按重要指数。
        let mut best: Option<((bool, i64), &Scheme, &SchemeItem)> = None;

        for scheme in &data.schemes {
            if !scheme
                .customers
                .iter()
                .any(|c| c.customer_id == customer_id)
            {
                continue;
            }
            let active = within(scheme, now);
            for item in &scheme.items {
                if item.product_id != product_id {
                    continue;
                }
                if unit_id != 0 && item.unit_id != unit_id {
                    continue;
                }
                let rank = (active, scheme.order_index);
                if best
                    .as_ref()
                    .is_none_or(|(best_rank, _, _)| rank > *best_rank)
                {
                    best = Some((rank, scheme, item));
                }
            }
        }

        let effective_now = best.as_ref().map(|(rank, _, _)| rank.0).unwrap_or(false);

        match best {
            Some((_, scheme, item)) => Lookup {
                customer_id,
                product_id,
                unit_id: if unit_id == 0 { item.unit_id } else { unit_id },
                found: true,
                price: item.price.clone(),
                price_e4: item.price.as_deref().and_then(decimal_to_e4),
                unit_name: Some(item.unit_name.clone()),
                scheme_id: Some(scheme.id),
                scheme_title: Some(scheme.title.clone()),
                effect_from: scheme.effect_from.clone(),
                effect_to: scheme.effect_to.clone(),
                effective_now,
                source: "scheme",
                refreshed_at: data.refreshed_at,
            },
            None => Lookup {
                customer_id,
                product_id,
                unit_id,
                found: false,
                price: None,
                price_e4: None,
                unit_name: None,
                scheme_id: None,
                scheme_title: None,
                effect_from: None,
                effect_to: None,
                effective_now: false,
                source: "scheme",
                refreshed_at: data.refreshed_at,
            },
        }
    }
}

/// 智邦实例运行在 +08:00，方案有效期是本地时间字符串；固定按 +08:00 解释，
/// 避免宿主机时区不同导致有效期判断偏移。
pub(crate) const ERP_UTC_OFFSET_HOURS: i32 = 8;

fn erp_now() -> chrono::NaiveDateTime {
    let offset =
        chrono::FixedOffset::east_opt(ERP_UTC_OFFSET_HOURS * 3600).expect("固定偏移必然合法");
    Utc::now().with_timezone(&offset).naive_local()
}

fn within(scheme: &Scheme, now: chrono::NaiveDateTime) -> bool {
    within_bounds(&scheme.effect_from, &scheme.effect_to, now)
}

/// 有效期时间串的格式：智邦 ERP 本地时间，精确到秒。
const EFFECT_TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// 解析单个边界：None / 空串 = 不限；其余必须能解析，否则视为畸形。
fn bound(raw: &Option<String>) -> std::result::Result<Option<chrono::NaiveDateTime>, ()> {
    match raw.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(s) => chrono::NaiveDateTime::parse_from_str(s, EFFECT_TIME_FORMAT)
            .map(Some)
            .map_err(|_| ()),
    }
}

/// 有效期判定。任一边界畸形都返回 false（不生效），绝不把畸形值当成“不限”。
fn within_bounds(
    effect_from: &Option<String>,
    effect_to: &Option<String>,
    now: chrono::NaiveDateTime,
) -> bool {
    let (Ok(from), Ok(to)) = (bound(effect_from), bound(effect_to)) else {
        return false;
    };
    from.is_none_or(|f| now >= f) && to.is_none_or(|t| now <= t)
}

/// 单次刷新第一阶段的结果：抓到什么、跳过了什么、失败了什么。
struct Collected {
    /// 本次枚举的 Id 数
    scanned: usize,
    /// 本次成功解析的方案
    schemes: Vec<Scheme>,
    /// 无效空壳 Id 数（页面过小 / 没有 PageInitParams）
    skipped: usize,
    /// 抓取或解析失败的 Id 数
    failures: usize,
    /// 失败样例（最多 FAILURE_SAMPLES 条），用于日志与错误文案
    failure_samples: Vec<String>,
}

/// 错误文案里保留的失败样例条数
const FAILURE_SAMPLES: usize = 5;

/// 全有或全无：有失败或一个方案都没解析到，就整次失败、保留旧镜像；
/// 错误文案里的失败样例最多 `FAILURE_SAMPLES` 条。
fn refresh_verdict(collected: &Collected) -> std::result::Result<(), String> {
    if collected.failures > 0 {
        let mut message = format!(
            "本次刷新有 {} 个方案抓取或解析失败（扫描 {}，成功 {}，跳过 {}），保留旧镜像",
            collected.failures,
            collected.scanned,
            collected.schemes.len(),
            collected.skipped
        );
        if !collected.failure_samples.is_empty() {
            let samples: Vec<&str> = collected
                .failure_samples
                .iter()
                .take(FAILURE_SAMPLES)
                .map(String::as_str)
                .collect();
            message.push_str(&format!("；失败样例：{}", samples.join("；")));
        }
        return Err(message);
    }
    if collected.schemes.is_empty() {
        return Err(format!(
            "本次刷新没有解析到任何价格方案（扫描 {}，失败 {}），保留旧镜像",
            collected.scanned, collected.failures
        ));
    }
    Ok(())
}

pub struct Syncer {
    cfg: Arc<Config>,
    upstream: Arc<Upstream>,
    mirror: Arc<Mirror>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SchemeListState {
    view_state: String,
    list_view_id: String,
    page: SchemePageMeta,
    pageindex: u64,
    pagesize: u64,
    headers: Value,
    ui: Value,
    report_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SchemePageMeta {
    recordcount: u64,
    pagecount: u64,
    pagesize: u64,
}

#[derive(Default)]
struct SchemePages {
    ids: Vec<u64>,
    seen: HashSet<u64>,
    recordcount: Option<u64>,
    pagecount: Option<u64>,
}

impl SchemePages {
    fn push_page(
        &mut self,
        requested_pageindex: u32,
        expected: SchemePageMeta,
        value: &Value,
    ) -> Result<bool> {
        let meta = parse_scheme_page_meta(value)?;
        if requested_pageindex == 0 || u64::from(requested_pageindex) > meta.pagecount.max(1) {
            bail!("客户价格策略列表请求页码超出范围");
        }
        if meta.pagecount > u64::from(CUSTOMER_SCHEME_MAX_PAGES) {
            bail!("客户价格策略列表分页超过 {CUSTOMER_SCHEME_MAX_PAGES} 页");
        }
        if value
            .get("page")
            .and_then(|page| page.get("pageindex"))
            .and_then(Value::as_u64)
            != Some(u64::from(requested_pageindex))
        {
            bail!("客户价格策略列表响应页码与请求不一致");
        }
        if meta.recordcount != expected.recordcount
            || meta.pagecount != expected.pagecount
            || meta.pagesize != expected.pagesize
        {
            bail!("客户价格策略列表回调分页信息与首次回调不一致");
        }
        if let Some(recordcount) = self.recordcount {
            if recordcount != meta.recordcount || self.pagecount != Some(meta.pagecount) {
                bail!("客户价格策略列表分页总数在翻页时变化");
            }
        } else {
            self.recordcount = Some(meta.recordcount);
            self.pagecount = Some(meta.pagecount);
        }
        if u64::from(requested_pageindex) != self.ids.len() as u64 / meta.pagesize + 1 {
            bail!("客户价格策略列表页序不连续");
        }
        let ids = scheme_ids_from_page(value)?;
        let expected_rows = meta
            .recordcount
            .saturating_sub((u64::from(requested_pageindex) - 1) * meta.pagesize)
            .min(meta.pagesize);
        if ids.len() as u64 != expected_rows {
            bail!("客户价格策略列表行数与分页信息不一致");
        }
        for id in ids {
            if !self.seen.insert(id) {
                bail!("客户价格策略列表分页出现重复 ID {id}");
            }
            self.ids.push(id);
        }
        let complete = u64::from(requested_pageindex) >= meta.pagecount;
        if complete && self.ids.len() as u64 != self.recordcount.unwrap_or(0) {
            bail!(
                "客户价格策略列表读取 {} 条，recordcount={}，分页不完整",
                self.ids.len(),
                self.recordcount.unwrap_or(0)
            );
        }
        Ok(complete)
    }
}

fn parse_scheme_list_state(html: &str) -> Result<SchemeListState> {
    let value = extract_page_params(html)?;
    scheme_list_state(&value["listview"])
}

fn scheme_list_state(value: &Value) -> Result<SchemeListState> {
    let listview = value
        .as_object()
        .context("客户价格策略列表页缺少 listview")?;
    let view_state = listview
        .get("viewstate")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .context("客户价格策略列表页缺少 viewstate")?
        .trim()
        .to_string();
    let list_view_id = listview
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .context("客户价格策略列表页缺少 listview id")?
        .trim()
        .to_string();
    let page_value = listview
        .get("page")
        .context("客户价格策略列表页缺少 listview.page 分页信息")?;
    let page = SchemePageMeta {
        recordcount: page_number(page_value, "recordcount")?,
        pagecount: page_number(page_value, "pagecount")?,
        pagesize: page_number(page_value, "pagesize")?,
    };
    let pageindex = page_number(page_value, "pageindex")?;
    let pagesize = page.pagesize;
    if pagesize == 0 || pagesize > u64::from(CUSTOMER_SCHEME_PAGE_SIZE) {
        bail!("客户价格策略列表壳 pagesize={pagesize}，分页参数异常");
    }
    if (page.recordcount > 0 && page.pagecount == 0)
        || pageindex == 0
        || pageindex > page.pagecount.max(1)
    {
        bail!("客户价格策略列表壳分页信息不一致");
    }
    Ok(SchemeListState {
        view_state,
        list_view_id,
        page,
        pageindex,
        pagesize,
        headers: listview
            .get("headers")
            .cloned()
            .context("列表缺少 headers")?,
        ui: listview.get("ui").cloned().context("列表缺少 ui")?,
        report_id: listview
            .get("reportsearchrecordid")
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_default(),
    })
}

fn page_number(value: &Value, name: &str) -> Result<u64> {
    value
        .get(name)
        .and_then(Value::as_u64)
        .with_context(|| format!("客户价格策略分页信息缺少有效 {name}"))
}

fn scheme_list_form(
    state: &SchemeListState,
    pageindex: u32,
    recordcount: u64,
    pagecount: u64,
) -> Vec<(String, String)> {
    let page_info = serde_json::json!({
        "selpos": 0, "isdbsize": true, "recordcount": recordcount,
        "pagesize": state.pagesize, "pageindex": pageindex, "pagecount": pagecount,
        "IsApplyFormuled": 1, "NullDataNeedFormuled": 0,
        "endpos": state.pagesize - 1, "startpos": null,
    });
    vec![
        ("__Command".into(), String::new()),
        ("__ViewState".into(), state.view_state.clone()),
        ("__ListViewID".into(), state.list_view_id.clone()),
        ("__HeadersConfig".into(), state.headers.to_string()),
        ("__ListViewPageInfo".into(), page_info.to_string()),
        ("__ListViewSubtotal".into(), String::new()),
        ("__ListViewUiInfo".into(), state.ui.to_string()),
        ("__SearchRecordID".into(), state.report_id.clone()),
        ("__ajaxsign".into(), "1".into()),
        ("__sys_msgid".into(), "sdk_sys_ListViewCallBack".into()),
    ]
}

/// 原始 noload 壳必须先初始化报表查询，之后才有可分页的 listview viewstate。
fn scheme_report_form(root: &Value) -> Result<Vec<(String, String)>> {
    let lv = &root["listview"];
    let searchs = root["searchs"].as_array().context("报表缺少 searchs")?;
    let mut searches = Vec::new();
    for field in searchs {
        let name = field["dbname"].as_str().context("检索字段缺少 dbname")?;
        let format = field["drformat"].as_str().unwrap_or("text");
        // 全量镜像不应用页面默认日期或已保存检索，数组检索必须显式传空数组。
        let value = if format == "array" {
            serde_json::json!([])
        } else {
            Value::String(String::new())
        };
        searches.push(serde_json::json!({"n": name, "v": value, "t": format}));
    }
    Ok(vec![
        ("__msgid".into(), "ReportCallBack".into()),
        ("__ajaxsign".into(), "1".into()),
        ("__Command".into(), String::new()),
        (
            "__ViewState".into(),
            root["viewstate"]
                .as_str()
                .context("报表缺少 viewstate")?
                .into(),
        ),
        ("__SortKey".into(), String::new()),
        ("__DefSortKey".into(), String::new()),
        ("__SearchDatas".into(), Value::Array(searches).to_string()),
        (
            "__UrlAttributes".into(),
            serde_json::json!([{"n":"SearchMode","v":0,"t":""}]).to_string(),
        ),
        ("__ListViewUiInfo".into(), lv["ui"].to_string()),
        ("__HeadersConfig".into(), lv["headers"].to_string()),
        ("__TreeInfo".into(), String::new()),
        ("__ListViewPageInfo".into(), lv["page"].to_string()),
        ("__ListViewSubtotal".into(), String::new()),
    ])
}

fn parse_scheme_page_meta(value: &Value) -> Result<SchemePageMeta> {
    let page = value
        .get("page")
        .and_then(Value::as_object)
        .context("客户价格策略列表响应缺少 page 分页信息")?;
    let number = |name: &str| {
        page.get(name)
            .and_then(Value::as_u64)
            .with_context(|| format!("客户价格策略列表 page 缺少有效 {name}"))
    };
    let recordcount = number("recordcount")?;
    let pagecount = number("pagecount")?;
    let pagesize = number("pagesize")?;
    // 回调 pagesize 是后续分页的权威值，noload 页面壳可能使用不同默认值。
    if pagesize == 0 || pagesize > u64::from(CUSTOMER_SCHEME_PAGE_SIZE) {
        bail!("客户价格策略列表 pagesize={pagesize}，分页参数异常");
    }
    if recordcount > 0 && pagecount == 0 {
        bail!("客户价格策略列表 recordcount 非零但 pagecount 为零");
    }
    if pagecount != recordcount.div_ceil(pagesize) {
        bail!("客户价格策略列表 pagecount 与 recordcount/pagesize 不一致");
    }
    Ok(SchemePageMeta {
        recordcount,
        pagecount,
        pagesize,
    })
}

fn scheme_ids_from_page(value: &Value) -> Result<Vec<u64>> {
    let headers = value
        .get("headers")
        .and_then(Value::as_array)
        .context("客户价格策略列表响应缺少 headers")?;
    let id_index = headers
        .iter()
        .position(|header| header.get("dbname").and_then(Value::as_str) == Some("ID"))
        .context("客户价格策略列表响应缺少 ID 列")?;
    let rows = value
        .get("rows")
        .and_then(Value::as_array)
        .context("客户价格策略列表响应缺少 rows")?;
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let cell = row
                .as_array()
                .and_then(|cells| cells.get(id_index))
                .with_context(|| format!("客户价格策略列表第 {} 行缺少 ID", index + 1))?;
            let id = match cell {
                Value::Number(number) => number.as_u64(),
                Value::String(text) => text.trim().parse().ok(),
                _ => None,
            }
            .filter(|id| *id > 0)
            .with_context(|| format!("客户价格策略列表第 {} 行 ID 无效", index + 1))?;
            Ok(id)
        })
        .collect()
}

async fn fetch_scheme_ids(upstream: &Upstream) -> Result<Vec<u64>> {
    let page = upstream
        .web_get(CUSTOMER_SCHEME_LIST_PATH)
        .await
        .context("抓取智邦客户价格策略列表页失败")?;
    if page.status != 200 {
        bail!("客户价格策略列表页返回 HTTP {}", page.status);
    }
    let root = extract_page_params(&page.body)?;
    let mut state = parse_scheme_list_state(&page.body)?;
    let mut initial = None;
    if root["listview"]["loadstate"].as_str() == Some("noload") {
        let form = scheme_report_form(&root)?;
        let response = upstream
            .web_post_form_with(upstream.session(), CUSTOMER_SCHEME_LIST_AJAX_PATH, &form)
            .await
            .context("初始化客户价格策略报表失败")?;
        if response.status != 200 {
            bail!("初始化客户价格策略报表返回 HTTP {}", response.status);
        }
        let value = parse_scheme_callback(&response)?;
        let value = value.get("listview").unwrap_or(&value).clone();
        state = scheme_list_state(&value)?;
        initial = Some(value);
    }
    let mut pages = SchemePages::default();
    let mut pageindex = u32::try_from(state.pageindex)?;
    if pageindex != 1 {
        bail!("客户价格策略初始页码不是 1");
    }
    let mut expected_page = state.page;
    if let Some(value) = initial {
        expected_page = parse_scheme_page_meta(&value)?;
        state.page = expected_page;
        state.pagesize = expected_page.pagesize;
        if pages.push_page(1, expected_page, &value)? {
            return Ok(pages.ids);
        }
        pageindex = 2;
    }
    loop {
        if pageindex > CUSTOMER_SCHEME_MAX_PAGES {
            bail!("客户价格策略列表分页超过 {CUSTOMER_SCHEME_MAX_PAGES} 页");
        }
        let form = scheme_list_form(
            &state,
            pageindex,
            pages.recordcount.unwrap_or(state.page.recordcount),
            pages.pagecount.unwrap_or(state.page.pagecount),
        );
        let response = upstream
            .web_post_form_with(upstream.session(), CUSTOMER_SCHEME_LIST_AJAX_PATH, &form)
            .await
            .with_context(|| format!("抓取智邦客户价格策略列表第 {pageindex} 页失败"))?;
        if response.status != 200 {
            bail!(
                "客户价格策略列表第 {pageindex} 页返回 HTTP {}",
                response.status
            );
        }
        let value = parse_scheme_callback(&response)?;
        if pages.recordcount.is_none() {
            expected_page = parse_scheme_page_meta(&value)?;
            state.page = expected_page;
            state.pagesize = expected_page.pagesize;
        }
        if pages.push_page(pageindex, expected_page, &value)? {
            return Ok(pages.ids);
        }
        pageindex += 1;
    }
}

fn parse_scheme_callback(response: &crate::upstream::WebPage) -> Result<Value> {
    let body = response.body.trim_start();
    if body.starts_with("<ajaxscript>") {
        bail!("客户价格策略列表回调返回 ajaxscript；请核对 __sys_msgid=sdk_sys_ListViewCallBack 与 listview.viewstate");
    }
    serde_json::from_str(body).with_context(|| {
        format!(
            "客户价格策略列表回调不是 JSON（HTTP {}，content-type={}，{} 字节）；请核对列表回调身份与 listview.viewstate",
            response.status,
            response.content_type.as_deref().unwrap_or("未知"),
            response.body.len()
        )
    })
}

impl Syncer {
    pub fn new(cfg: Arc<Config>, upstream: Arc<Upstream>, mirror: Arc<Mirror>) -> Self {
        Self {
            cfg,
            upstream,
            mirror,
        }
    }

    pub fn mirror(&self) -> &Arc<Mirror> {
        &self.mirror
    }

    /// 刷新镜像：先完整抓取解析，再一次性替换。任一步失败都不动旧镜像。
    pub async fn refresh(&self, reason: &str) -> Result<SyncSummary> {
        let started = Instant::now();
        let collected = self.collect().await;
        self.commit(reason, collected, started).await
    }

    /// 第一阶段：枚举、抓取、解析。只读上游，不触碰镜像与状态文件。
    async fn collect(&self) -> Collected {
        let ids: Vec<u32> = match &self.cfg.scheme_ids {
            Some(ids) => ids.clone(),
            None => match fetch_scheme_ids(&self.upstream).await {
                Ok(ids) => match ids
                    .into_iter()
                    .map(u32::try_from)
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(ids) => ids,
                    Err(err) => {
                        return Collected {
                            scanned: 0,
                            schemes: Vec::new(),
                            skipped: 0,
                            failures: 1,
                            failure_samples: vec![format!("客户价格策略 Id 超出支持范围: {err}")],
                        }
                    }
                },
                Err(err) => {
                    return Collected {
                        scanned: 0,
                        schemes: Vec::new(),
                        skipped: 0,
                        failures: 1,
                        failure_samples: vec![format!("客户价格策略列表: {err:#}")],
                    }
                }
            },
        };
        let mut collected = Collected {
            scanned: ids.len(),
            schemes: Vec::new(),
            skipped: 0,
            failures: 0,
            failure_samples: Vec::new(),
        };

        for id in ids {
            let path = format!(
                "/SYSN/view/sales/ladderPrice/CustomerPriceSchemes.ashx?ord={}&view=details",
                encode_mask(&crypto::mask_ord(id as u64))
            );
            let reason = match self.upstream.web_get(&path).await {
                Ok(page) => {
                    if page.body.len() < 20_000 || !page.body.contains("PageInitParams") {
                        collected.skipped += 1;
                        tracing::debug!(target: "mirror", id, bytes = page.body.len(), "跳过无效方案 Id");
                        continue;
                    }
                    match parse_scheme(&page.body, id as u64) {
                        Ok(scheme) => {
                            tracing::debug!(
                                target: "mirror",
                                id = scheme.id,
                                title = %scheme.title,
                                customers = scheme.customers.len(),
                                items = scheme.items.len(),
                                "解析价格方案"
                            );
                            collected.schemes.push(scheme);
                            continue;
                        }
                        Err(err) => format!("{err:#}"),
                    }
                }
                Err(err) => format!("{err:#}"),
            };
            collected.failures += 1;
            tracing::warn!(target: "mirror", id, error = %reason, "价格方案抓取或解析失败");
            if collected.failure_samples.len() < FAILURE_SAMPLES {
                collected.failure_samples.push(format!("{id}: {reason}"));
            }
        }
        collected
    }

    /// 第二阶段：判定、落盘。判定失败时写 last_error 并保留旧镜像。
    async fn commit(
        &self,
        reason: &str,
        collected: Collected,
        started: Instant,
    ) -> Result<SyncSummary> {
        if let Err(message) = refresh_verdict(&collected) {
            *self.mirror.last_error.write().await = Some(message.clone());
            tracing::error!(
                target: "mirror",
                reason = %reason,
                error = %message,
                "价格方案刷新失败，保留旧镜像"
            );
            bail!(message);
        }

        let parsed = collected.schemes.len();
        let mut schemes = collected.schemes;
        schemes.sort_by_key(|a| a.id);
        let refreshed_at = Utc::now();
        for scheme in &mut schemes {
            scheme.fetched_at = Some(refreshed_at);
        }
        if let Err(err) = self.mirror.replace(schemes, refreshed_at).await {
            let message = format!("价格方案镜像写入失败，保留旧镜像：{err:#}");
            *self.mirror.last_error.write().await = Some(message.clone());
            tracing::error!(
                target: "mirror",
                reason = %reason,
                error = %format!("{err:#}"),
                "价格方案镜像写入失败，保留旧镜像"
            );
            bail!(message);
        }

        let summary = SyncSummary {
            reason: reason.to_string(),
            scanned: collected.scanned,
            parsed,
            skipped: collected.skipped,
            failures: collected.failures,
            schemes: parsed,
            duration_ms: started.elapsed().as_millis() as u64,
            refreshed_at,
        };
        tracing::info!(
            target: "mirror",
            scanned = summary.scanned,
            parsed = summary.parsed,
            schemes = summary.schemes,
            skipped = summary.skipped,
            failures = summary.failures,
            duration_ms = summary.duration_ms,
            reason = %reason,
            "价格方案镜像刷新完成"
        );
        Ok(summary)
    }
}

pub(crate) fn encode_mask(mask: &str) -> String {
    mask.replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D")
}

/// 解析方案详情页：找到 window.PageInitParams[0]= 之后的花括号块。
pub fn parse_scheme(html: &str, requested_id: u64) -> Result<Scheme> {
    let value = extract_page_params(html)?;
    let groups = value
        .get("groups")
        .and_then(|g| g.as_array())
        .context("PageInitParams 缺少 groups")?;

    let fields = groups
        .first()
        .and_then(|g| g.get("fields"))
        .and_then(|f| f.as_array())
        .context("方案页缺少基本字段组")?;
    let fields = field_map(fields);

    let id = text(&fields, "Id")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(requested_id);
    if !fields.contains_key("EffectTime") {
        bail!("方案 {id} 缺少 EffectTime 字段，页面结构可能已变化");
    }
    let effect_time = text(&fields, "EffectTime").unwrap_or_default();
    let (effect_from, effect_to) = split_effect_time(&effect_time)
        .with_context(|| format!("方案 {id} 的有效期无法解析，原始值 {effect_time:?}"))?;

    let customers = groups
        .get(1)
        .and_then(rows_of_group)
        .map(|(headers, rows)| parse_customers(&headers, &rows))
        .unwrap_or_default();
    let items = groups
        .get(2)
        .and_then(rows_of_group)
        .map(|(headers, rows)| parse_items(&headers, &rows))
        .unwrap_or_default();

    if customers.is_empty() && items.is_empty() {
        bail!("方案 {id} 没有客户行也没有商品行");
    }

    Ok(Scheme {
        id,
        title: text(&fields, "Title").unwrap_or_default(),
        is_tax: text(&fields, "IsTax").as_deref() == Some("1"),
        customer_dimension: text(&fields, "CustomerDimension")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        ladder_price: text(&fields, "LadderPrice").as_deref() == Some("1"),
        effect_time,
        effect_from,
        effect_to,
        order_index: text(&fields, "OrderIndex")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        creator: text(&fields, "CreatorName").unwrap_or_default(),
        created_at: text(&fields, "InDate").unwrap_or_default(),
        remark: text(&fields, "Remark").unwrap_or_default(),
        customers,
        items,
        fetched_at: None,
    })
}

fn extract_page_params(html: &str) -> Result<Value> {
    const MARKER: &str = "PageInitParams[0]=";
    let start = html
        .find(MARKER)
        .ok_or_else(|| anyhow::anyhow!("页面里没有 {MARKER}，可能是登录页或方案不存在"))?
        + MARKER.len();
    let bytes = html.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut end = None;
    for (offset, &byte) in bytes[start..].iter().enumerate() {
        let ch = byte as char;
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(start + offset + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end.ok_or_else(|| anyhow::anyhow!("PageInitParams 花括号不配对"))?;
    serde_json::from_str(&html[start..end]).context("PageInitParams 不是合法 JSON")
}

fn field_map(fields: &[Value]) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    for field in fields {
        if let (Some(name), Some(value)) = (
            field.get("dbname").and_then(|v| v.as_str()),
            field.get("value"),
        ) {
            map.insert(name.to_string(), value.clone());
        }
    }
    map
}

fn text(fields: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    let value = fields.get(key)?;
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::String(_) | Value::Null => None,
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "1".into() } else { "0".into() }),
        _ => None,
    }
}

fn rows_of_group(group: &Value) -> Option<(Vec<String>, Vec<Value>)> {
    let listview = group.get("fields")?.as_array()?.first()?.get("listview")?;
    let headers = listview
        .get("headers")?
        .as_array()?
        .iter()
        .map(|h| {
            h.get("dbname")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        })
        .collect::<Vec<_>>();
    let rows = listview
        .get("rows")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    Some((headers, rows))
}

fn column(headers: &[String], row: &Value, name: &str) -> Option<Value> {
    let index = headers.iter().position(|h| h == name)?;
    row.as_array()?.get(index).cloned()
}

fn cell_text(headers: &[String], row: &Value, name: &str) -> String {
    match column(headers, row, name) {
        Some(Value::String(s)) => s,
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn parse_customers(headers: &[String], rows: &[Value]) -> Vec<SchemeCustomer> {
    rows.iter()
        .filter_map(|row| {
            let customer_id = column(headers, row, "CustomerId")
                .and_then(value_u64)
                .or_else(|| json_fieldvalue(&cell_text(headers, row, "TelId")))
                .filter(|id| *id > 0)?;
            let name = json_fieldtitle(&cell_text(headers, row, "TelId"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| cell_text(headers, row, "companyTitle"));
            Some(SchemeCustomer {
                customer_id,
                customer_name: name,
                customer_code: cell_text(headers, row, "Khid"),
                contact: cell_text(headers, row, "PersonName"),
            })
        })
        .collect()
}

fn parse_items(headers: &[String], rows: &[Value]) -> Vec<SchemeItem> {
    rows.iter()
        .filter_map(|row| {
            let product_id = column(headers, row, "ProductId").and_then(value_u64)?;
            if product_id == 0 {
                return None;
            }
            let unit_cell = cell_text(headers, row, "Unit");
            let unit_id = json_fieldvalue(&unit_cell)
                .unwrap_or_else(|| unit_cell.trim().parse::<u64>().unwrap_or(0));
            let units = unit_options(&unit_cell);
            let unit_name = units
                .iter()
                .find(|u| u.unit_id == unit_id)
                .map(|u| u.unit_name.clone())
                .unwrap_or_default();
            let sale_price = non_empty(cell_text(headers, row, "SalePriceFormula"));
            let suggested_price = non_empty(cell_text(headers, row, "PriceSj"));
            let purchase_price = non_empty(cell_text(headers, row, "Pricejy"));
            let price = sale_price.clone().or_else(|| suggested_price.clone());
            Some(SchemeItem {
                product_id,
                product_name: cell_text(headers, row, "Title"),
                product_code: cell_text(headers, row, "Order1"),
                product_model: cell_text(headers, row, "Type1"),
                unit_id,
                unit_name,
                units,
                purchase_price,
                suggested_price,
                sale_price,
                price,
                remark: cell_text(headers, row, "Remark"),
            })
        })
        .collect()
}

fn unit_options(cell: &str) -> Vec<UnitOption> {
    let Some(json) = cell.strip_prefix("__json:") else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    value
        .pointer("/source/options")
        .and_then(|o| o.as_array())
        .map(|options| {
            options
                .iter()
                .filter_map(|o| {
                    Some(UnitOption {
                        unit_id: o.get("v").cloned().and_then(value_u64)?,
                        unit_name: o.get("n").and_then(|n| n.as_str())?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_fieldvalue(cell: &str) -> Option<u64> {
    let json = cell.strip_prefix("__json:")?;
    let value: Value = serde_json::from_str(json).ok()?;
    value
        .get("fieldvalue")
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim().parse().ok())
}

fn json_fieldtitle(cell: &str) -> Option<String> {
    let json = cell.strip_prefix("__json:")?;
    let value: Value = serde_json::from_str(json).ok()?;
    value
        .pointer("/links/0/title")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

fn value_u64(value: Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_bound(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    chrono::NaiveDateTime::parse_from_str(trimmed, EFFECT_TIME_FORMAT)
        .with_context(|| format!("有效期时间必须形如 YYYY-MM-DD HH:MM:SS，实际为 {trimmed:?}"))?;
    Ok(trimmed.to_string())
}

/// ""/"   " 表示不限；"<起>至<止>"、"<起>至"、"至<止>" 是合法窗口；
/// 缺“至”、日期非法、两侧都空都算解析失败。
fn split_effect_time(raw: &str) -> Result<(Option<String>, Option<String>)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok((None, None));
    }
    let Some((from, to)) = raw.split_once('至') else {
        bail!("EffectTime 缺少「至」分隔符：{raw:?}");
    };
    let (from, to) = (from.trim(), to.trim());
    if from.is_empty() && to.is_empty() {
        bail!("EffectTime 两侧都为空：{raw:?}");
    }
    let from = if from.is_empty() {
        None
    } else {
        Some(parse_bound(from)?)
    };
    let to = if to.is_empty() {
        None
    } else {
        Some(parse_bound(to)?)
    };
    Ok((from, to))
}

/// 十进制定价字符串 → 万分之一元整数（四舍五入）。
pub fn decimal_to_e4(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (sign, rest) = match raw.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let (int_part, frac_part) = rest.split_once('.').unwrap_or((rest, ""));
    if int_part.chars().any(|c| !c.is_ascii_digit())
        || frac_part.chars().any(|c| !c.is_ascii_digit())
    {
        return None;
    }
    let int: i64 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().ok()?
    };
    let mut frac = String::from(frac_part);
    let round = frac.len() > 4 && frac.as_bytes()[4] >= b'5';
    frac.truncate(4);
    while frac.len() < 4 {
        frac.push('0');
    }
    let frac: i64 = frac.parse().ok()?;
    Some(sign * (int.checked_mul(10_000)?.checked_add(frac)? + if round { 1 } else { 0 }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        http::header,
        response::IntoResponse,
        routing::{get, post},
        Form, Router,
    };
    use std::net::SocketAddr;
    use tokio::net::TcpListener;

    #[derive(Clone)]
    struct FixtureState {
        shell_requests: Arc<tokio::sync::Mutex<usize>>,
        requested_pages: Arc<tokio::sync::Mutex<Vec<u64>>>,
        fail_page: Option<u64>,
    }

    async fn login_callback() -> &'static str {
        r#"{"result":0,"message":"fixture-login-sign-long-enough"}"#
    }

    async fn checkin_callback() -> impl IntoResponse {
        (
            [(header::SET_COOKIE, "FixtureSession=valid; Path=/")],
            "登录成功",
        )
    }

    async fn page_shell(State(state): State<FixtureState>) -> &'static str {
        *state.shell_requests.lock().await += 1;
        r#"<script>window.PageInitParams[0]={"listview":{"id":"MainList","viewstate":"GZ$fixture","headers":[{"dbname":"ID","rowindex":99}],"ui":{},"loadstate":"noload","rows":[],"page":{"selpos":0,"recordcount":0,"pagesize":100,"pageindex":1,"pagecount":0}},"viewstate":"GZ$report-fixture","searchs":[{"dbname":"IsOpen","drformat":"array"},{"dbname":"InDate","drformat":"range"},{"dbname":"SearchValue","drformat":"text"}]};</script>"#
    }

    async fn page_callback(
        State(state): State<FixtureState>,
        Form(form): Form<std::collections::HashMap<String, String>>,
    ) -> impl IntoResponse {
        if form.get("__msgid").map(String::as_str) == Some("ReportCallBack") {
            assert_eq!(form["__ViewState"], "GZ$report-fixture");
            assert_eq!(form["__Command"], "");
            let search: Value = serde_json::from_str(&form["__SearchDatas"]).unwrap();
            assert_eq!(
                search,
                serde_json::json!([
                    {"n":"IsOpen","v":[],"t":"array"},
                    {"n":"InDate","v":"","t":"range"},
                    {"n":"SearchValue","v":"","t":"text"}
                ])
            );
            let page: Value = serde_json::from_str(&form["__ListViewPageInfo"]).unwrap();
            assert_eq!(page["pagecount"], 0);
            assert_eq!(page["recordcount"], 0);
            state.requested_pages.lock().await.push(1);
            if state.fail_page == Some(1) {
                return (
                    axum::http::StatusCode::OK,
                    "<html>fixture initialization error</html>".into(),
                );
            }
            let mut value = synthetic_scheme_page(1);
            value["viewstate"] = "GZ$initialized".into();
            value["id"] = "MainList".into();
            value["ui"] = serde_json::json!({"fixture":true});
            value["reportsearchrecordid"] = 0.into();
            return (axum::http::StatusCode::OK, value.to_string());
        }
        if form.get("__sys_msgid").map(String::as_str) != Some("sdk_sys_ListViewCallBack") {
            return (
                axum::http::StatusCode::OK,
                r#"<ajaxscript>app.LoadCssFile("fixture.css");</ajaxscript>"#.to_string(),
            );
        }
        let info: Value = serde_json::from_str(&form["__ListViewPageInfo"]).unwrap();
        let pageindex = info["pageindex"].as_u64().unwrap();
        assert_eq!(form["__Command"], "");
        assert_eq!(form["__ViewState"], "GZ$initialized");
        assert_eq!(form["__ListViewID"], "MainList");
        assert_eq!(
            serde_json::from_str::<Value>(&form["__HeadersConfig"]).unwrap(),
            serde_json::json!([{"dbname":"ID"}])
        );
        assert_eq!(form["__ListViewSubtotal"], "");
        assert_eq!(form["__ListViewUiInfo"], r#"{"fixture":true}"#);
        assert_eq!(form["__SearchRecordID"], "0");
        assert_eq!(form["__ajaxsign"], "1");
        assert_eq!(form["__sys_msgid"], "sdk_sys_ListViewCallBack");
        assert_eq!(info["isdbsize"], true);
        assert_eq!(info["pagesize"], 10);
        assert_eq!(info["pageindex"], pageindex);
        assert_eq!(info["recordcount"], 336);
        assert_eq!(info["pagecount"], 34);
        assert_eq!(info["endpos"], 9);
        state.requested_pages.lock().await.push(pageindex);
        if state.fail_page == Some(pageindex) {
            return (
                axum::http::StatusCode::BAD_GATEWAY,
                "fixture callback error".to_string(),
            );
        }
        (
            axum::http::StatusCode::OK,
            synthetic_scheme_page(pageindex).to_string(),
        )
    }

    // 合成 ID 与实际受控回放的 336/10/34 分页结构，不含业务行。
    fn synthetic_scheme_page(pageindex: u64) -> Value {
        assert!((1..=34).contains(&pageindex));
        let start = (pageindex - 1) * 10;
        let rows: Vec<_> = (start..(start + 10).min(336))
            .map(|index| serde_json::json!([100001 + index]))
            .collect();
        serde_json::json!({
            "headers": [{"dbname":"ID"}], "rows": rows,
            "page": {"recordcount":336,"pagesize":10,"pageindex":pageindex,"pagecount":34}
        })
    }

    async fn run_list_fixture(fail_page: Option<u64>) -> Result<(Result<Vec<u64>>, Vec<u64>)> {
        let state = FixtureState {
            shell_requests: Arc::new(tokio::sync::Mutex::new(0)),
            requested_pages: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_page,
        };
        let app = Router::new()
            .route(
                "/SYSN/view/sales/ladderPrice/CustomerPriceSchemesList.ashx",
                get(page_shell).post(page_callback),
            )
            .route("/sysn/view/init/login.ashx", post(login_callback))
            .route("/SYSA/checkin2.asp", post(checkin_callback))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut cfg = Config::for_test(&format!("http://{addr}"));
        cfg.web_user = "fixture-user".into();
        cfg.web_password = "fixture-password".into();
        let cfg = Arc::new(cfg);
        let http = reqwest::Client::new();
        let session = Arc::new(crate::session::SessionManager::new(
            cfg.clone(),
            http.clone(),
        ));
        let upstream = Arc::new(Upstream::new(cfg.clone(), http, session));
        let result = fetch_scheme_ids(&upstream).await;
        let requested_pages = state.requested_pages.lock().await.clone();
        if fail_page == Some(3) {
            let dir = TempStateDir::new("page-three-failure");
            let mirror = Mirror::new(dir.path());
            let old_time = Utc::now() - chrono::Duration::seconds(60);
            mirror
                .replace(vec![test_scheme(3, "旧方案")], old_time)
                .await?;
            let disk_before = std::fs::read(&mirror.path)?;
            let syncer = Syncer::new(cfg, upstream, mirror.clone());
            assert!(syncer.refresh("page-three-failure").await.is_err());
            assert_eq!(mirror.snapshot().await.refreshed_at, Some(old_time));
            assert_eq!(mirror.snapshot().await.schemes[0].id, 3);
            assert_eq!(std::fs::read(&mirror.path)?, disk_before);
        }
        let shell_requests = *state.shell_requests.lock().await;
        server.abort();
        assert_eq!(shell_requests, if fail_page == Some(3) { 2 } else { 1 });
        Ok((result, requested_pages))
    }

    #[tokio::test]
    async fn scheme_callback_requires_exact_message_key() {
        for message in [None, Some("wrong_callback")] {
            let mut form = std::collections::HashMap::new();
            if let Some(message) = message {
                form.insert("__sys_msgid".into(), message.into());
            }
            let state = FixtureState {
                shell_requests: Arc::new(tokio::sync::Mutex::new(0)),
                requested_pages: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                fail_page: None,
            };
            let response = page_callback(State(state), Form(form))
                .await
                .into_response();
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let page = crate::upstream::WebPage {
                status: 200,
                content_type: Some("application/json; charset=utf-8".into()),
                body: String::from_utf8(bytes.to_vec()).unwrap(),
                elapsed_ms: 0,
            };
            let error = parse_scheme_callback(&page).unwrap_err().to_string();
            assert!(error.contains("ajaxscript"));
            assert!(error.contains("sdk_sys_ListViewCallBack"));
            assert!(!error.contains("fixture.css"));
        }
    }

    #[test]
    fn scheme_callback_rejects_html_without_disclosing_body() {
        let response = crate::upstream::WebPage {
            status: 200,
            content_type: Some("text/html".into()),
            body: "<!Doctype html><html>private fixture text</html>".into(),
            elapsed_ms: 0,
        };
        let error = parse_scheme_callback(&response).unwrap_err().to_string();
        assert!(error.contains("text/html"));
        assert!(!error.contains("private fixture text"));
    }

    #[test]
    fn scheme_list_uses_listview_state_instead_of_page_state() {
        let html = r#"<script>window.PageInitParams[0]={"viewstate":"page-level-decoy","listview":{"id":"MainList","viewstate":"list-level-fixture","headers":[],"ui":{},"page":{"recordcount":336,"pagesize":100,"pageindex":1,"pagecount":4}}};</script>"#;
        let state = parse_scheme_list_state(html).unwrap();
        let form = scheme_list_form(&state, 1, 336, 4);
        assert_eq!(
            form.iter().find(|(key, _)| key == "__ViewState").unwrap().1,
            "list-level-fixture"
        );
        assert_eq!(
            form.iter().find(|(key, _)| key == "__sys_msgid").unwrap().1,
            "sdk_sys_ListViewCallBack"
        );
    }

    #[tokio::test]
    async fn scheme_list_initialization_failure_returns_no_ids() {
        let (result, requested) = run_list_fixture(Some(1)).await.unwrap();
        assert!(result.is_err());
        assert_eq!(requested, vec![1]);
    }

    #[tokio::test]
    async fn scheme_list_reads_all_34_pages_with_ten_rows_and_six_terminal_rows() {
        let (ids, requested_pages) = run_list_fixture(None).await.unwrap();
        assert_eq!(ids.unwrap(), (100001..=100336).collect::<Vec<_>>());
        assert_eq!(requested_pages, (1..=34).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn scheme_list_callback_failure_returns_no_partial_ids() {
        let (ids, requested_pages) = run_list_fixture(Some(3)).await.unwrap();
        assert!(ids.is_err());
        assert_eq!(requested_pages, vec![1, 2, 3]);
    }

    #[test]
    fn scheme_list_rejects_missing_paging_and_bad_ids() {
        assert!(parse_scheme_page_meta(&serde_json::json!({"headers":[],"rows":[]})).is_err());
        assert!(scheme_ids_from_page(
            &serde_json::json!({"headers":[{"dbname":"ID"}],"rows":[[0]]})
        )
        .is_err());
    }

    #[test]
    fn scheme_list_rejects_mismatched_page_or_incomplete_terminal_page() {
        let mut pages = SchemePages::default();
        let first = serde_json::json!({
            "headers": [{"dbname": "ID"}],
            "rows": [[1], [2]],
            "page": {"recordcount": 3, "pagesize": 2, "pageindex": 1, "pagecount": 2}
        });
        let expected = SchemePageMeta {
            recordcount: 3,
            pagecount: 2,
            pagesize: 2,
        };
        assert!(!pages.push_page(1, expected, &first).unwrap());
        let wrong_index = serde_json::json!({
            "headers": [{"dbname": "ID"}],
            "rows": [[3]],
            "page": {"recordcount": 3, "pagesize": 2, "pageindex": 3, "pagecount": 2}
        });
        assert!(pages.push_page(2, expected, &wrong_index).is_err());
        let partial = serde_json::json!({
            "headers": [{"dbname": "ID"}],
            "rows": [],
            "page": {"recordcount": 3, "pagesize": 2, "pageindex": 2, "pagecount": 2}
        });
        assert!(pages.push_page(2, expected, &partial).is_err());
    }

    #[test]
    fn scheme_list_rejects_inconsistent_counts_rows_duplicates_and_page_order() {
        let valid = synthetic_scheme_page(1);
        let expected = parse_scheme_page_meta(&valid).unwrap();
        for field in ["pagecount", "recordcount", "pagesize"] {
            let mut changed = valid.clone();
            changed["page"][field] = 4.into();
            assert!(SchemePages::default()
                .push_page(1, expected, &changed)
                .is_err());
        }
        let mut short = valid.clone();
        short["rows"].as_array_mut().unwrap().pop();
        assert!(SchemePages::default()
            .push_page(1, expected, &short)
            .is_err());
        let mut pages = SchemePages::default();
        pages.push_page(1, expected, &valid).unwrap();
        for field in ["recordcount", "pagecount", "pagesize"] {
            let mut changed = synthetic_scheme_page(2);
            changed["page"][field] = 4.into();
            assert!(pages.push_page(2, expected, &changed).is_err());
        }
        assert!(pages
            .push_page(3, expected, &synthetic_scheme_page(3))
            .is_err());
        let mut duplicate = synthetic_scheme_page(2);
        duplicate["rows"][0] = valid["rows"][0].clone();
        assert!(pages.push_page(2, expected, &duplicate).is_err());
    }

    #[test]
    fn scheme_list_empty_page_requires_consistent_metadata_and_rows() {
        let empty = serde_json::json!({
            "headers":[{"dbname":"ID"}], "rows":[],
            "page":{"recordcount":0,"pagesize":10,"pageindex":1,"pagecount":0}
        });
        let expected = parse_scheme_page_meta(&empty).unwrap();
        assert!(SchemePages::default()
            .push_page(1, expected, &empty)
            .unwrap());
        let mut invalid = empty.clone();
        invalid["page"]["pagecount"] = 1.into();
        assert!(parse_scheme_page_meta(&invalid).is_err());
        invalid = empty;
        invalid["rows"] = serde_json::json!([[100001]]);
        assert!(SchemePages::default()
            .push_page(1, expected, &invalid)
            .is_err());
    }

    #[test]
    fn scheme_list_form_advances_page_and_bounds_requests() {
        let state = SchemeListState {
            view_state: "GZ$fixture".into(),
            list_view_id: "MainList".into(),
            page: SchemePageMeta {
                recordcount: 336,
                pagecount: 4,
                pagesize: 100,
            },
            pageindex: 1,
            pagesize: 100,
            headers: serde_json::json!([]),
            ui: serde_json::json!({}),
            report_id: String::new(),
        };
        let form = scheme_list_form(&state, 2, 120, 2);
        let page: Value = serde_json::from_str(
            &form
                .iter()
                .find(|(key, _)| key == "__ListViewPageInfo")
                .unwrap()
                .1,
        )
        .unwrap();
        assert_eq!(page["pageindex"], 2);
        assert_eq!(page["recordcount"], 120);
        assert_eq!(page["endpos"], 99);
        assert_eq!(page["pagesize"], 100);
        assert_eq!(CUSTOMER_SCHEME_MAX_PAGES, 50);
    }

    #[test]
    fn validity_window_uses_beijing_time() {
        let from = Some("2026-12-03 09:00:00".to_string());
        let to = Some("2027-12-31 23:59:59".to_string());
        let inside = chrono::NaiveDate::from_ymd_opt(2026, 12, 3)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let before = chrono::NaiveDate::from_ymd_opt(2026, 12, 3)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap();
        assert!(within_bounds(&from, &to, inside));
        assert!(!within_bounds(&from, &to, before));
        // 当天 UTC 01:00 等于北京时间 09:00，边界按本地时间判定。
        assert!(!within_bounds(&from, &to, before));
        assert!(within_bounds(&None, &None, before));
    }

    #[test]
    fn now_is_evaluated_in_erp_offset() {
        let local = erp_now();
        let expected =
            Utc::now().naive_utc() + chrono::Duration::hours(ERP_UTC_OFFSET_HOURS as i64);
        let delta = (local - expected).num_seconds().abs();
        assert!(delta < 5, "erp_now 偏移异常: {delta}s");
    }

    #[test]
    fn extracts_json_after_marker() {
        let html = r#"<script>window.PageInitParams[0]={"a":{"b":"}"},"c":1};</script>"#;
        let value = extract_page_params(html).unwrap();
        assert_eq!(value["c"], 1);
        assert_eq!(value["a"]["b"], "}");
    }

    #[test]
    fn rejects_missing_marker() {
        assert!(extract_page_params("<html></html>").is_err());
    }

    #[test]
    fn converts_decimal_prices() {
        assert_eq!(decimal_to_e4("155"), Some(1_550_000));
        assert_eq!(decimal_to_e4("155.0000"), Some(1_550_000));
        assert_eq!(decimal_to_e4("0.5"), Some(5_000));
        assert_eq!(decimal_to_e4("-5.00005"), Some(-50_001));
        assert_eq!(decimal_to_e4(""), None);
        assert_eq!(decimal_to_e4("abc"), None);
    }

    #[test]
    fn splits_effect_time() {
        let (from, to) = split_effect_time("2026-12-03 13:14:49至2027-12-31 13:58:54").unwrap();
        assert_eq!(from.as_deref(), Some("2026-12-03 13:14:49"));
        assert_eq!(to.as_deref(), Some("2027-12-31 13:58:54"));
    }

    #[test]
    fn split_effect_time_empty_means_unbounded() {
        assert_eq!(split_effect_time("").unwrap(), (None, None));
        assert_eq!(split_effect_time("   ").unwrap(), (None, None));
    }

    #[test]
    fn split_effect_time_accepts_single_bound() {
        let (from, to) = split_effect_time("2026-12-03 13:14:49至").unwrap();
        assert_eq!(from.as_deref(), Some("2026-12-03 13:14:49"));
        assert_eq!(to, None);

        let (from, to) = split_effect_time("  至2027-12-31 13:58:54 ").unwrap();
        assert_eq!(from, None);
        assert_eq!(to.as_deref(), Some("2027-12-31 13:58:54"));
    }

    #[test]
    fn split_effect_time_rejects_missing_separator() {
        let err = split_effect_time("2026-12-03 13:14:49").unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains('至'), "错误必须指出缺少分隔符: {message}");
    }

    #[test]
    fn split_effect_time_rejects_malformed_date() {
        let err = split_effect_time("2026/12/03 13:14:49至2027-12-31 13:58:54").unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("2026/12/03 13:14:49"),
            "错误必须带原始值: {message}"
        );
    }

    #[test]
    fn split_effect_time_rejects_both_sides_empty() {
        assert!(split_effect_time("至").is_err());
        assert!(split_effect_time("  至  ").is_err());
    }

    #[test]
    fn within_bounds_treats_malformed_bounds_as_inactive() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 12, 3)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let good = Some("2026-01-01 00:00:00".to_string());
        let broken = Some("not-a-date".to_string());
        assert!(!within_bounds(&broken, &None, now));
        assert!(!within_bounds(&None, &broken, now));
        assert!(!within_bounds(&good, &broken, now));
    }

    #[test]
    fn within_bounds_window_inverted_is_never_effective() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let from = Some("2027-01-01 00:00:00".to_string());
        let to = Some("2026-01-01 00:00:00".to_string());
        assert!(!within_bounds(&from, &to, now));
    }

    #[test]
    fn parse_scheme_rejects_page_without_effect_time_field() {
        let err = parse_scheme(&synthetic_page_without_effect_time(), 7).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("页面结构可能已变化"),
            "错误必须提示结构变化: {message}"
        );
    }

    #[test]
    fn parse_scheme_rejects_malformed_effect_time() {
        let err =
            parse_scheme(&synthetic_page_with_effect_time("2026-12-03 00:00:00"), 7).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("有效期无法解析"),
            "错误必须指出有效期: {message}"
        );
    }

    #[test]
    fn parses_synthetic_scheme_page() {
        let page = synthetic_page();
        let scheme = parse_scheme(&page, 7).unwrap();
        assert_eq!(scheme.id, 7);
        assert_eq!(scheme.title, "测试方案");
        assert_eq!(scheme.customers.len(), 1);
        assert_eq!(scheme.customers[0].customer_id, 4787);
        assert_eq!(scheme.items.len(), 1);
        assert_eq!(scheme.items[0].unit_id, 368);
        assert_eq!(scheme.items[0].unit_name, "件");
        assert_eq!(scheme.items[0].price.as_deref(), Some("155"));
    }

    const SYNTHETIC_EFFECT_TIME: &str = "2026-12-03 00:00:00至2027-12-31 00:00:00";

    fn synthetic_page_with_effect_time(value: &str) -> String {
        synthetic_page().replace(SYNTHETIC_EFFECT_TIME, value)
    }

    fn synthetic_page_without_effect_time() -> String {
        let page = synthetic_page();
        let field = format!(r#"{{"dbname":"EffectTime","value":"{SYNTHETIC_EFFECT_TIME}"}}"#);
        let without = page.replace(&format!("{field},"), "");
        assert_ne!(without, page, "合成页面里应能删掉 EffectTime 字段");
        without
    }

    fn synthetic_page() -> String {
        let json = serde_json::json!({
            "groups": [
                { "fields": [
                    {"dbname": "Title", "value": "测试方案"},
                    {"dbname": "IsTax", "value": "1"},
                    {"dbname": "CustomerDimension", "value": "2"},
                    {"dbname": "LadderPrice", "value": "0"},
                    {"dbname": "EffectTime", "value": "2026-12-03 00:00:00至2027-12-31 00:00:00"},
                    {"dbname": "OrderIndex", "value": "1"},
                    {"dbname": "Id", "value": "7"}
                ]},
                { "fields": [{ "listview": {
                    "headers": [
                        {"dbname": "@indexcol"}, {"dbname": "CustomerId"}, {"dbname": "TelId"},
                        {"dbname": "Id"}, {"dbname": "Khid"}, {"dbname": "PersonName"}
                    ],
                    "rows": [[0, 4787, "__json:{\"fieldvalue\":\"4787\",\"links\":[{\"title\":\"客户甲\"}]}", 7, "KH001", "姜建军"]]
                }}]},
                { "fields": [{ "listview": {
                    "headers": [
                        {"dbname": "@indexcol"}, {"dbname": "Id"}, {"dbname": "ProductId"},
                        {"dbname": "Title"}, {"dbname": "Order1"}, {"dbname": "Type1"},
                        {"dbname": "Unit"}, {"dbname": "Pricejy"}, {"dbname": "PriceSj"},
                        {"dbname": "SalePriceFormula"}, {"dbname": "Remark"}
                    ],
                    "rows": [[0, 14, 2139, "脆卷", "3.06.001.0001", "280g*15包",
                        "__json:{\"fieldvalue\":\"368\",\"source\":{\"options\":[{\"n\":\"件\",\"v\":368},{\"n\":\"包\",\"v\":369}]}}",
                        0, 155, "155", "10送2"]]
                }}]}
            ]
        });
        format!("<html><script>window.PageInitParams[0]={json};</script></html>")
    }

    fn test_scheme(id: u64, title: &str) -> Scheme {
        Scheme {
            id,
            title: title.to_string(),
            is_tax: false,
            customer_dimension: 2,
            ladder_price: false,
            effect_time: String::new(),
            effect_from: None,
            effect_to: None,
            order_index: 0,
            creator: String::new(),
            created_at: String::new(),
            remark: String::new(),
            customers: Vec::new(),
            items: Vec::new(),
            fetched_at: None,
        }
    }

    /// 临时的镜像状态目录：离开作用域自动删除，测试不在 /tmp 残留 zhibang-bridge-* 目录。
    struct TempStateDir(PathBuf);

    impl TempStateDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间应晚于 UNIX 纪元")
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "zhibang-bridge-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("创建临时状态目录");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempStateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_syncer(tag: &str) -> (Arc<Syncer>, Arc<Mirror>, TempStateDir) {
        let dir = TempStateDir::new(tag);
        let cfg = Arc::new(Config::for_test("http://127.0.0.1:9"));
        let http = reqwest::Client::new();
        let session = Arc::new(crate::session::SessionManager::new(
            cfg.clone(),
            http.clone(),
        ));
        let upstream = Arc::new(Upstream::new(cfg.clone(), http, session));
        let mirror = Mirror::new(dir.path());
        let syncer = Arc::new(Syncer::new(cfg, upstream, mirror.clone()));
        (syncer, mirror, dir)
    }

    fn test_item(product_id: u64, unit_id: u64) -> SchemeItem {
        SchemeItem {
            product_id,
            product_name: format!("商品 {product_id}"),
            product_code: format!("P{product_id}"),
            product_model: String::new(),
            unit_id,
            unit_name: format!("单位 {unit_id}"),
            units: Vec::new(),
            purchase_price: None,
            suggested_price: Some("10.00".into()),
            sale_price: Some("8.50".into()),
            price: Some("8.50".into()),
            remark: String::new(),
        }
    }

    #[test]
    fn refresh_verdict_accepts_complete_refresh() {
        let collected = collected_of(5, (1..=5).map(|id| test_scheme(id, "方案")).collect(), 0, 0);
        assert!(refresh_verdict(&collected).is_ok());
    }

    #[test]
    fn refresh_verdict_rejects_partial_failure() {
        let collected = collected_of(5, (1..=4).map(|id| test_scheme(id, "方案")).collect(), 0, 1);
        let message = refresh_verdict(&collected).unwrap_err();
        assert!(
            message.contains("本次刷新有 1 个方案抓取或解析失败"),
            "错误必须带失败计数: {message}"
        );
        assert!(
            message.contains("扫描 5，成功 4，跳过 0"),
            "错误必须带扫描/成功/跳过计数: {message}"
        );
        assert!(message.contains("保留旧镜像"));
        assert!(
            message.contains("；失败样例：3: 解析失败样例"),
            "失败样例必须由 refresh_verdict 追加: {message}"
        );
    }

    #[test]
    fn refresh_verdict_rejects_empty_result() {
        let collected = collected_of(3, Vec::new(), 3, 0);
        let message = refresh_verdict(&collected).unwrap_err();
        assert!(message.contains("没有解析到任何价格方案"));
        assert!(message.contains("保留旧镜像"));
    }

    #[test]
    fn refresh_verdict_accepts_skipped_only() {
        let collected = collected_of(5, (1..=3).map(|id| test_scheme(id, "方案")).collect(), 2, 0);
        assert!(refresh_verdict(&collected).is_ok());
    }

    fn collected_of(
        scanned: usize,
        schemes: Vec<Scheme>,
        skipped: usize,
        failures: usize,
    ) -> Collected {
        Collected {
            scanned,
            schemes,
            skipped,
            failures,
            failure_samples: if failures == 0 {
                Vec::new()
            } else {
                vec!["3: 解析失败样例".to_string()]
            },
        }
    }

    #[test]
    fn refresh_verdict_keeps_at_most_five_failure_samples() {
        let collected = Collected {
            scanned: 8,
            schemes: Vec::new(),
            skipped: 0,
            failures: 8,
            failure_samples: (1..=6).map(|id| format!("{id}: 解析失败")).collect(),
        };
        let message = refresh_verdict(&collected).unwrap_err();
        assert!(
            message.contains(
                "失败样例：1: 解析失败；2: 解析失败；3: 解析失败；4: 解析失败；5: 解析失败"
            ),
            "错误文案必须保留前 {FAILURE_SAMPLES} 条样例: {message}"
        );
        assert!(
            !message.contains("6: 解析失败"),
            "样例必须按 FAILURE_SAMPLES 截断: {message}"
        );
    }

    #[tokio::test]
    async fn lookup_matches_customer_table_regardless_of_dimension() {
        let dir = TempStateDir::new("lookup-dimension");
        let mirror = Mirror::new(dir.path());
        let mut scheme = test_scheme(7, "全客户方案");
        // customer_dimension != 2 的方案只要客户表包含该客户就会命中：当前实现不校验维度。
        scheme.customer_dimension = 0;
        scheme.customers = vec![SchemeCustomer {
            customer_id: 42,
            customer_name: "客户 42".into(),
            customer_code: "C42".into(),
            contact: String::new(),
        }];
        scheme.items = vec![test_item(100, 5)];
        mirror.replace(vec![scheme], Utc::now()).await.unwrap();

        let hit = mirror.lookup(42, 100, 5).await;
        assert!(hit.found, "客户表包含该客户就应命中，与维度无关");
        assert_eq!(hit.scheme_id, Some(7));

        let miss = mirror.lookup(43, 100, 5).await;
        assert!(!miss.found, "客户表不含该客户时不应命中");
    }

    #[tokio::test]
    async fn commit_keeps_previous_mirror_on_partial_failure() {
        let (syncer, mirror, _dir) = test_syncer("partial");
        let old_time = Utc::now() - chrono::Duration::seconds(60);
        mirror
            .replace(vec![test_scheme(3, "旧方案")], old_time)
            .await
            .unwrap();
        let disk_before = std::fs::read_to_string(&mirror.path).unwrap();

        let collected = collected_of(2, vec![test_scheme(4, "新方案")], 0, 1);
        let err = syncer
            .commit("manual", collected, Instant::now())
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("保留旧镜像"),
            "错误必须说明保留旧镜像: {message}"
        );

        let after = mirror.snapshot().await;
        assert_eq!(after.refreshed_at, Some(old_time));
        assert_eq!(after.schemes.len(), 1);
        assert_eq!(after.schemes[0].id, 3);
        assert_eq!(
            std::fs::read_to_string(&mirror.path).unwrap(),
            disk_before,
            "失败时不得改写磁盘镜像"
        );
        let last_error = mirror.last_error().await.unwrap();
        assert!(last_error.contains("保留旧镜像"));
    }

    #[tokio::test]
    async fn commit_keeps_previous_mirror_on_empty_result() {
        let (syncer, mirror, _dir) = test_syncer("empty");
        let old_time = Utc::now() - chrono::Duration::seconds(60);
        mirror
            .replace(vec![test_scheme(3, "旧方案")], old_time)
            .await
            .unwrap();

        let collected = collected_of(3, Vec::new(), 3, 0);
        let err = syncer
            .commit("interval", collected, Instant::now())
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("没有解析到任何价格方案"),
            "错误必须说明空结果: {message}"
        );

        let after = mirror.snapshot().await;
        assert_eq!(after.refreshed_at, Some(old_time));
        assert_eq!(after.schemes.len(), 1);
        assert!(mirror
            .last_error()
            .await
            .unwrap()
            .contains("没有解析到任何价格方案"));
    }

    #[tokio::test]
    async fn commit_replaces_mirror_and_clears_last_error() {
        let (syncer, mirror, _dir) = test_syncer("replace");
        mirror
            .replace(vec![test_scheme(1, "旧方案")], Utc::now())
            .await
            .unwrap();

        // 先制造一次失败，让 last_error 有内容。
        let failing = collected_of(1, Vec::new(), 0, 1);
        assert!(syncer
            .commit("manual", failing, Instant::now())
            .await
            .is_err());
        assert!(mirror.last_error().await.is_some());

        let good = collected_of(
            2,
            vec![test_scheme(2, "方案二"), test_scheme(1, "方案一")],
            0,
            0,
        );
        let summary = syncer.commit("manual", good, Instant::now()).await.unwrap();
        assert_eq!(summary.reason, "manual");
        assert_eq!(summary.parsed, 2);
        assert_eq!(summary.schemes, 2);
        assert!(mirror.last_error().await.is_none());

        let data = mirror.snapshot().await;
        assert_eq!(
            data.schemes.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![1, 2],
            "镜像按方案 Id 排序"
        );
        assert!(data
            .schemes
            .iter()
            .all(|s| s.fetched_at == Some(summary.refreshed_at)));
        assert_eq!(data.refreshed_at, Some(summary.refreshed_at));
    }

    #[tokio::test]
    async fn scheme_summary_counts_parsed_not_mirror_size() {
        let (syncer, mirror, _dir) = test_syncer("parsed-count");
        let existing: Vec<Scheme> = (1..=10).map(|id| test_scheme(id, "旧方案")).collect();
        mirror.replace(existing, Utc::now()).await.unwrap();

        let collected = collected_of(
            3,
            (101..=103).map(|id| test_scheme(id, "新方案")).collect(),
            0,
            0,
        );
        let summary = syncer
            .commit("manual", collected, Instant::now())
            .await
            .unwrap();
        assert_eq!(summary.parsed, 3, "parsed 是本次成功解析数，不是镜像总数");
        assert_eq!(summary.schemes, 3);
        assert_eq!(summary.scanned, 3);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.failures, 0);
        assert_eq!(mirror.snapshot().await.schemes.len(), 3);
    }
}
