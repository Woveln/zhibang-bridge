//! 价格方案（客户价格策略）镜像：抓取、解析、缓存、按客户/商品/单位查询。
//!
//! 数据来源是智邦 Web 端方案详情页内联的 window.PageInitParams[0]（详见 docs/REVERSE-ENGINEERING.md）。

use std::collections::BTreeMap;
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
const ERP_UTC_OFFSET_HOURS: i32 = 8;

fn erp_now() -> chrono::NaiveDateTime {
    let offset =
        chrono::FixedOffset::east_opt(ERP_UTC_OFFSET_HOURS * 3600).expect("固定偏移必然合法");
    Utc::now().with_timezone(&offset).naive_local()
}

fn within(scheme: &Scheme, now: chrono::NaiveDateTime) -> bool {
    within_bounds(&scheme.effect_from, &scheme.effect_to, now)
}

fn within_bounds(
    effect_from: &Option<String>,
    effect_to: &Option<String>,
    now: chrono::NaiveDateTime,
) -> bool {
    let parse = |s: &Option<String>| {
        s.as_deref()
            .and_then(|s| chrono::NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S").ok())
    };
    let from = parse(effect_from);
    let to = parse(effect_to);
    from.is_none_or(|f| now >= f) && to.is_none_or(|t| now <= t)
}

pub struct Syncer {
    cfg: Arc<Config>,
    upstream: Arc<Upstream>,
    mirror: Arc<Mirror>,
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

    pub async fn refresh(&self, reason: &str) -> Result<SyncSummary> {
        let started = Instant::now();
        let ids: Vec<u32> = match &self.cfg.scheme_ids {
            Some(ids) => ids.clone(),
            None => (1..=self.cfg.scheme_scan_max_id).collect(),
        };
        let scanned = ids.len();
        let mut schemes = Vec::new();
        let mut failures = 0usize;
        let mut skipped = 0usize;

        for id in ids {
            let path = format!(
                "/SYSN/view/sales/ladderPrice/CustomerPriceSchemes.ashx?ord={}&view=details",
                encode_mask(&crypto::mask_ord(id as u64))
            );
            match self.upstream.web_get(&path).await {
                Ok(page) => {
                    if page.body.len() < 20_000 || !page.body.contains("PageInitParams") {
                        skipped += 1;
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
                            schemes.push(scheme);
                        }
                        Err(err) => {
                            failures += 1;
                            tracing::warn!(target: "mirror", id, error = %format!("{err:#}"), "解析价格方案失败");
                        }
                    }
                }
                Err(err) => {
                    failures += 1;
                    tracing::warn!(target: "mirror", id, error = %format!("{err:#}"), "抓取价格方案失败");
                }
            }
        }

        if schemes.is_empty() {
            let message = format!(
                "本次刷新没有解析到任何价格方案（扫描 {scanned} 个 Id，失败 {failures}），保留旧镜像"
            );
            *self.mirror.last_error.write().await = Some(message.clone());
            bail!(message);
        }

        schemes.sort_by_key(|a| a.id);
        let refreshed_at = Utc::now();
        for scheme in &mut schemes {
            scheme.fetched_at = Some(refreshed_at);
        }
        self.mirror.replace(schemes, refreshed_at).await?;

        let summary = SyncSummary {
            reason: reason.to_string(),
            scanned,
            parsed: self.mirror.snapshot().await.schemes.len(),
            skipped,
            failures,
            schemes: self.mirror.snapshot().await.schemes.len(),
            duration_ms: started.elapsed().as_millis() as u64,
            refreshed_at,
        };
        tracing::info!(
            target: "mirror",
            scanned = summary.scanned,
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

fn encode_mask(mask: &str) -> String {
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
    let effect_time = text(&fields, "EffectTime").unwrap_or_default();
    let (effect_from, effect_to) = split_effect_time(&effect_time);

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

fn split_effect_time(raw: &str) -> (Option<String>, Option<String>) {
    if let Some((from, to)) = raw.split_once('至') {
        (non_empty(from.to_string()), non_empty(to.to_string()))
    } else {
        (None, None)
    }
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
        let (from, to) = split_effect_time("2026-12-03 13:14:49至2027-12-31 13:58:54");
        assert_eq!(from.as_deref(), Some("2026-12-03 13:14:49"));
        assert_eq!(to.as_deref(), Some("2027-12-31 13:58:54"));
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
}
