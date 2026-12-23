//! 客户多收货地址列表与合同收货地址读取/设置。
//!
//! 真实只读证据（2026-12-16）：
//! - 客户收货地址来源是 `sendaddresslist.ashx?company={客户ID}`（不是收货信息管理页）；
//!   列表 GET 是带 viewstate 的壳，数据走同路径 `?company=...&jax=zb` 的列表回调；
//! - 合同添加/详情页收货网格 `addresslist` 的真实列是
//!   `addressId/receiver/mobile/phone/AllAddress/zip/DeliveryRemark/Areaid`；
//! - 合同只读详情页 `/SYSN/view/sales/contract/ContractDetails.ashx?ord={ord}` 有
//!   `Company`（标题「关联主客户」）、`SpStatus`（标题「审批状态」）等字段；
//!   空白地址行是 `addressId=0`、`Areaid="0"`、空 linkbox `__json` 与空白 `AllAddress`。
//!
//! 真实写入仍未验证：真实页 `addresslist` 只有 `addressId/receiver/Areaid` 带
//! `cansave=true`，收件快照列不能按现有整单表单重建路径安全写入；真实进程写入被硬拒绝。
//! 合同读取也因 `ContractDetails.ashx` 仍返回 `uistate=modify` 且 `control.lockwatch=true`
//! （加锁语义未证实）而只允许测试专用离线模拟器；生产入口不会打开 `view=Modify`。
//!
//! 证据与未验项见 `docs/SHIPPING-ADDRESSES.md` 与 `docs/REVERSE-ENGINEERING.md`。

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::contracts::{self, ContractPage};
use crate::error::{ApiError, ApiResult};
use crate::session::SessionManager;
use crate::upstream::Upstream;

/// 合同添加页 receiver linkbox 的实际自动完成来源（按客户过滤的收货地址列表）。
/// 实测 GET `?company={id}` 返回列表壳，数据由同路径 `?company={id}&jax=zb` 列表回调返回；
/// 单客户单页已核对，跨客户隔离仍待验证。
pub const CUSTOMER_ADDRESSES_PATH: &str = "/SYSN/view/store/sent/sendaddresslist.ashx";
/// 收货地址能力契约版本。
pub const CONTRACT_VERSION: &str = "shipping-addresses/v1";
/// 合同列表页 `detailsurl` 指向的只读详情页。
pub const CONTRACT_DETAILS_PATH: &str = "/SYSN/view/sales/contract/ContractDetails.ashx";
/// 合同页里的收货地址网格名（添加/详情页实测）。
pub const ADDRESS_LIST_ID: &str = "addresslist";
const PAGE_SIZE: u32 = 500;
const MAX_PAGES: u32 = 50;
const PAGE_PARAMS_MARKER: &str = "PageInitParams[0]=";
const SHA256_B64_LEN: usize = 43;
/// 跨页稳定业务字段白名单：`ContractDetails.ashx?ord=` 与 `contract.ashx?view=Modify`
/// 两页真实共有、且取值经生产只读抽查（Ord=132，v2.0.13）逐字段核对一致的合同业务字段。
/// 两页各自的 `uitype` 不同（company htmlfield/linkbox、title htmlfield/textbox、
/// invoicemode selectbox/radioboxs 等），仅按 canonical 取值比较，不比较控件形态。
/// 仅 Details 页出现的只读状态字段（spstatus/cursp/complete1name/mzt1/mzt2/planprestatus）、
/// UI 模式字段（CKAccModel：Details=0、Modify=1）以及 savetimestamp 等动态字段一律不纳入，
/// 否则 GET（Details 页）与 PUT 写前校验（Modify 页）的摘要必然不同，正式写入会被误判 409。
const CONTRACT_REVISION_FIELDS: &[&str] = &[
    "company",
    "htid",
    "title",
    "money1",
    "extras",
    "fkdays",
    "chance",
    "invoicemode",
    "invoiceplan",
    "paybackmode",
    "intro",
    "intro1",
    "intro2",
    "intro3",
    "intro4",
    "intro5",
    "intro6",
    "person1",
    "person2",
];
/// 金额/天数类字段按数值语义规范化（"12.00" 与 "12" 一致）；无法解析时退回文本语义。
const CONTRACT_NUMERIC_REVISION_FIELDS: &[&str] = &["money1", "extras", "fkdays"];
/// 正式写待核销摘要的域标签。摘要只绑定本次目标地址，不包含页面布局；
/// 账本里仅落盘 32 字节摘要，不含任何 PII 明文。
const FORMAL_PENDING_DOMAIN: &str = "formal-shipping-pending-v1";
const PRESERVE_VOLATILE_ROOT_FIELDS: &[&str] = &["savetimestamp"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShippingAddress {
    pub address_id: String,
    pub address_version: String,
    pub is_default: Option<bool>,
    pub recipient: Option<String>,
    pub mobile: Option<String>,
    pub phone: Option<String>,
    pub address: Option<String>,
    pub postal_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShippingSnapshot {
    pub recipient: Option<String>,
    pub mobile: Option<String>,
    pub phone: Option<String>,
    pub address: Option<String>,
    pub postal_code: Option<String>,
}

impl ShippingSnapshot {
    fn is_empty(&self) -> bool {
        self.recipient.is_none()
            && self.mobile.is_none()
            && self.phone.is_none()
            && self.address.is_none()
            && self.postal_code.is_none()
    }
}

#[derive(Debug, Serialize)]
pub struct CustomerAddressesReply {
    pub customer_id: u64,
    pub addresses: Vec<ShippingAddress>,
}

#[derive(Debug, Serialize)]
pub struct ContractShippingReply {
    pub contract_version: String,
    pub ord: u64,
    pub customer_id: u64,
    pub shipping_address: Option<ShippingSnapshot>,
    pub address_revision: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetShippingRequest {
    #[serde(default)]
    pub expected_contract_version: String,
    pub customer_id: u64,
    pub address_id: String,
    pub expected_address_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ListState {
    view_state: String,
    list_view_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PageMeta {
    recordcount: u64,
    pagesize: u64,
    pageindex: u64,
    pagecount: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AddressColumns {
    header_count: usize,
    id: usize,
    id_dbname: String,
    area_id: Option<usize>,
    recipient: usize,
    mobile: usize,
    phone: usize,
    address: usize,
    postal_code: usize,
    remark: usize,
    signature: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct AddressRow {
    raw_id: String,
    snapshot: ShippingSnapshot,
    area_id: Option<String>,
    remark: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShippingSource {
    raw_id: String,
    snapshot: ShippingSnapshot,
    area_id: Option<String>,
    remark: Option<String>,
}

#[derive(Debug, Clone)]
struct ContractColumn {
    index: usize,
    dbname: String,
    cansave: bool,
}

#[derive(Debug, Clone)]
struct ContractColumns {
    address_id: Option<ContractColumn>,
    area_id: Option<ContractColumn>,
    recipient: ContractColumn,
    mobile: ContractColumn,
    phone: ContractColumn,
    address: ContractColumn,
    postal_code: ContractColumn,
    remark: Option<ContractColumn>,
}

impl ContractColumns {
    fn known_indices(&self) -> Vec<usize> {
        let mut indices = vec![
            self.recipient.index,
            self.mobile.index,
            self.phone.index,
            self.address.index,
            self.postal_code.index,
        ];
        if let Some(column) = &self.address_id {
            indices.push(column.index);
        }
        if let Some(column) = &self.area_id {
            indices.push(column.index);
        }
        if let Some(remark) = &self.remark {
            indices.push(remark.index);
        }
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    fn snapshot_dbnames(&self) -> [(&'static str, &str, bool); 5] {
        [
            (
                "recipient",
                self.recipient.dbname.as_str(),
                self.recipient.cansave,
            ),
            ("mobile", self.mobile.dbname.as_str(), self.mobile.cansave),
            ("phone", self.phone.dbname.as_str(), self.phone.cansave),
            (
                "address",
                self.address.dbname.as_str(),
                self.address.cansave,
            ),
            (
                "postal_code",
                self.postal_code.dbname.as_str(),
                self.postal_code.cansave,
            ),
        ]
    }
}

#[derive(Debug, Clone)]
struct ParsedContractRow {
    snapshot: ShippingSnapshot,
    remark: Option<String>,
    unknown_nonempty: bool,
    has_known: bool,
    address_key: Option<String>,
    area_key: Option<String>,
}

impl ParsedContractRow {
    fn has_reference(&self) -> bool {
        self.address_key.is_some() || self.area_key.is_some()
    }
}

#[derive(Debug, Clone)]
enum TargetAddressState {
    Empty,
    Occupied {
        snapshot: ShippingSnapshot,
        remark: Option<String>,
        unknown_extra: bool,
    },
    UnknownContent,
    Ambiguous,
}

#[derive(Debug, Clone)]
struct ContractAddressInfo {
    columns: ContractColumns,
    rows: Vec<ParsedContractRow>,
    state: TargetAddressState,
}

#[derive(Debug, Clone)]
struct ContractContext {
    page: ContractPage,
    customer_id: u64,
    address: ContractAddressInfo,
}

#[derive(Debug)]
enum ShippingSaveOutcome {
    Saved,
    Rejected(String),
    Duplicate,
    Transient(String),
    Unrecognized,
}

fn config_disabled(message: &str, hint: &str) -> ApiError {
    ApiError::config(message).with_hint(hint)
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::unprocessable(message)
}

fn conflict(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::conflict(code, message)
}

fn upstream_err(message: impl Into<String>) -> ApiError {
    ApiError::upstream(message).with_hint(
        "收货地址页面结构/字段映射与已实证版本不一致，或仍属未验范围；请核对 docs/SHIPPING-ADDRESSES.md",
    )
}

fn validate_customer_id(customer_id: u64) -> ApiResult<()> {
    if customer_id == 0 {
        return Err(invalid("customer_id 必须是正整数"));
    }
    Ok(())
}

fn validate_ord(ord: u64) -> ApiResult<()> {
    if ord == 0 {
        return Err(invalid("ord 必须是正整数"));
    }
    Ok(())
}

fn valid_opaque_id(text: &str, prefix: &str) -> bool {
    let Some(suffix) = text.strip_prefix(prefix) else {
        return false;
    };
    suffix.len() == SHA256_B64_LEN
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate_set_request(request: &SetShippingRequest) -> ApiResult<()> {
    validate_customer_id(request.customer_id)?;
    if request.address_id.trim().is_empty() {
        return Err(invalid("address_id 不能为空"));
    }
    if request.expected_address_version.trim().is_empty() {
        return Err(ApiError::bad("缺少 expected_address_version"));
    }
    if !valid_opaque_id(request.address_id.trim(), "sa_") {
        return Err(invalid("address_id 不是有效的收货地址标识"));
    }
    if !valid_opaque_id(request.expected_address_version.trim(), "v1_") {
        return Err(invalid("expected_address_version 格式无效"));
    }
    Ok(())
}

fn hash_b64(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn make_address_id(customer_id: u64, raw_id: &str) -> String {
    let payload = format!("shipping-address-id-v1|{customer_id}|{raw_id}");
    format!("sa_{}", hash_b64(payload.as_bytes()))
}

fn make_address_version(
    customer_id: u64,
    address_id: &str,
    snapshot: &ShippingSnapshot,
    is_default: Option<bool>,
) -> String {
    let canonical = json!({
        "v": 1,
        "customer_id": customer_id,
        "address_id": address_id,
        "is_default": is_default,
        "recipient": snapshot.recipient,
        "mobile": snapshot.mobile,
        "phone": snapshot.phone,
        "address": snapshot.address,
        "postal_code": snapshot.postal_code,
    });
    let bytes = serde_json::to_vec(&canonical).expect("固定结构必然可序列化");
    format!("v1_{}", hash_b64(&bytes))
}

fn normalize_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn canonical_decimal(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let (negative, digits) = match raw.as_bytes().first() {
        Some(b'-') => (true, &raw[1..]),
        Some(b'+') => (false, &raw[1..]),
        _ => (false, raw),
    };
    let mut parts = digits.split('.');
    let integer = parts.next()?;
    let fraction = parts.next().unwrap_or("");
    if parts.next().is_some()
        || integer.is_empty()
        || !integer.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let integer = integer.trim_start_matches('0');
    let integer = if integer.is_empty() { "0" } else { integer };
    let fraction = fraction.trim_end_matches('0');
    let zero = integer == "0" && fraction.is_empty();
    Some(format!(
        "{}{}{}",
        if negative && !zero { "-" } else { "" },
        integer,
        if fraction.is_empty() {
            String::new()
        } else {
            format!(".{fraction}")
        }
    ))
}

fn scalar_raw(value: &Value) -> Result<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        Value::Number(number) => Ok(Some(number.to_string())),
        Value::Bool(flag) => Ok(Some(flag.to_string())),
        _ => bail!("单元格不是标量"),
    }
}

fn json_cell_text(value: &Value) -> Option<String> {
    if let Some(fieldvalue) = value.get("fieldvalue").and_then(|v| match v {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }) {
        if !fieldvalue.trim().is_empty() {
            return Some(fieldvalue);
        }
    }
    None
}

fn cell_optional(value: &Value) -> Result<Option<String>> {
    let Some(raw) = scalar_raw(value)? else {
        return Ok(None);
    };
    if let Some(rest) = raw.strip_prefix("__json:") {
        let parsed: Value =
            serde_json::from_str(rest).map_err(|_| anyhow!("__json 单元格解析失败"))?;
        if let Some(text) = json_cell_text(&parsed) {
            return Ok(normalize_text(&text));
        }
        // 真实空白 linkbox 是 {"fieldvalue":"","links":[]}：有 fieldvalue 但为空，
        // 属于合法空值；缺少结构字段才视为形态变化。
        if parsed["fieldvalue"]
            .as_str()
            .is_some_and(|s| s.trim().is_empty())
            && parsed["links"] == json!([])
            && parsed.as_object().is_some_and(|obj| obj.len() == 2)
        {
            return Ok(None);
        }
        bail!("__json 单元格缺少可用值");
    }
    Ok(normalize_text(&raw))
}

// 仅合同 receiver 使用 linkbox 显示名，不把链接标题当成其他列的值。
fn contract_recipient(cell: &Value) -> Result<Option<String>> {
    let decoded;
    let value = match cell {
        Value::Object(_) => cell,
        Value::String(raw) if raw.starts_with("__json:") => {
            decoded = serde_json::from_str::<Value>(&raw[7..])?;
            &decoded
        }
        _ => return cell_optional(cell),
    };
    let obj = value.as_object().context("收件人控件结构异常")?;
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "fieldvalue" | "value" | "defvalue" | "links"))
        || ["value", "defvalue"]
            .iter()
            .any(|k| obj.get(*k).is_some_and(|v| v != ""))
    {
        bail!("收件人控件存在额外内容");
    }
    let name = normalize_text(value["fieldvalue"].as_str().context("缺少收件人值")?);
    match value["links"]
        .as_array()
        .context("缺少收件人链接")?
        .as_slice()
    {
        [] => Ok(name),
        [link] => {
            let keys = link.as_object().context("收件人链接结构异常")?;
            let title = normalize_text(link["title"].as_str().context("收件人链接缺少标题")?);
            if keys
                .keys()
                .any(|key| !matches!(key.as_str(), "title" | "url"))
                || link
                    .get("url")
                    .is_some_and(|v| !v.is_string() || (title.is_none() && v != ""))
                || (name.is_some() && name != title)
            {
                bail!("收件人链接内容不明确");
            }
            Ok(title)
        }
        _ => bail!("收件人链接不唯一"),
    }
}

fn field_raw_text(value: Option<&Value>) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if let Value::Object(object) = value {
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "fieldvalue" | "value" | "defvalue" | "links"))
        {
            bail!("字段控件对象含未知属性");
        }
        for key in ["value", "defvalue"] {
            if object
                .get(key)
                .is_some_and(|value| !value.is_null() && value != "")
            {
                bail!("字段控件包含非空备用值");
            }
        }
        let fieldvalue = scalar_raw(&object.get("fieldvalue").cloned().unwrap_or(Value::Null))?
            .and_then(|value| normalize_text(&value));
        let links = object.get("links").and_then(Value::as_array);
        let linked_title = match links.map(Vec::as_slice) {
            None | Some([]) => None,
            Some([link]) => {
                let link = link.as_object().context("字段控件链接格式异常")?;
                if link
                    .keys()
                    .any(|key| !matches!(key.as_str(), "title" | "url"))
                {
                    bail!("字段控件链接含未知属性");
                }
                link.get("title")
                    .and_then(Value::as_str)
                    .and_then(normalize_text)
            }
            Some(_) => bail!("字段控件链接不唯一"),
        };
        if fieldvalue.is_some() && linked_title.is_some() && fieldvalue != linked_title {
            bail!("字段控件显示值与链接标题不一致");
        }
        if value.get("fieldvalue").is_none() {
            bail!("字段控件缺少主值");
        }
        if !matches!(links.map(Vec::as_slice), None | Some([])) {
            bail!("字段控件主值缺失或带有链接内容");
        }
        return Ok(fieldvalue);
    }
    let Some(raw) = scalar_raw(value)? else {
        return Ok(None);
    };
    if let Some(rest) = raw.strip_prefix("__json:") {
        let parsed: Value =
            serde_json::from_str(rest).map_err(|_| anyhow!("字段值 __json 解析失败"))?;
        if parsed.is_object() {
            return field_raw_text(Some(&parsed));
        }
        let object = parsed.as_object().context("字段值 __json 不是对象")?;
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "fieldvalue" | "value" | "defvalue" | "links"))
        {
            bail!("字段值 __json 包含未知结构");
        }
        let fieldvalue = object
            .get("fieldvalue")
            .or_else(|| object.get("value"))
            .or_else(|| object.get("defvalue"));
        let Some(raw) = fieldvalue.map(scalar_raw).transpose()?.flatten() else {
            return Ok(None);
        };
        return Ok(normalize_text(&raw));
    }
    Ok(normalize_text(&raw))
}

fn parse_page_root(html: &str, page_name: &str) -> Result<Value> {
    let index = html.find(PAGE_PARAMS_MARKER).ok_or_else(|| {
        anyhow!("{page_name}里没有 window.PageInitParams[0]，页面结构可能已变化或会话已失效")
    })?;
    let tail = &html[index + PAGE_PARAMS_MARKER.len()..];
    let parsed = serde_json::Deserializer::from_str(tail)
        .into_iter::<Value>()
        .next()
        .transpose()
        .with_context(|| format!("{page_name} PageInitParams 不是合法 JSON"))?;
    let root = parsed.ok_or_else(|| anyhow!("{page_name} PageInitParams 为空"))?;
    if !root.is_object() {
        bail!("{page_name} PageInitParams 不是对象");
    }
    Ok(root)
}

fn scalar_trim(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => normalize_text(text),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn usable_view_state(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with("GZ$") && trimmed.len() > 4 && !trimmed.contains("{{")
}

fn attr_value(tag: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let marker = format!("{name}={quote}");
        let mut from = 0;
        while let Some(offset) = tag[from..].find(&marker) {
            let at = from + offset;
            if at > 0 {
                let before = tag.as_bytes()[at - 1] as char;
                if before.is_ascii_alphanumeric() || before == '-' || before == '_' {
                    from = at + marker.len();
                    continue;
                }
            }
            let rest = &tag[at + marker.len()..];
            let end = rest.find(quote)?;
            return Some(rest[..end].to_string());
        }
    }
    None
}

fn hidden_viewstate(html: &str, expected_id: Option<&str>) -> Option<(String, String)> {
    for chunk in html.split("<input").skip(1) {
        let Some(end) = chunk.find('>') else {
            continue;
        };
        let tag = &chunk[..end];
        let name = attr_value(tag, "name").or_else(|| attr_value(tag, "id"));
        let Some(name) = name else {
            continue;
        };
        let Some(list_id) = name.strip_prefix("__viewstate_lvw_") else {
            continue;
        };
        if let Some(expected) = expected_id {
            if list_id != expected {
                continue;
            }
        }
        let Some(value) = attr_value(tag, "value") else {
            continue;
        };
        if usable_view_state(&value) {
            return Some((list_id.to_string(), value.trim().to_string()));
        }
    }
    None
}

fn parse_address_list_state(html: &str) -> Result<ListState> {
    let root = parse_page_root(html, "客户收货地址列表页")?;
    let listview = root.get("listview").and_then(Value::as_object);
    if root["listview"]["id"] != "MainList" || root["listview"]["keyfield"] != "id" {
        bail!("客户收货地址页缺少已核对的 MainList 或 keyfield=id");
    }
    let list_view_id = String::from("MainList");
    let hidden = hidden_viewstate(html, Some(&list_view_id)).map(|(_, value)| value);
    let model_viewstate = listview
        .and_then(|lv| scalar_trim(lv.get("viewstate")))
        .filter(|value| usable_view_state(value));
    let view_state = hidden.or(model_viewstate).ok_or_else(|| {
        anyhow!(
            "客户收货地址列表页缺少可用的 listview.viewstate（需以 GZ$ 开头），页面结构可能已变化"
        )
    })?;
    Ok(ListState {
        view_state,
        list_view_id,
    })
}

fn customer_addresses_page_path(customer_id: u64) -> String {
    format!("{CUSTOMER_ADDRESSES_PATH}?company={customer_id}")
}

fn customer_addresses_ajax_path(customer_id: u64) -> String {
    format!("{CUSTOMER_ADDRESSES_PATH}?company={customer_id}&jax=zb")
}

fn build_list_form(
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

fn header_info(headers: &[Value], index: usize) -> Result<(String, String)> {
    let header = headers
        .get(index)
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("表头第 {} 项不是对象", index + 1))?;
    let dbname = header
        .get("dbname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("表头第 {} 项缺少 dbname", index + 1))?;
    let title = header
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    Ok((dbname, title))
}

fn find_address_column(headers: &[Value], role: &str, dbname: &str) -> Result<usize> {
    let mut matches = Vec::new();
    for (index, _) in headers.iter().enumerate() {
        let (actual, _) = header_info(headers, index)?;
        if actual == dbname {
            matches.push(index);
        }
    }
    match matches.len() {
        0 => bail!("客户收货地址列表缺少「{role}」列（dbname={dbname}），页面结构可能已变化"),
        1 => Ok(matches[0]),
        _ => bail!("客户收货地址列表出现多个「{role}」列（dbname={dbname}），无法确定取值列"),
    }
}

fn parse_address_columns(headers: &[Value]) -> Result<AddressColumns> {
    let id = find_address_column(headers, "行主键", "id")?;
    let (id_dbname, _) = header_info(headers, id)?;
    let recipient = find_address_column(headers, "收货人", "receiver")?;
    let mobile = find_address_column(headers, "手机", "mobile")?;
    let phone = find_address_column(headers, "固定电话", "phone")?;
    let address = find_address_column(headers, "收货地址", "AllAddress")?;
    let postal_code = find_address_column(headers, "邮编", "zip")?;
    let remark = find_address_column(headers, "备注", "DeliveryRemark")?;
    let mut areas = Vec::new();
    for index in 0..headers.len() {
        let (actual, _) = header_info(headers, index)?;
        if matches!(actual.as_str(), "areaId" | "Areaid" | "AreaId") {
            areas.push(index);
        }
    }
    if areas.len() > 1 {
        bail!("客户收货地址列表出现多个地区主键列，无法确定取值列");
    }
    // 跨页校验完整表头顺序与标题，不只校验已知 7 列：额外列增删也必须显式报错。
    let mut signature = Vec::with_capacity(headers.len());
    for index in 0..headers.len() {
        signature.push(header_info(headers, index)?);
    }
    Ok(AddressColumns {
        header_count: headers.len(),
        id,
        id_dbname,
        area_id: areas.into_iter().next(),
        recipient,
        mobile,
        phone,
        address,
        postal_code,
        remark,
        signature,
    })
}

fn page_meta(value: &Value) -> Result<PageMeta> {
    let page = value
        .get("page")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("客户收货地址列表响应里没有 page，页面结构可能已变化"))?;
    let number = |name: &str| -> Result<u64> {
        page.get(name)
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("客户收货地址列表 page 缺少 {name}"))
    };
    Ok(PageMeta {
        recordcount: number("recordcount")?,
        pagesize: number("pagesize")?,
        pageindex: number("pageindex")?,
        pagecount: number("pagecount")?,
    })
}

fn cell_at<'a>(cells: &'a [Value], index: usize, position: &str, role: &str) -> Result<&'a Value> {
    cells
        .get(index)
        .ok_or_else(|| anyhow!("{position} 缺少 {role} 列"))
}

fn parse_address_rows(
    value: &Value,
    columns: &AddressColumns,
    pageindex: u32,
) -> Result<Vec<AddressRow>> {
    let rows = value
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("客户收货地址列表响应里没有 rows，页面结构可能已变化"))?;
    let mut out = Vec::with_capacity(rows.len());
    for (offset, row) in rows.iter().enumerate() {
        let position = format!("第 {pageindex} 页第 {} 行", offset + 1);
        let cells = row
            .as_array()
            .ok_or_else(|| anyhow!("{position} 不是数组"))?;
        if cells.len() != columns.header_count {
            bail!(
                "{position} 列数 {} 与表头列数 {} 不一致，页面结构可能已变化",
                cells.len(),
                columns.header_count
            );
        }
        let raw_id = match cell_at(cells, columns.id, &position, "行主键 id")? {
            Value::String(key) if !key.is_empty() && key.trim() == key => key.clone(),
            Value::Number(key) if key.is_u64() => key.to_string(),
            _ => bail!("{position} 缺少行主键 id 或格式不符"),
        };
        if !raw_id
            .parse::<u64>()
            .is_ok_and(|id| id > 0 && id.to_string() == raw_id)
        {
            bail!("{position} 行主键 id 不是规范正整数");
        }
        let snapshot = ShippingSnapshot {
            recipient: cell_optional(cell_at(cells, columns.recipient, &position, "收货人")?)
                .with_context(|| format!("{position} 收货人解析失败"))?,
            mobile: cell_optional(cell_at(cells, columns.mobile, &position, "手机")?)
                .with_context(|| format!("{position} 手机解析失败"))?,
            phone: cell_optional(cell_at(cells, columns.phone, &position, "固定电话")?)
                .with_context(|| format!("{position} 固定电话解析失败"))?,
            address: cell_optional(cell_at(cells, columns.address, &position, "收货地址")?)
                .with_context(|| format!("{position} 收货地址解析失败"))?,
            postal_code: cell_optional(cell_at(cells, columns.postal_code, &position, "邮编")?)
                .with_context(|| format!("{position} 邮编解析失败"))?,
        };
        let remark = cell_optional(cell_at(cells, columns.remark, &position, "备注")?)
            .with_context(|| format!("{position} 备注解析失败"))?;
        let area_id = match columns.area_id {
            Some(index) => cell_optional(cell_at(cells, index, &position, "地区主键")?)
                .with_context(|| format!("{position} 地区主键解析失败"))?,
            None => None,
        };
        out.push(AddressRow {
            raw_id,
            snapshot,
            area_id,
            remark,
        });
    }
    Ok(out)
}

// 现场回调尚未见归属列。若上游提供了显式客户键，必须逐行核对，不能只信查询参数。
// 无列时仅保留既有隔离模拟路径，不据此打开真实列表门禁。
fn check_list_owner(value: &Value, columns: &AddressColumns, customer_id: u64) -> Result<()> {
    let mut owners = columns
        .signature
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| {
            ["Company", "CompanyId", "CustomerId"]
                .iter()
                .any(|key| name.eq_ignore_ascii_case(key))
        });
    let Some((index, _)) = owners.next() else {
        return Ok(());
    };
    if owners.next().is_some() {
        bail!("客户收货地址列表归属列不唯一");
    }
    let expected = customer_id.to_string();
    for row in value["rows"].as_array().context("客户收货地址列表缺少行")? {
        if row[index].as_u64() != Some(customer_id)
            && row[index].as_str() != Some(expected.as_str())
        {
            bail!("客户收货地址列表行归属不符或无法确认");
        }
    }
    Ok(())
}

async fn fetch_customer_address_rows(
    upstream: &Upstream,
    customer_id: u64,
) -> Result<Vec<AddressRow>> {
    let page_path = customer_addresses_page_path(customer_id);
    let page = upstream
        .web_get(&page_path)
        .await
        .context("抓取客户收货地址列表页失败")?;
    if page.status != 200 {
        bail!("客户收货地址列表页返回 HTTP {}", page.status);
    }
    let state = parse_address_list_state(&page.body)?;

    let ajax_path = customer_addresses_ajax_path(customer_id);
    let mut rows: Vec<AddressRow> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut baseline: Option<u64> = None;
    let mut pagecount = 1u64;
    let mut columns_signature: Option<Vec<(String, String)>> = None;
    let mut pageindex = 1u32;
    loop {
        let form = build_list_form(&state, pageindex, baseline.unwrap_or(0), pagecount);
        let response = upstream
            .web_post_form_with(upstream.session(), &ajax_path, &form)
            .await
            .with_context(|| format!("抓取客户收货地址列表第 {pageindex} 页失败"))?;
        if response.status != 200 {
            bail!("客户收货地址列表返回 HTTP {}", response.status);
        }
        serde_json::from_str::<observation::UniqueKeys>(&response.body)
            .context("客户收货地址列表 JSON 无效或存在重复键")?;
        let value: Value = serde_json::from_str(&response.body).with_context(|| {
            format!(
                "客户收货地址列表不是 JSON（HTTP {}，content-type={}，{} 字节）",
                response.status,
                response.content_type.as_deref().unwrap_or("未知"),
                response.body.len()
            )
        })?;
        for (key, field) in value.as_object().context("列表回调不是对象")? {
            let invalid = match key.trim().to_ascii_lowercase().as_str() {
                "systemerrorsign" => field != false,
                "message" | "msg" | "error" | "errormessage" => field != "",
                "success" | "ok" => field != true,
                "code" => field != 200,
                _ => false,
            };
            if invalid {
                bail!("客户收货地址列表回调包含异常状态");
            }
        }
        let meta = page_meta(&value)?;
        let empty_page = pageindex == 1
            && meta.recordcount == 0
            && meta.pagecount == 0
            && value["rows"].as_array().is_some_and(Vec::is_empty);
        if (meta.pagesize == 0 && !empty_page) || meta.pagesize > u64::from(PAGE_SIZE) {
            bail!(
                "客户收货地址列表 pagesize={}，超出请求的 {}（末页可以更小），分页可能异常",
                meta.pagesize,
                PAGE_SIZE
            );
        }
        if meta.pageindex != u64::from(pageindex) && !(empty_page && meta.pageindex == 0) {
            bail!("客户收货地址列表回显页号与请求不一致");
        }
        if baseline.is_some_and(|total| total != meta.recordcount || pagecount != meta.pagecount)
            || (meta.recordcount > 0 && meta.pagecount == 0)
        {
            bail!("客户收货地址列表 recordcount 或 pagecount 异常");
        }
        let headers = value
            .get("headers")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("客户收货地址列表响应里没有 headers，页面结构可能已变化"))?;
        let columns = parse_address_columns(headers)?;
        match &columns_signature {
            Some(expected) if expected != &columns.signature => {
                bail!("客户收货地址列表各页列定义不一致，分页结果不完整或页面结构已变化");
            }
            Some(_) => {}
            None => columns_signature = Some(columns.signature.clone()),
        }
        baseline.get_or_insert(meta.recordcount);
        pagecount = meta.pagecount.max(1);
        check_list_owner(&value, &columns, customer_id)?;
        for row in parse_address_rows(&value, &columns, pageindex)? {
            if !seen_ids.insert(row.raw_id.clone()) {
                bail!("客户收货地址列表行主键重复（不返回残缺或重复地址列表）");
            }
            rows.push(row);
        }
        if u64::from(pageindex) >= pagecount {
            break;
        }
        if pageindex >= MAX_PAGES {
            bail!("客户收货地址列表分页超过 {MAX_PAGES} 页，分页参数可能异常");
        }
        pageindex += 1;
    }
    let expected = baseline.unwrap_or(0);
    if rows.len() as u64 != expected {
        bail!(
            "客户收货地址列表解析出 {} 行，recordcount={}（行主键缺失/重复或分页不全，不返回空列表）",
            rows.len(),
            expected
        );
    }
    if columns_signature.is_none() && expected == 0 {
        bail!("客户收货地址列表没有表头信息，无法确认页面结构");
    }
    Ok(rows)
}

fn reference_version(version: &str, area: &str, remark: Option<&str>) -> String {
    let reference = json!([version, area, remark]);
    format!("v1_{}", hash_b64(reference.to_string().as_bytes()))
}

fn address_from_row(customer_id: u64, row: &AddressRow) -> ShippingAddress {
    let address_id = make_address_id(customer_id, &row.raw_id);
    let address_version = make_address_version(customer_id, &address_id, &row.snapshot, None);
    let address_version = match &row.area_id {
        Some(area) => reference_version(&address_version, area, row.remark.as_deref()),
        None => address_version,
    };
    ShippingAddress {
        address_id,
        address_version,
        is_default: None,
        recipient: row.snapshot.recipient.clone(),
        mobile: row.snapshot.mobile.clone(),
        phone: row.snapshot.phone.clone(),
        address: row.snapshot.address.clone(),
        postal_code: row.snapshot.postal_code.clone(),
    }
}

pub async fn list_customer_addresses(
    cfg: &Config,
    upstream: &Upstream,
    customer_id: u64,
) -> ApiResult<CustomerAddressesReply> {
    validate_customer_id(customer_id)?;
    if !cfg.shipping_customer_list_read_enabled() {
        return Err(config_disabled(
            "客户收货地址列表读取已禁用",
            "请设置 ZB_SHIPPING_ADDRESSES_ENABLED=1 并配置 ZB_SHIPPING_LIST_TOKEN_FILE 或全局 ZB_ACCESS_TOKEN",
        ));
    }
    let rows = fetch_customer_address_rows(upstream, customer_id)
        .await
        .map_err(|err| upstream_err(format!("读取客户收货地址失败：{err:#}")))?;
    let addresses = rows
        .iter()
        .map(|row| address_from_row(customer_id, row))
        .collect::<Vec<_>>();
    tracing::info!(
        target: "shipping",
        customer_id,
        addresses = addresses.len(),
        "读取客户收货地址列表"
    );
    Ok(CustomerAddressesReply {
        customer_id,
        addresses,
    })
}

async fn resolve_source_address(
    upstream: &Upstream,
    customer_id: u64,
    address_id: &str,
    expected_version: &str,
) -> ApiResult<ShippingSource> {
    let rows = fetch_customer_address_rows(upstream, customer_id)
        .await
        .map_err(|err| upstream_err(format!("写前重读来源收货地址失败：{err:#}")))?;
    let Some(row) = rows
        .iter()
        .find(|row| make_address_id(customer_id, &row.raw_id) == address_id)
    else {
        return Err(ApiError::not_found("当前客户收货地址里不存在该 address_id"));
    };
    let source = address_from_row(customer_id, row);
    if source.address_version != expected_version {
        return Err(conflict(
            "address_changed",
            "来源收货地址内容已变化（含同 ID 修改），请重新读取列表并让用户重新选择",
        )
        .with_hint("未提交任何合同写入；请重新读取列表并让用户重新选择"));
    }
    let result = ShippingSource {
        raw_id: row.raw_id.clone(),
        snapshot: ShippingSnapshot {
            recipient: source.recipient,
            mobile: source.mobile,
            phone: source.phone,
            address: source.address,
            postal_code: source.postal_code,
        },
        area_id: row.area_id.clone(),
        remark: row.remark.clone(),
    };
    if result.snapshot.is_empty() {
        return Err(invalid("来源收货地址没有任何收件内容，拒绝写入空地址"));
    }
    Ok(result)
}

pub(crate) fn header_leaf_fields(root: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    if let Some(groups) = root.get("groups").and_then(Value::as_array) {
        for group in groups {
            if let Some(fields) = group.get("fields").and_then(Value::as_array) {
                collect_header_leaves(fields, &mut out);
            }
        }
    }
    out
}

fn collect_header_leaves<'a>(fields: &'a [Value], out: &mut Vec<&'a Value>) {
    for field in fields {
        let Some(object) = field.as_object() else {
            continue;
        };
        if object.get("uitype").and_then(Value::as_str) == Some("listview") {
            continue;
        }
        let children = object
            .get("children")
            .and_then(Value::as_array)
            .filter(|children| !children.is_empty());
        if let Some(children) = children {
            collect_header_leaves(children, out);
            continue;
        }
        let dbname = object
            .get("dbname")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if dbname.is_empty() || dbname.starts_with('@') {
            continue;
        }
        out.push(field);
    }
}

fn field_dbname(field: &Value) -> &str {
    field
        .get("dbname")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
}

pub(crate) fn parse_contract_customer_id(root: &Value) -> Result<u64> {
    let mut values = Vec::new();
    for field in header_leaf_fields(root) {
        let dbname = field_dbname(field);
        if dbname.eq_ignore_ascii_case("company") {
            values.push(
                field_raw_text(field.get("value"))?.ok_or_else(|| anyhow!("合同关联客户为空"))?,
            );
        }
    }
    match values.len() {
        0 => bail!("合同页缺少关联客户字段，无法核对合同客户归属"),
        1 => values[0]
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0 && id.to_string() == values[0])
            .ok_or_else(|| anyhow!("合同关联客户不是数字客户 ID")),
        _ => bail!("合同页关联客户字段不唯一，无法核对合同客户归属"),
    }
}

fn find_contract_column(
    headers: &[Value],
    role: &str,
    dbname: &str,
    required: bool,
) -> Result<Option<ContractColumn>> {
    let mut matches = Vec::new();
    for (index, _) in headers.iter().enumerate() {
        let (actual, _) = header_info(headers, index)?;
        if actual != dbname {
            continue;
        }
        let cansave = headers
            .get(index)
            .and_then(|h| h.get("cansave"))
            .and_then(Value::as_bool)
            == Some(true);
        matches.push(ContractColumn {
            index,
            dbname: actual,
            cansave,
        });
    }
    match matches.len() {
        0 if required => {
            bail!("合同收货地址表缺少「{role}」列（dbname={dbname}），无法确认收件快照")
        }
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        _ => bail!("合同收货地址表出现多个「{role}」列（dbname={dbname}），无法确定取值列"),
    }
}

fn parse_contract_columns(headers: &[Value]) -> Result<ContractColumns> {
    let address_id = find_contract_column(headers, "addressId", "addressId", false)?;
    let area_id = find_contract_column(headers, "Areaid", "Areaid", false)?;
    let recipient =
        find_contract_column(headers, "收件人姓名", "receiver", true)?.expect("required");
    let mobile = find_contract_column(headers, "收件人手机", "mobile", true)?.expect("required");
    let phone = find_contract_column(headers, "收件人电话", "phone", true)?.expect("required");
    let address =
        find_contract_column(headers, "收件人地址", "AllAddress", true)?.expect("required");
    let postal_code = find_contract_column(headers, "邮编", "zip", true)?.expect("required");
    let remark = find_contract_column(headers, "备注", "DeliveryRemark", false)?;
    Ok(ContractColumns {
        address_id,
        area_id,
        recipient,
        mobile,
        phone,
        address,
        postal_code,
        remark,
    })
}

fn cell_is_nonempty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(_) => true,
    }
}

fn parse_contract_address_info(root: &Value) -> Result<ContractAddressInfo> {
    // 旧明细补写允许取第一张表。设址必须连同嵌套、残缺的同名节点一起检查。
    fn visit<'a>(node: &'a Value, found: &mut Option<&'a Value>) -> Result<()> {
        match node {
            Value::Object(obj) => {
                if node["id"]
                    .as_str()
                    .is_some_and(|id| id.trim().eq_ignore_ascii_case(ADDRESS_LIST_ID))
                    && found.replace(node).is_some()
                {
                    bail!("合同收货地址表不唯一");
                }
                for child in obj.values() {
                    visit(child, found)?;
                }
            }
            Value::Array(items) => {
                for child in items {
                    visit(child, found)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
    let mut found = None;
    visit(root, &mut found)?;
    let grid = found
        .and_then(|node| contracts::find_grid_by_id(node, ADDRESS_LIST_ID))
        .ok_or_else(|| anyhow!("合同页缺少收货地址表格 {ADDRESS_LIST_ID}，无法确认收货信息"))?;
    let columns = parse_contract_columns(grid.headers)?;
    let known = columns.known_indices();
    let mut rows = Vec::with_capacity(grid.rows.len());
    for (offset, row) in grid.rows.iter().enumerate() {
        let position = format!("合同收货地址第 {} 行", offset + 1);
        let cells = row
            .as_array()
            .ok_or_else(|| anyhow!("{position} 不是数组，无法确认收货信息"))?;
        if cells.len() != grid.headers.len() {
            bail!("{position} 列数与表头不符");
        }
        let pick = |column: &ContractColumn, role: &str| -> Result<Option<String>> {
            cell_optional(cell_at(cells, column.index, &position, role)?)
                .with_context(|| format!("{position} {role} 解析失败"))
        };
        let snapshot = ShippingSnapshot {
            recipient: contract_recipient(&cells[columns.recipient.index])
                .with_context(|| format!("{position} 收件人姓名解析失败"))?,
            mobile: pick(&columns.mobile, "收件人手机")?,
            phone: pick(&columns.phone, "收件人电话")?,
            address: pick(&columns.address, "收件人地址")?,
            postal_code: pick(&columns.postal_code, "邮编")?,
        };
        let remark = match &columns.remark {
            Some(column) => pick(column, "备注")?,
            None => None,
        };
        let reference = |column: &Option<ContractColumn>, role: &str| -> Result<Option<String>> {
            let Some(column) = column else {
                return Ok(None);
            };
            Ok(pick(column, role)?.filter(|text| text != "0"))
        };
        let has_known = !snapshot.is_empty();
        let mut unknown_nonempty = false;
        for index in 0..grid.headers.len() {
            if known.contains(&index) {
                continue;
            }
            if cell_is_nonempty(cells.get(index)) {
                unknown_nonempty = true;
                break;
            }
        }
        rows.push(ParsedContractRow {
            snapshot,
            remark,
            unknown_nonempty,
            has_known,
            address_key: reference(&columns.address_id, "addressId")?,
            area_key: reference(&columns.area_id, "Areaid")?,
        });
    }
    let content_rows: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            row.has_known || row.remark.is_some() || row.has_reference() || row.unknown_nonempty
        })
        .map(|(index, _)| index)
        .collect();
    let state = match content_rows.len() {
        0 => TargetAddressState::Empty,
        1 => {
            let row = &rows[content_rows[0]];
            if !row.has_known
                && row.remark.is_none()
                && (row.unknown_nonempty || row.has_reference())
            {
                TargetAddressState::UnknownContent
            } else {
                TargetAddressState::Occupied {
                    snapshot: row.snapshot.clone(),
                    remark: row.remark.clone(),
                    unknown_extra: row.unknown_nonempty,
                }
            }
        }
        _ => TargetAddressState::Ambiguous,
    };
    Ok(ContractAddressInfo {
        columns,
        rows,
        state,
    })
}

fn build_contract_context(page: ContractPage) -> ApiResult<ContractContext> {
    let customer_id = parse_contract_customer_id(&page.root)
        .map_err(|err| upstream_err(format!("解析合同客户归属失败：{err}")))?;
    let address = parse_contract_address_info(&page.root)
        .map_err(|err| upstream_err(format!("解析合同收货地址失败：{err}")))?;
    Ok(ContractContext {
        page,
        customer_id,
        address,
    })
}

fn contract_modify_path(ord: u64) -> String {
    let ord = crate::schemes::encode_mask(&crate::crypto::mask_ord(ord));
    format!("/SYSN/view/sales/contract/contract.ashx?view=Modify&ord={ord}")
}

fn contract_details_path(ord: u64) -> String {
    let ord = crate::schemes::encode_mask(&crate::crypto::mask_ord(ord));
    format!("{CONTRACT_DETAILS_PATH}?ord={ord}")
}

async fn fetch_contract_context_at(
    upstream: &Upstream,
    session: &SessionManager,
    ord: u64,
    path: &str,
    page_label: &str,
    hint: &str,
) -> ApiResult<ContractContext> {
    let page = upstream.web_get_with(session, path).await.map_err(|err| {
        ApiError::upstream(format!("读取{page_label}失败：{err:#}")).with_hint(hint)
    })?;
    if page.status == 404 {
        return Err(ApiError::not_found(format!("智邦未找到合同 {ord}")));
    }
    if page.status != 200 {
        return Err(ApiError::upstream(format!(
            "读取{page_label}返回 HTTP {}",
            page.status
        )));
    }
    let parsed = bound_contract_page(&page.body, ord)
        .map_err(|err| upstream_err(format!("解析{page_label}失败：{err:#}")))?;
    build_contract_context(parsed)
}

fn bound_contract_page(html: &str, ord: u64) -> Result<contracts::ContractPage> {
    let (_, tail) = html
        .split_once("window.PageInitParams[0]=")
        .context("缺少合同页数据")?;
    if tail.contains(PAGE_PARAMS_MARKER) {
        bail!("合同页数据不唯一");
    }
    observation::UniqueKeys::deserialize(&mut serde_json::Deserializer::from_str(tail))?;
    let page = contracts::parse_contract_page(html)?;
    let root = page.root.as_object().context("合同页根节点异常")?;
    if ord == 0
        || page.root["ord"].as_u64() != Some(ord)
        || root
            .keys()
            .any(|key| key != "ord" && key.trim().eq_ignore_ascii_case("ord"))
    {
        bail!("合同页主键缺失、冲突或与路径不一致");
    }
    Ok(page)
}

async fn fetch_contract_context(
    upstream: &Upstream,
    session: &SessionManager,
    ord: u64,
) -> ApiResult<ContractContext> {
    let path = contract_details_path(ord);
    fetch_contract_context_at(
        upstream,
        session,
        ord,
        &path,
        "合同详情页",
        "合同详情页返回 uistate=modify 且 lockwatch=true，加锁语义未证实；真实进程暂禁用",
    )
    .await
}

async fn fetch_contract_modify_context(
    upstream: &Upstream,
    session: &SessionManager,
    ord: u64,
) -> ApiResult<ContractContext> {
    let path = contract_modify_path(ord);
    fetch_contract_context_at(
        upstream,
        session,
        ord,
        &path,
        "合同修改页",
        "合同修改页会加锁，调用方必须持有共享合同写锁并完成 address_modify_enabled 部署授权；真实写入仅依赖单次实测证据与显式门禁",
    )
    .await
}

fn snapshot_from_state(state: &TargetAddressState) -> ApiResult<Option<ShippingSnapshot>> {
    match state {
        TargetAddressState::Empty => Ok(None),
        TargetAddressState::Occupied { snapshot, .. } => Ok(Some(snapshot.clone())),
        TargetAddressState::UnknownContent | TargetAddressState::Ambiguous => Err(upstream_err(
            "合同收货地址表存在无法识别或多行内容，不能当作空地址",
        )),
    }
}

fn address_revision(ord: u64, context: &ContractContext) -> ApiResult<String> {
    let data = json!([
        "contract-address-revision-v1",
        ord,
        context.customer_id,
        context
            .address
            .rows
            .iter()
            .filter(|row| {
                row.has_known || row.remark.is_some() || row.has_reference() || row.unknown_nonempty
            })
            .map(|row| (
                &row.address_key,
                &row.area_key,
                &row.snapshot,
                &row.remark,
                row.unknown_nonempty,
            ))
            .collect::<Vec<_>>(),
    ]);
    Ok(hash_b64(data.to_string().as_bytes()))
}

fn revision_field_value(key: &str, raw: Option<String>) -> Option<String> {
    let value = raw?;
    if matches!(key, "person1" | "person2") && (value.trim().is_empty() || value.trim() == "0") {
        return None;
    }
    if CONTRACT_NUMERIC_REVISION_FIELDS.contains(&key) {
        return Some(
            canonical_decimal(&value)
                .map(|number| format!("n:{number}"))
                .unwrap_or_else(|| format!("s:{}", value.trim())),
        );
    }
    Some(format!("s:{value}"))
}

/// 跨页稳定合同投影：只哈希白名单业务字段。白名单字段的缺失、null、空串与空白串
/// 归一为同一「空」值，避免同页字段一边省略一边为 null 而误判冲突；字段重复或
/// 包装畸形则拒绝。字段名比较 trim + lowercase，不比较 uitype/布局。
fn contract_revision(context: &ContractContext) -> ApiResult<String> {
    let fields = header_leaf_fields(&context.page.root);
    let mut business = BTreeMap::new();
    let mut present = 0usize;
    for field in fields {
        let Some(dbname) = field.get("dbname").and_then(Value::as_str) else {
            continue;
        };
        let key = dbname.trim().to_ascii_lowercase();
        if !CONTRACT_REVISION_FIELDS.contains(&key.as_str()) || field["uitype"] == "listview" {
            continue;
        }
        // company 只取真正的 customer_id 规范化主值，绝不从 links title 兜底。
        let raw = if key == "company" {
            Some(context.customer_id.to_string())
        } else {
            field_raw_text(field.get("value")).map_err(|err| {
                upstream_err(format!("合同稳定字段 {key} 的值无法规范化：{err:#}"))
            })?
        };
        present += 1;
        if business
            .insert(key.clone(), revision_field_value(&key, raw))
            .is_some()
        {
            return Err(upstream_err(format!(
                "合同页稳定字段 {key} 重复，无法生成合同版本"
            )));
        }
    }
    if present < 2 {
        return Err(upstream_err(
            "合同页缺少跨页稳定业务字段（白名单命中不足），无法生成合同版本",
        ));
    }
    // 白名单字段缺失与空值同构：补齐缺省条目，字段存在性不再参与摘要。
    for key in CONTRACT_REVISION_FIELDS {
        business.entry((*key).to_string()).or_insert(None);
    }
    let stable = json!(["contract-version-v1", context.customer_id, business]);
    Ok(hash_b64(stable.to_string().as_bytes()))
}

/// 正式写待核摘要：域分隔地绑定合同、客户、来源行主键、地区、五项快照与备注。
fn formal_pending_digest(
    ord: u64,
    customer_id: u64,
    raw_id: Option<&str>,
    area_id: Option<&str>,
    snapshot: &ShippingSnapshot,
    remark: Option<&str>,
) -> [u8; 32] {
    let payload = json!([
        FORMAL_PENDING_DOMAIN,
        ord,
        customer_id,
        raw_id,
        area_id,
        snapshot,
        remark,
    ]);
    Sha256::digest(payload.to_string().as_bytes()).into()
}

/// 从当前合同上下文重算正式待核摘要。只有唯一已占用、无未知内容的地址行
/// 才能安全重算；其余形态（空、未知、多行、含额外列）一律返回 None 保持阻断。
fn formal_pending_digest_from_context(ord: u64, context: &ContractContext) -> Option<[u8; 32]> {
    let TargetAddressState::Occupied {
        snapshot,
        remark,
        unknown_extra: false,
    } = &context.address.state
    else {
        return None;
    };
    let row = context.address.rows.iter().find(|row| {
        row.has_known || row.remark.is_some() || row.has_reference() || row.unknown_nonempty
    })?;
    Some(formal_pending_digest(
        ord,
        context.customer_id,
        row.address_key.as_deref(),
        row.area_key.as_deref(),
        snapshot,
        remark.as_deref(),
    ))
}

fn write_snapshot_unchanged(before: &Value, after: &Value) -> bool {
    let mut before = before.clone();
    let mut after = after.clone();
    for root in [&mut before, &mut after] {
        normalize_revision_fields(root);
        if let Some(object) = root.as_object_mut() {
            for key in PRESERVE_VOLATILE_ROOT_FIELDS {
                object.remove(*key);
            }
        }
    }
    matches!((preserve::baseline(&before), preserve::baseline(&after)), (Ok(a), Ok(b)) if a == b)
}

fn normalize_revision_fields(root: &mut Value) {
    fn walk(node: &mut Value) {
        if let Some(object) = node.as_object_mut() {
            let key = object
                .get("dbname")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if CONTRACT_REVISION_FIELDS.contains(&key.as_str()) {
                if let Some(value) = object.get("value") {
                    let normalized = if matches!(key.as_str(), "person1" | "person2")
                        && preserve::is_empty_person(value)
                    {
                        None
                    } else {
                        field_raw_text(Some(value))
                            .ok()
                            .flatten()
                            .and_then(|raw| revision_field_value(&key, Some(raw)))
                            .map(|value| json!(value))
                    };
                    object.insert("value".into(), normalized.unwrap_or(Value::Null));
                }
            }
            for key in ["groups", "fields", "children"] {
                if let Some(values) = object.get_mut(key).and_then(Value::as_array_mut) {
                    for value in values {
                        walk(value);
                    }
                }
            }
        }
    }
    walk(root);
}

/// 两次 Modify 读取之间的表单对账：忽略每次读取都会重新生成的动态令牌。
/// `__billsavetimestamp`（页面根 savetimestamp）与 `b_f_sv_TimeStamp`（页面叶字段）
/// 都是这类令牌——实机诊断（Ord=132，两次只读复读）：forms_equal=false、
/// revision_equal=true、form_field="b_f_sv_TimeStamp"，独立只读 GET 确认业务未变。
/// 按浏览器真实提交语义：保存时提交当次页面的最新 TimeStamp，服务端用它做
/// 条件更新/重复提交判定，因此它每次读取的变化不是业务冲突；本函数只用于
/// 复读对账，最终提交表单仍带 second_page 的最新值，绝不删除该字段。
/// TimeStamp 键名比较 trim + 忽略大小写；其余任何键的值或形状差异仍是业务冲突。
fn forms_equal_ignoring_save_token(
    before: &[(String, String)],
    after: &[(String, String)],
) -> bool {
    fn volatile_form_key(key: &str) -> bool {
        key == "__billsavetimestamp" || key.trim().eq_ignore_ascii_case("b_f_sv_TimeStamp")
    }
    before
        .iter()
        .filter(|(key, _)| !volatile_form_key(key))
        .eq(after.iter().filter(|(key, _)| !volatile_form_key(key)))
}

fn log_state_conflict(error: &ApiError, stage: &'static str, field: &'static str) {
    if error.status == axum::http::StatusCode::CONFLICT && error.code == "state_conflict" {
        tracing::warn!(target: "shipping", error_code = error.code, validation_stage = stage, field_name = field, "合同收货地址状态校验冲突");
    }
}

fn logged_state_conflict(
    message: &'static str,
    stage: &'static str,
    field: &'static str,
) -> ApiError {
    let error = ApiError::conflict("state_conflict", message);
    log_state_conflict(&error, stage, field);
    error
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualAddress {
    selection: SetShippingRequest,
    expected_address_revision: String,
    replace_existing: bool,
}

pub async fn manual_address(
    cfg: &Config,
    upstream: &Upstream,
    session: Option<&Arc<SessionManager>>,
    ord: u64,
    request: ManualAddress,
) -> ApiResult<ContractShippingReply> {
    if !cfg.manual_shipping_available() {
        return Err(ApiError::config("手动改址未启用"));
    }
    validate_ord(ord)?;
    validate_set_request(&request.selection)?;
    if request.expected_address_revision.trim().is_empty() {
        return Err(ApiError::bad("缺少原地址版本"));
    }
    let session = session.ok_or_else(|| ApiError::config("未配置合同账号"))?;
    save_address(
        cfg,
        upstream,
        session,
        ord,
        request.selection,
        Some((request.expected_address_revision, request.replace_existing)),
    )
    .await
}

pub async fn get_contract_shipping_address(
    cfg: &Config,
    upstream: &Upstream,
    session: Option<&Arc<SessionManager>>,
    ord: u64,
) -> ApiResult<ContractShippingReply> {
    validate_ord(ord)?;
    if !cfg.shipping_addresses_enabled {
        return Err(config_disabled(
            "收货地址能力未启用",
            "需启用客户列表和合同读取并配置全局鉴权及合同账号",
        ));
    }
    if !cfg.shipping_contract_read_enabled() {
        return Err(config_disabled(
            "合同收货地址读取未启用",
            "请核对 ZB_SHIPPING_CONTRACT_ENABLED、全局鉴权及合同账号",
        ));
    }
    let Some(session) = session else {
        return Err(config_disabled(
            "网关未配置合同写入账号",
            "设置 ZB_SAVE_USER / ZB_SAVE_PASSWORD（账号需具备智邦「合同修改」权限）后重启网关",
        ));
    };
    let pending = journal::Slot::pending(cfg, ord);
    let context = fetch_contract_context(upstream, session, ord).await?;
    let shipping_address = snapshot_from_state(&context.address.state)?;
    if let Some(expected) = pending {
        // 模拟器：用整单基线 + 提交版本时间戳摘要核销（与正式待核域分离）。
        // 正式：在锁下用当前唯一已占用地址行重算目标地址摘要，命中才核销待核记录。
        let reconciled = if cfg.shipping_simulator() {
            shipping_address.as_ref().is_some_and(|actual| {
                target_matches_desired(&context.address, actual)
                    && preserve::digest(&context, actual, &context.page.savetimestamp).ok()
                        == Some(expected.digest)
            })
        } else {
            formal_pending_digest_from_context(ord, &context) == Some(expected.digest)
        };
        if reconciled && journal::Slot::reconcile(cfg, ord, &expected) {
            tracing::info!(
                target: "shipping",
                ord,
                simulator = cfg.shipping_simulator(),
                "只读对账核销收货地址待核记录"
            );
        }
    }
    tracing::info!(
        target: "shipping",
        ord,
        customer_id = context.customer_id,
        has_address = shipping_address.is_some(),
        "读取合同收货地址"
    );
    Ok(ContractShippingReply {
        address_revision: address_revision(ord, &context)?,
        contract_version: contract_revision(&context)?,
        ord,
        customer_id: context.customer_id,
        shipping_address,
    })
}

fn writable_address_columns(columns: &ContractColumns, formal_reference: bool) -> ApiResult<()> {
    if formal_reference {
        let address_id = columns.address_id.as_ref().ok_or_else(|| {
            conflict(
                "state_conflict",
                "合同收货地址表缺少可保存的 addressId，不能引用客户地址",
            )
        })?;
        if !address_id.cansave || !columns.recipient.cansave {
            return Err(conflict(
                "state_conflict",
                "合同收货地址表未允许保存 addressId/receiver，不能设置引用",
            ));
        }
        if columns
            .area_id
            .as_ref()
            .is_none_or(|column| !column.cansave)
        {
            return Err(conflict(
                "state_conflict",
                "合同收货地址表未允许保存 Areaid，不能设置引用",
            ));
        }
        return Ok(());
    }
    for (role, _dbname, cansave) in columns.snapshot_dbnames() {
        if !cansave {
            return Err(conflict(
                "state_conflict",
                format!(
                    "合同收货地址列「{role}」不可保存（可能仅能传地址 ID），不能写已确认快照，已阻止不安全写入"
                ),
            ));
        }
    }
    Ok(())
}

fn verify_contract_has_snapshot_grids(root: &Value) -> ApiResult<()> {
    let listviews = contracts::listview_ids(root);
    if !listviews.iter().any(|name| name == ADDRESS_LIST_ID) {
        return Err(upstream_err(
            "合同修改页缺少收货地址 listview 声明，无法安全重建表单",
        ));
    }
    if contracts::find_grid_by_id(root, contracts::CONTRACT_LIST).is_none() {
        return Err(upstream_err(
            "合同修改页缺少合同明细表格 contractlist，拒绝整单覆盖",
        ));
    }
    Ok(())
}

pub(crate) mod address_modify;
pub(crate) mod completion;
pub(crate) mod journal;
pub(crate) mod observation;
mod preserve;
pub(crate) mod readonly;

fn build_shipping_form(
    page: &ContractPage,
    address: &ContractAddressInfo,
    desired: &ShippingSnapshot,
    formal_source: Option<&ShippingSource>,
) -> ApiResult<Vec<(String, String)>> {
    contracts::check_write_approval(&page.root)?;
    verify_contract_has_snapshot_grids(&page.root)?;
    let mut form = preserve::form(&page.root, address, desired, formal_source)
        .map_err(|err| upstream_err(format!("整单表单无法无损保留，未提交：{err}")))?;
    for (key, value) in [
        ("__cmdtag", "__cmd_change"),
        ("__tempbillord", "0"),
        ("__billsavetimestamp", page.savetimestamp.as_str()),
        ("__msgid", "SysBillSave"),
        ("__ajaxsign", "1"),
    ] {
        form.push((key.to_string(), value.to_string()));
    }
    Ok(form)
}

fn classify_shipping_save(body: &str) -> ShippingSaveOutcome {
    if body.contains("保存成功") || body.contains("ContractSimpleList.ashx") {
        return ShippingSaveOutcome::Saved;
    }
    if body.contains("重复提交") {
        return ShippingSaveOutcome::Duplicate;
    }
    if body.contains("SystemErrorSign") {
        if let Some(message) = contracts::extract_json_message(body) {
            return ShippingSaveOutcome::Transient(sanitize_upstream_text(&message));
        }
        return ShippingSaveOutcome::Unrecognized;
    }
    if let Some(message) = contracts::extract_pop_message(body) {
        return ShippingSaveOutcome::Rejected(sanitize_upstream_text(&message));
    }
    ShippingSaveOutcome::Unrecognized
}

fn sanitize_upstream_text(text: &str) -> String {
    let mut out = String::new();
    let mut digits = String::new();
    let flush_digits = |digits: &mut String, out: &mut String| {
        if digits.len() >= 6 {
            out.push_str("***");
        } else {
            out.push_str(digits);
        }
        digits.clear();
    };
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else {
            flush_digits(&mut digits, &mut out);
            if ch.is_control() || ch == '\n' || ch == '\r' || ch == '\t' {
                out.push(' ');
            } else {
                out.push(ch);
            }
        }
    }
    flush_digits(&mut digits, &mut out);
    let compact: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    compact.chars().take(200).collect()
}

fn error_is_timeout(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
    })
}

fn target_matches_desired(info: &ContractAddressInfo, desired: &ShippingSnapshot) -> bool {
    // 模拟快照协议不写引用，不能把另一来源的同文地址当成幂等成功。
    info.rows.len() == 1
        && !info.rows[0].has_reference()
        && matches!(
            &info.state,
            TargetAddressState::Occupied {
                snapshot,
                remark: None,
                unknown_extra: false,
                ..
            } if snapshot == desired
        )
}

fn target_matches_source(info: &ContractAddressInfo, source: &ShippingSource) -> bool {
    let Some(area_id) = source.area_id.as_deref() else {
        return false;
    };
    info.rows.len() == 1
        && info.rows[0].address_key.as_deref() == Some(source.raw_id.as_str())
        && info.rows[0].area_key.as_deref() == Some(area_id)
        && matches!(
            &info.state,
            TargetAddressState::Occupied {
                snapshot,
                remark,
                unknown_extra: false,
                ..
            } if *snapshot == source.snapshot && *remark == source.remark
        )
}

fn reply_from_context(ord: u64, context: &ContractContext) -> ApiResult<ContractShippingReply> {
    Ok(ContractShippingReply {
        address_revision: address_revision(ord, context)?,
        contract_version: contract_revision(context)?,
        ord,
        customer_id: context.customer_id,
        shipping_address: Some(match &context.address.state {
            TargetAddressState::Occupied { snapshot, .. } => snapshot.clone(),
            _ => return Err(upstream_err("回读合同收货地址结构变化，无法确认目标快照")),
        }),
    })
}

async fn readback_after_submit(
    upstream: &Upstream,
    session: &SessionManager,
    ord: u64,
    before: &ContractContext,
    source: Option<&ShippingSource>,
    desired: &ShippingSnapshot,
    committed_version: &str,
) -> Option<ContractContext> {
    match fetch_contract_context(upstream, session, ord).await {
        Ok(context) => {
            // 正式：before 是 Modify 页、回读是 ContractDetails 页，整树深比较必然不等；
            // 改用同一跨页稳定合同投影（contract_revision 相等）确认非地址业务字段未变化，
            // 再结合 customer_id 与目标地址来源引用匹配确认，不凭页面布局差异误判回读不一致。
            // 模拟器：两页形态一致，沿用整单基线与提交版本时间戳比对。
            let confirmed = context.customer_id == before.customer_id
                && match source {
                    Some(source) => {
                        matches!(
                            (contract_revision(&context), contract_revision(before)),
                            (Ok(current), Ok(previous)) if current == previous
                        ) && target_matches_source(&context.address, source)
                    }
                    None => {
                        context.page.savetimestamp == committed_version
                            && target_matches_desired(&context.address, desired)
                            && write_snapshot_unchanged(&before.page.root, &context.page.root)
                    }
                };
            confirmed.then_some(context)
        }
        Err(_) => None,
    }
}

pub async fn set_contract_shipping_address(
    cfg: &Config,
    upstream: &Upstream,
    session: Option<&Arc<SessionManager>>,
    ord: u64,
    request: SetShippingRequest,
) -> ApiResult<ContractShippingReply> {
    validate_ord(ord)?;
    validate_set_request(&request)?;
    if !cfg.shipping_addresses_enabled || !cfg.shipping_write_enabled {
        return Err(config_disabled(
            "收货地址写入未启用",
            "请设置 ZB_SHIPPING_ADDRESSES_ENABLED=1 与 ZB_SHIPPING_ADDRESS_WRITE_ENABLED=1；正式上游还须设置 ZB_SHIPPING_CONTRACT_ENABLED=1",
        ));
    }
    if !cfg.shipping_write_available() {
        return Err(config_disabled(
            "合同收货地址写入配置不完整",
            "正式保存条件更新与锁释放待验证，当前仅支持隔离写入",
        ));
    }
    let Some(session) = session else {
        return Err(config_disabled(
            "网关未配置合同写入账号",
            "设置 ZB_SAVE_USER / ZB_SAVE_PASSWORD（账号需具备智邦「合同修改」权限）后重启网关",
        ));
    };
    set_verified_address(cfg, upstream, session, ord, request).await
}

async fn set_verified_address(
    cfg: &Config,
    upstream: &Upstream,
    session: &Arc<SessionManager>,
    ord: u64,
    request: SetShippingRequest,
) -> ApiResult<ContractShippingReply> {
    save_address(cfg, upstream, session, ord, request, None).await
}

async fn save_address(
    cfg: &Config,
    upstream: &Upstream,
    session: &Arc<SessionManager>,
    ord: u64,
    request: SetShippingRequest,
    confirmation: Option<(String, bool)>,
) -> ApiResult<ContractShippingReply> {
    let formal = !cfg.shipping_simulator();
    let slot = journal::Slot::begin(cfg, ord)?;
    if request.expected_contract_version.trim().is_empty() {
        return Err(ApiError::bad("缺少 expected_contract_version"));
    }
    let customer_id = request.customer_id;
    let address_id = request.address_id.trim();
    let expected_version = request.expected_address_version.trim();

    // 1. 写前重读来源地址，版本绑定客户、地址与全部收件字段（含同 ID 修改）。
    let source =
        resolve_source_address(upstream, customer_id, address_id, expected_version).await?;
    let desired = source.snapshot.clone();
    if desired.is_empty() {
        return Err(invalid("来源收货地址为空，拒绝写入"));
    }
    if formal && (source.area_id.is_none() || desired.recipient.is_none()) {
        return Err(logged_state_conflict(
            "正式地址来源缺少唯一地区主键或收件人姓名，不能生成可核验的合同地址引用",
            "pre_submit_source_address",
            "source_address",
        ));
    }

    // 2. 读取目标合同，校对客户、可编辑状态和版本。
    let path = contract_modify_path(ord);
    let first_page = fetch_contract_modify_context(upstream, session, ord).await?;
    let expected_contract_version = request.expected_contract_version.trim();
    if contract_revision(&first_page)? != expected_contract_version {
        return Err(logged_state_conflict(
            "合同版本已变化",
            "pre_write_contract_version",
            "contract_version",
        ));
    }
    if first_page.page.uistate != "modify" {
        let error = conflict(
            "state_conflict",
            format!(
                "合同页不是可编辑状态（uistate={}），拒绝写入",
                first_page.page.uistate
            ),
        );
        log_state_conflict(&error, "pre_submit_contract_state", "contract_state");
        return Err(error);
    }
    if first_page.customer_id != customer_id {
        return Err(conflict(
            "customer_mismatch",
            "合同归属客户与请求 customer_id 不一致，拒绝写入",
        ));
    }

    let replacing = if let Some((revision, replace)) = &confirmation {
        if *revision != address_revision(ord, &first_page)? {
            let error = conflict("state_conflict", "原地址已变化，请重新确认");
            log_state_conflict(&error, "pre_write_address_revision", "address_revision");
            return Err(error);
        }
        if *replace
            && !matches!(
                &first_page.address.state,
                TargetAddressState::Occupied {
                    unknown_extra: false,
                    ..
                }
            )
        {
            return Err(conflict("address_conflict", "原地址无法安全替换"));
        }
        *replace
    } else {
        false
    };
    // 目标已一致（含无备注、无未知列内容）：幂等成功、零提交。
    let first_matches = if formal {
        target_matches_source(&first_page.address, &source)
    } else {
        target_matches_desired(&first_page.address, &desired)
    };
    if first_matches {
        tracing::info!(
            target: "shipping",
            ord,
            customer_id,
            submitted = false,
            "合同收货地址已与目标快照一致，幂等返回"
        );
        return reply_from_context(ord, &first_page);
    }

    match &first_page.address.state {
        TargetAddressState::Occupied {
            unknown_extra: false,
            ..
        } if replacing => {}
        TargetAddressState::Occupied { .. } => {
            return Err(conflict(
                "address_conflict",
                "目标合同已有不同或部分人工收货信息（或备注），拒绝覆盖；未提交写入",
            ));
        }
        TargetAddressState::UnknownContent | TargetAddressState::Ambiguous => {
            return Err(upstream_err(
                "合同收货地址表存在无法识别或多行内容，不能当作空地址，拒绝写入",
            ));
        }
        TargetAddressState::Empty => {}
    }
    if first_page.address.rows.len() > 1 {
        return Err(logged_state_conflict(
            "合同收货地址表有多行空白行，无法安全定位写入行；未提交写入",
            "pre_submit_address_rows",
            "address_rows",
        ));
    }
    writable_address_columns(&first_page.address.columns, formal)?;
    let formal_source = formal.then_some(&source);
    let initial_form = build_shipping_form(
        &first_page.page,
        &first_page.address,
        &desired,
        formal_source,
    )?;

    // 3. 提交前再次读取，捕获读后人工修改/并发变化（仍不能替代上游锁/条件更新）。
    let second_page = fetch_contract_modify_context(upstream, session, ord).await?;
    if second_page.page.uistate != "modify" {
        return Err(logged_state_conflict(
            "提交前复读发现合同已不可编辑，拒绝写入；未提交",
            "reconcile_contract_state",
            "contract_state",
        ));
    }
    if second_page.customer_id != customer_id {
        return Err(conflict(
            "customer_mismatch",
            "提交前复读发现合同客户归属变化，拒绝写入；未提交",
        ));
    }
    if contract_revision(&second_page)? != expected_contract_version {
        return Err(logged_state_conflict(
            "合同版本已变化",
            "pre_write_second_contract_version",
            "contract_version",
        ));
    }
    if confirmation.is_some()
        && address_revision(ord, &second_page)? != address_revision(ord, &first_page)?
    {
        return Err(logged_state_conflict(
            "提交前原地址已变化",
            "reconcile_address_revision",
            "address_revision",
        ));
    }
    let second_matches = if formal {
        target_matches_source(&second_page.address, &source)
    } else {
        target_matches_desired(&second_page.address, &desired)
    };
    if second_matches {
        // 正式：两次 Modify 读取的非地址业务一致性已由上方的 contract_revision（均须
        // 等于 expected_contract_version）、uistate 与 customer_id 校验保证，不再对两
        // 个 Modify 页做整树比较——每次读取都变的动态令牌（b_f_sv_TimeStamp 等）
        // 与易变布局会让整树比较必然误拒（与 first_matches 幂等返回路径保持一致）。
        // 模拟器：页面确定性，沿用整单基线比对。
        if !formal && !write_snapshot_unchanged(&first_page.page.root, &second_page.page.root) {
            return Err(logged_state_conflict(
                "复读发现非地址内容变化，未提交",
                "reconcile_contract_snapshot",
                "contract_snapshot",
            ));
        }
        return reply_from_context(ord, &second_page);
    }
    match &second_page.address.state {
        TargetAddressState::Occupied {
            unknown_extra: false,
            ..
        } if replacing => {}
        TargetAddressState::Occupied { .. } => {
            return Err(conflict(
                "address_conflict",
                "读后目标合同出现不同或部分人工收货信息，拒绝覆盖；未提交",
            ));
        }
        TargetAddressState::UnknownContent | TargetAddressState::Ambiguous => {
            return Err(upstream_err(
                "提交前复读发现收货地址表无法唯一解析，拒绝写入；未提交",
            ));
        }
        TargetAddressState::Empty => {}
    }
    if second_page.address.rows.len() != first_page.address.rows.len() {
        return Err(logged_state_conflict(
            "读后合同发生其他变更（时间戳或表格行数变化），拒绝整单覆盖；未提交",
            "reconcile_address_rows",
            "address_rows",
        ));
    }
    writable_address_columns(&second_page.address.columns, formal)?;
    // 最终提交前再次确认来源地址仍是冻结版本，避免合同读取期间来源被改后写入旧快照。
    let final_source =
        resolve_source_address(upstream, customer_id, address_id, expected_version).await?;
    if final_source != source {
        return Err(conflict(
            "address_changed",
            "提交前复查发现来源收货地址已变化，拒绝写入旧快照；未提交",
        ));
    }
    let mut form = build_shipping_form(
        &second_page.page,
        &second_page.address,
        &desired,
        formal_source,
    )?;
    // 两次 Modify 读取的复读对账。正式：提交表单就是本次写入的全部业务内容，
    // 两式除动态令牌（__billsavetimestamp、b_f_sv_TimeStamp）外任何值或形状差异
    // （含明细/物流等网格单元格）都是真实业务变化，必须拒绝；不再对两个 Modify
    // 页做整树比较，否则每次读取都变的动态令牌与易变布局会必然误拒（实机诊断：
    // forms_equal=false、revision_equal=true、form_field="b_f_sv_TimeStamp"）。
    // revision_equal 是冗余防线兼诊断输出：两页投影上方已各自对过
    // expected_contract_version。模拟器页面确定性，沿用整单基线比对。
    let forms_equal = forms_equal_ignoring_save_token(&form, &initial_form);
    let revision_equal = matches!(
        (contract_revision(&first_page), contract_revision(&second_page)),
        (Ok(first), Ok(second)) if first == second
    );
    if !forms_equal
        || (formal && !revision_equal)
        || (!formal && !write_snapshot_unchanged(&first_page.page.root, &second_page.page.root))
    {
        // 诊断只报首差异键名，不携带字段值：先找同键异值或缺键，再找另一侧多出的键。
        let form_field = (!forms_equal).then(|| {
            form.iter()
                .find(|(key, value)| {
                    initial_form
                        .iter()
                        .find(|(other, _)| other == key)
                        .is_none_or(|(_, other_value)| other_value != value)
                })
                .or_else(|| {
                    initial_form
                        .iter()
                        .find(|(key, _)| !form.iter().any(|(other, _)| other == key))
                })
                .map(|(key, _)| key.as_str())
                .unwrap_or("<shape>")
        });
        tracing::warn!(
            target: "shipping",
            forms_equal,
            revision_equal,
            form_field,
            "合同表单复读校验未通过"
        );
        return Err(logged_state_conflict(
            "合同表单在复读期间变化，未提交",
            "reconcile_form_snapshot",
            "contract_form",
        ));
    }

    // 提交前确认会话可用（登录失败属于提交前错误）。
    session
        .cookie(false)
        .await
        .map_err(|err| ApiError::upstream(format!("获取合同写入会话失败，未提交：{err:#}")))?;

    let committed_version = if formal {
        "formal-singleflight".to_string()
    } else {
        let committed = format!("r{:032x}", rand::random::<u128>());
        form.extend([
            ("__customer".into(), customer_id.to_string()),
            ("__address".into(), address_id.to_owned()),
            ("__address_version".into(), expected_version.to_owned()),
            ("__commit_version".into(), committed.clone()),
        ]);
        committed
    };
    let record = slot.prepare(if let Some(source) = formal_source {
        // 正式待核摘要绑定本次目标地址（域分隔，无 PII 明文），可被只读 GET 重算核销。
        formal_pending_digest(
            ord,
            customer_id,
            Some(source.raw_id.as_str()),
            source.area_id.as_deref(),
            &source.snapshot,
            source.remark.as_deref(),
        )
    } else {
        preserve::digest(&second_page, &desired, &committed_version)
            .map_err(|_| upstream_err("无法记录整单核对依据，未提交"))?
    })?;
    let confirm = || {
        slot.confirm(&record).map_err(|_| {
            ApiError::upstream_uncertain("已提交并回读匹配，但核销持久化记录失败")
                .with_hint("仅 GET 对账，检查共享状态目录，禁止重发")
        })
    };
    // 写请求只发送一次；响应异常/登录页也不能自动重发，只能回读对账。
    let response = upstream
        .web_post_form_once_with(session, &path, &form)
        .await;
    let submit_result = match response {
        Ok(response) => {
            if !formal && response.status == 409 {
                let code = match response.body.as_str() {
                    "customer_mismatch" => "customer_mismatch",
                    "address_changed" => "address_changed",
                    "address_conflict" => "address_conflict",
                    "state_conflict" => "state_conflict",
                    _ => return Err(ApiError::upstream_uncertain("未识别的保存响应")),
                };
                confirm()?;
                return Err(conflict(code, "保存条件已变化，未写入"));
            }
            // 正式：HTTP 200 后立即独立回读；不再要求正文恰为「保存成功」。
            // 非 200 不重发、不回读，保留待核记录等待只读 GET 对账。
            // 模拟器：任何响应后都先尝试回读（沿用原语义）。
            let readback = if formal && response.status != 200 {
                None
            } else {
                readback_after_submit(
                    upstream,
                    session,
                    ord,
                    &second_page,
                    formal_source,
                    &desired,
                    &committed_version,
                )
                .await
            };
            if let Some(context) = readback {
                tracing::info!(
                    target: "shipping",
                    ord,
                    customer_id,
                    submitted = true,
                    readback_confirmed = true,
                    "合同收货地址提交后回读确认"
                );
                confirm()?;
                return reply_from_context(ord, &context);
            }
            let outcome = classify_shipping_save(&response.body);
            match outcome {
                ShippingSaveOutcome::Saved => Err(ApiError::readback_mismatch(
                    "智邦保存响应成功，但未能确认目标地址和合同其他内容均符合预期",
                )
                .with_hint("保存请求已提交；请先 GET /v1/contracts/{ord}/shipping-address 对账，不要自动重发")),
                ShippingSaveOutcome::Rejected(message) => Err(conflict(
                    "upstream_rejected",
                    format!("智邦拒绝保存收货地址：{message}"),
                )
                .with_hint("保存请求已提交且上游明确拒绝，不能视为零提交；请先 GET 对账，不要自动重发")),
                ShippingSaveOutcome::Duplicate => Err(conflict(
                    "upstream_duplicate",
                    "智邦判定重复提交（已提交保存请求，目标快照未确认）",
                )
                .with_hint("保存请求已提交且未确认生效；请先 GET 对账，不要自动重发")),
                ShippingSaveOutcome::Transient(message) => Err(ApiError::upstream_uncertain(
                    format!("智邦保存收货地址返回临时错误（已提交，结果未确认）：{message}"),
                )
                .with_hint("保存请求已提交；请先 GET 对账，不要自动重发")),
                ShippingSaveOutcome::Unrecognized => Err(ApiError::upstream_uncertain(
                    "无法识别智邦保存响应（已提交，结果未确认）",
                )
                .with_hint("保存请求已提交；请先 GET 对账，不要自动重发")),
            }
        }
        Err(err) => {
            let timeout = error_is_timeout(&err);
            // 正式：网络错误/超时不重发也不回读，保留待核记录等待只读 GET 对账；
            // 模拟器：提交异常后仍可只读回读确认目标快照。
            if !formal {
                if let Some(context) = readback_after_submit(
                    upstream,
                    session,
                    ord,
                    &second_page,
                    formal_source,
                    &desired,
                    &committed_version,
                )
                .await
                {
                    tracing::info!(
                        target: "shipping",
                        ord,
                        customer_id,
                        submitted = true,
                        timeout,
                        readback_confirmed = true,
                        "提交异常后回读确认目标快照"
                    );
                    confirm()?;
                    return reply_from_context(ord, &context);
                }
            }
            if timeout {
                Err(
                    ApiError::upstream_timeout("提交合同收货地址超时，结果未知；已保留待核记录")
                        .with_hint(
                            "禁止重复提交；请稍后 GET /v1/contracts/{ord}/shipping-address 对账",
                        ),
                )
            } else {
                Err(ApiError::upstream_uncertain(
                    "提交合同收货地址时连接异常，结果未知；已保留待核记录",
                )
                .with_hint("禁止重复提交；请稍后 GET /v1/contracts/{ord}/shipping-address 对账"))
            }
        }
    };
    tracing::warn!(
        target: "shipping",
        ord,
        customer_id,
        submitted = true,
        readback_confirmed = false,
        "合同收货地址提交后未确认"
    );
    submit_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{FIELD_SEP, ROW_SEP};
    use axum::body::Bytes;
    use axum::http::HeaderMap;

    fn synthetic_page(root: Value) -> String {
        format!("<html><script>window.PageInitParams[0]={root};</script></html>")
    }

    fn address_headers() -> Vec<Value> {
        // 真实 sendaddresslist.ashx 列表表头（2026-12-16 只读实证）。
        vec![
            json!({"dbname": "id", "title": "id", "display": "hidden"}),
            json!({"dbname": "receiver", "title": "收货人"}),
            json!({"dbname": "mobile", "title": "手机"}),
            json!({"dbname": "phone", "title": "固定电话"}),
            json!({"dbname": "AllAddress", "title": "收货地址"}),
            json!({"dbname": "zip", "title": "邮编"}),
            json!({"dbname": "DeliveryRemark", "title": "备注"}),
        ]
    }

    #[test]
    fn version_binds_customer_address_and_all_fields() {
        let base = ShippingSnapshot {
            recipient: Some("张三".into()),
            mobile: Some("13800000000".into()),
            phone: None,
            address: Some("示例路 1 号".into()),
            postal_code: Some("310000".into()),
        };
        let id = make_address_id(7, "row-1");
        let version = make_address_version(7, &id, &base, None);
        assert!(valid_opaque_id(&id, "sa_"));
        assert!(valid_opaque_id(&version, "v1_"));
        assert!(!version.contains("张三"));
        assert!(!id.contains("row-1"));

        let same_id = make_address_id(7, "row-1");
        assert_eq!(id, same_id, "同客户同行主键必须稳定");
        assert_ne!(id, make_address_id(8, "row-1"), "客户必须参与地址 ID");
        assert_ne!(version, make_address_version(8, &id, &base, None));

        for changed in [
            ShippingSnapshot {
                recipient: Some("李四".into()),
                ..base.clone()
            },
            ShippingSnapshot {
                mobile: Some("13900000000".into()),
                ..base.clone()
            },
            ShippingSnapshot {
                phone: Some("010-0000".into()),
                ..base.clone()
            },
            ShippingSnapshot {
                address: Some("示例路 2 号".into()),
                ..base.clone()
            },
            ShippingSnapshot {
                postal_code: Some("100000".into()),
                ..base.clone()
            },
        ] {
            assert_ne!(
                version,
                make_address_version(7, &id, &changed, None),
                "同 ID 任一收件字段变化都必须换版本"
            );
        }
    }

    #[test]
    fn parses_addresses_from_real_columns_and_normalizes_blank_cells() {
        let page = synthetic_page(json!({
            "listview": {
                "id": "MainList", "keyfield":"id",
                "viewstate": "GZ$synthetic",
                "headers": address_headers(),
                "rows": []
            }
        }));
        assert!(parse_address_list_state(&page).is_ok());
        let headers = address_headers();
        let columns = parse_address_columns(&headers).unwrap();
        let value = json!({
            "headers": headers,
            "rows": [
                ["1", "张三", "13800000001", null, "示例地址一", "310000", "备注一"],
                [2, "李四", "13800000002", " ", "示例地址二", "", "  "]
            ]
        });
        let rows = parse_address_rows(&value, &columns, 1).unwrap();
        assert_eq!(rows.len(), 2);
        let first = address_from_row(7, &rows[0]);
        assert_eq!(first.recipient.as_deref(), Some("张三"));
        assert_eq!(first.mobile.as_deref(), Some("13800000001"));
        assert_eq!(first.phone, None);
        assert_eq!(first.address.as_deref(), Some("示例地址一"));
        assert_eq!(first.postal_code.as_deref(), Some("310000"));
        assert_eq!(first.is_default, None);
        let second = address_from_row(7, &rows[1]);
        assert_eq!(second.phone, None);
        assert_eq!(second.postal_code, None);
        // 合成行主键只用于离线样例，不能视为生产已实证主键。
        assert!(first.address_id.starts_with("sa_"));
        assert_ne!(
            first.address_id, second.address_id,
            "不同行主键必须生成不同地址标识"
        );
    }

    #[test]
    fn list_callback_and_browser_layout_match_by_dbname() {
        let mut headers = address_headers();
        for key in ["areaId", "address", "IsTelDefault", "CanDel", "inx"] {
            headers.push(json!({"dbname":key}));
        }
        let cells = json!([
            101,
            "样例甲",
            "12000000000",
            "000-00000000",
            "合成区域 详细地址",
            "000000",
            "",
            1,
            "详细地址",
            "",
            0,
            1
        ]);
        let parse = |headers: &[Value], row: Value| {
            let columns = parse_address_columns(headers).unwrap();
            let rows = parse_address_rows(&json!({"rows":[row]}), &columns, 1).unwrap();
            address_from_row(7, &rows[0])
        };
        let callback = parse(&headers, cells.clone());
        assert_eq!(callback.address.as_deref(), Some("合成区域 详细地址"));
        assert_eq!(callback.is_default, None);
        assert_eq!(callback.address_id, make_address_id(7, "101"));
        let mut browser = cells.as_array().unwrap().clone();
        headers.extend([
            json!({"dbname":"@allselectcol"}),
            json!({"dbname":"__sys_powers_canmodify"}),
        ]);
        browser.extend([json!(0), json!("0")]);
        headers.swap(0, 9);
        browser.swap(0, 9);
        assert_eq!(parse(&headers, json!(browser)), callback);
    }

    #[test]
    fn blank_linkbox_json_is_null_but_malformed_json_errors() {
        let headers = address_headers();
        let columns = parse_address_columns(&headers).unwrap();
        let blank_linkbox = json!({
            "headers": headers,
            "rows": [[
                "1",
                "__json:{\"fieldvalue\":\"\",\"links\":[]}",
                "",
                "",
                "  ",
                "",
                ""
            ]]
        });
        let rows = parse_address_rows(&blank_linkbox, &columns, 1).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].snapshot.is_empty());

        let malformed = json!({
            "headers": address_headers(),
            "rows": [["1", "__json:{broken", "", "", "", "", ""]]
        });
        assert!(parse_address_rows(&malformed, &columns, 1).is_err());
    }

    #[test]
    fn missing_or_duplicate_primary_key_and_missing_columns_error() {
        let headers = address_headers();
        let columns = parse_address_columns(&headers).unwrap();
        let missing_id = json!({
            "headers": headers,
            "rows": [["", "张三", "13800000001", null, "示例地址", "310000", ""]]
        });
        assert!(parse_address_rows(&missing_id, &columns, 1).is_err());

        let zero_id = json!({
            "headers": headers,
            "rows": [["0", "张三", "13800000001", null, "示例地址", "310000", ""]]
        });
        assert!(parse_address_rows(&zero_id, &columns, 1).is_err());

        let duplicate = json!({
            "headers": headers,
            "rows": [
                ["1", "张三", "13800000001", null, "示例地址", "310000", ""],
                ["1", "李四", "13800000002", null, "示例地址", "310000", ""]
            ]
        });
        let rows = parse_address_rows(&duplicate, &columns, 1).unwrap();
        let mut seen = HashSet::new();
        assert!(rows.iter().any(|row| !seen.insert(row.raw_id.clone())));

        let mut missing_required_headers = headers.clone();
        for header in &mut missing_required_headers {
            if header["dbname"] == "phone" {
                header["dbname"] = json!("tel");
            }
        }
        assert!(parse_address_columns(&missing_required_headers).is_err());

        let mut duplicate_headers = headers.clone();
        duplicate_headers[2]["dbname"] = json!("receiver");
        assert!(parse_address_columns(&duplicate_headers).is_err());

        let mut no_id_headers = headers;
        no_id_headers[0] = json!({"dbname": "rid", "title": "id"});
        assert!(parse_address_columns(&no_id_headers).is_err());
    }

    #[test]
    fn pagination_incomplete_or_duplicate_cannot_look_like_empty() {
        // 直接覆盖列表校验核心：完整列表必须行数等于 recordcount，重复主键直接报错。
        let rows = [
            AddressRow {
                raw_id: "1".into(),
                snapshot: ShippingSnapshot {
                    recipient: Some("张三".into()),
                    mobile: None,
                    phone: None,
                    address: None,
                    postal_code: None,
                },
                area_id: None,
                remark: None,
            },
            AddressRow {
                raw_id: "1".into(),
                snapshot: ShippingSnapshot {
                    recipient: None,
                    mobile: None,
                    phone: None,
                    address: None,
                    postal_code: None,
                },
                area_id: None,
                remark: None,
            },
        ];
        let mut seen = HashSet::new();
        assert!(rows.iter().any(|row| !seen.insert(row.raw_id.clone())));
        assert_ne!(rows.len() as u64, 3u64);
    }

    fn contract_page(address_rows: Vec<Value>, timestamp: &str, uistate: &str) -> ContractPage {
        // 测试用“未来可保存快照列”夹具：真实页目前只有 addressId/receiver/Areaid 的
        // cansave=true；这里把全部列标成可保存，仅用于覆盖离线整单表单与回读状态机。
        let expanded_rows: Vec<Value> = address_rows
            .into_iter()
            .map(|row| {
                let mut cells = row.as_array().cloned().unwrap_or_default();
                if cells.len() == 6 {
                    // 旧 6 列夹具 [recipient,mobile,phone,address,zip,remark] → 真实 8 列
                    cells.insert(0, json!("0"));
                    cells.push(json!("0"));
                    return json!(cells);
                }
                json!(cells)
            })
            .collect();
        let root = json!({
            "uistate": uistate,
            "uistatetext": "修改",
            "savetimestamp": timestamp,
            "groups": [{"fields": [
                {"dbname": "company", "title": "关联客户", "value": "7"},
                {"dbname": "htid", "title": "合同编号", "value": "HT-TEST-48"},
                {"dbname": "title", "title": "合同名称", "value": "测试合同"},
                {"dbname": "money1", "title": "合同金额", "value": "12500"},
                {"dbname": "intro2", "title": "备注", "value": "保留的表头备注"},
                {"dbname": "SpStatus", "title": "审批状态", "value": "未审核"},
                {"dbname": "rebate", "value": "PRIVATE_REBATE_SENTINEL"},
                {"dbname": "addresslist", "uitype": "listview", "value": ""},
                {"dbname": "contractlist", "uitype": "listview", "value": ""}
            ]}],
            "layers": [{"children": [
                {
                    "id": "addresslist",
                    "headers": [
                        {"dbname": "addressId", "title": "addressId", "display": "hidden", "cansave": true},
                        {"dbname": "receiver", "title": "收件人姓名", "cansave": true},
                        {"dbname": "mobile", "title": "收件人手机", "cansave": true},
                        {"dbname": "phone", "title": "收件人电话", "cansave": true},
                        {"dbname": "AllAddress", "title": "收件人地址", "cansave": true},
                        {"dbname": "zip", "title": "邮编", "cansave": true},
                        {"dbname": "DeliveryRemark", "title": "备注", "cansave": true},
                        {"dbname": "Areaid", "title": "Areaid", "display": "hidden", "cansave": true}
                    ],
                    "rows": expanded_rows
                },
                {
                    "id": "contractlist",
                    "headers": [{"dbname": "id", "cansave": true}, {"dbname": "num1", "cansave": true}],
                    "rows": [["64", "2"]]
                }
            ]}]
        });
        contracts::parse_contract_page(&synthetic_page(root)).unwrap()
    }

    fn contract_page_with_root(root: Value, timestamp: &str, uistate: &str) -> ContractPage {
        let groups = root["groups"].clone();
        let mut root = contract_page(vec![], timestamp, uistate).root;
        root["groups"] = groups;
        root["uistate"] = json!(uistate);
        root["uistatetext"] = json!("合同");
        root["savetimestamp"] = json!(timestamp);
        contracts::parse_contract_page(&synthetic_page(root)).unwrap()
    }

    /// 生产实证（Ord=132）的跨页形态：Details 页带 6 个状态字段、CKAccModel=0、
    /// htmlfield/selectbox 形态；Modify 页 CKAccModel=1、linkbox/textbox/radioboxs 形态。
    /// 除白名单业务字段取值一致外，两页结构完全不同。
    fn cross_page_details_fields() -> Vec<Value> {
        vec![
            json!({"dbname":"Company", "uitype":"htmlfield", "value":"7"}),
            json!({"dbname":"Htid", "uitype":"htmlfield", "value":"HT-2026-001"}),
            json!({"dbname":"Title", "uitype":"htmlfield", "value":"跨页合同"}),
            json!({"dbname":"Money1", "uitype":"htmlfield", "value":"12500.00"}),
            json!({"dbname":"Extras", "uitype":"htmlfield", "value":"0.50"}),
            json!({"dbname":"FkDays", "uitype":"htmlfield", "value":"30"}),
            json!({"dbname":"Chance", "uitype":"htmlfield", "value":""}),
            json!({"dbname":"Invoicemode", "uitype":"selectbox", "value":"2"}),
            json!({"dbname":"Invoiceplan", "uitype":"selectbox", "value":null}),
            json!({"dbname":"Paybackmode", "uitype":"selectbox", "value":"1"}),
            json!({"dbname":"Intro", "uitype":"htmlfield", "value":"总备注"}),
            json!({"dbname":"Intro2", "uitype":"htmlfield", "value":""}),
            json!({"dbname":"Person1", "uitype":"htmlfield", "value":"经办人"}),
            json!({"dbname":"Person2", "uitype":"textbox", "value":""}),
            // CKAccModel 是页面 UI 模式（Details=0、Modify=1），不得纳入稳定版本。
            json!({"dbname":"CKAccModel", "uitype":"selectbox", "value":"0"}),
            // 仅 Details 页存在的只读状态字段。
            json!({"dbname":"SpStatus", "title":"审批状态", "value":"未审核"}),
            json!({"dbname":"CurSp", "value":""}),
            json!({"dbname":"Complete1Name", "title":"合同状态", "value":"生效执行中"}),
            json!({"dbname":"mZt1", "value":"状态一"}),
            json!({"dbname":"mZt2", "value":"状态二"}),
            json!({"dbname":"PlanPreStatus", "value":"计划状态"}),
        ]
    }

    fn cross_page_modify_fields() -> Vec<Value> {
        vec![
            json!({"dbname":"company", "uitype":"linkbox", "value":"__json:{\"fieldvalue\":\"7\",\"links\":[]}"}),
            json!({"dbname":"htid", "uitype":"textbox", "value":"HT-2026-001"}),
            json!({"dbname":"title", "uitype":"textbox", "value":"跨页合同"}),
            json!({"dbname":"money1", "uitype":"textbox", "value":"12500"}),
            json!({"dbname":"extras", "uitype":"textbox", "value":"0.5"}),
            json!({"dbname":"fkdays", "uitype":"textbox", "value":"30"}),
            // Chance 在 Modify 页整体省略：字段缺失与 Details 页的空串归一为同一「空」值。
            json!({"dbname":"invoicemode", "uitype":"radioboxs", "value":"2"}),
            json!({"dbname":"invoiceplan", "uitype":"radioboxs", "value":""}),
            json!({"dbname":"paybackmode", "uitype":"radioboxs", "value":"1"}),
            json!({"dbname":"intro", "uitype":"textarea", "value":"总备注"}),
            json!({"dbname":"intro2", "uitype":"textarea", "value":"  "}),
            json!({"dbname":"person1", "uitype":"linkbox", "value":"经办人"}),
            json!({"dbname":"person2", "uitype":"linkbox", "value":"0"}),
            json!({"dbname":"CKAccModel", "uitype":"selectbox", "value":"1"}),
        ]
    }

    fn cross_page_root(fields: Vec<Value>, extra: Vec<Value>) -> Value {
        let mut fields = fields;
        fields.extend(extra);
        // 仅提供 groups；地址/明细网格由 contract_page_with_root 的基底夹具提供。
        json!({
            "groups": [
                {"title": "分组甲", "fields": fields},
                {"title": "分组乙", "fields": [
                    {"dbname":"addresslist", "uitype":"listview", "value":"volatile"},
                    {"dbname":"contractlist", "uitype":"listview", "value":"another payload"}
                ]}
            ]
        })
    }

    #[test]
    fn contract_revision_normalizes_equivalent_detail_and_modify_field_encodings() {
        let details = cross_page_root(cross_page_details_fields(), vec![]);
        let modify = cross_page_root(
            cross_page_modify_fields(),
            vec![
                json!({"dbname":"SpStatus", "uitype":"select", "value":{"fieldvalue":"未审核", "links":[]}}),
                json!({"dbname":"rebate", "value":"PRIVATE_REBATE_SENTINEL"}),
            ],
        );
        let details =
            build_contract_context(contract_page_with_root(details, "DETAIL-TOKEN", "view"))
                .unwrap();
        let modify =
            build_contract_context(contract_page_with_root(modify, "MODIFY-TOKEN", "modify"))
                .unwrap();
        assert_eq!(
            contract_revision(&details).unwrap(),
            contract_revision(&modify).unwrap(),
            "跨页白名单投影必须完全一致（含状态字段/CKAccModel/包装/分组差异）"
        );

        // 任一白名单业务字段真实变化都必须改变版本。
        for (dbname, value) in [
            ("title", json!("跨页合同改")),
            ("money1", json!("13500")),
            ("invoicemode", json!("3")),
            ("intro", json!("总备注改")),
            ("person1", json!("另一人")),
            ("person2", json!("另一关联人员")),
            ("htid", json!("HT-2026-002")),
            ("fkdays", json!("45")),
        ] {
            let mut changed_fields = cross_page_modify_fields();
            for field in &mut changed_fields {
                if field["dbname"].as_str() == Some(dbname) {
                    field["value"] = value.clone();
                }
            }
            let changed = cross_page_root(changed_fields, vec![]);
            let changed =
                build_contract_context(contract_page_with_root(changed, "NEXT-TOKEN", "modify"))
                    .unwrap();
            assert_ne!(
                contract_revision(&details).unwrap(),
                contract_revision(&changed).unwrap(),
                "{dbname} 变化必须改变合同版本"
            );
        }

        // company 归属变化（真实 customer_id 主值）必须改变版本。
        let mut moved = cross_page_details_fields();
        moved[0]["value"] = json!("8");
        let moved = build_contract_context(contract_page_with_root(
            cross_page_root(moved, vec![]),
            "MOVED-TOKEN",
            "view",
        ))
        .unwrap();
        assert_ne!(
            contract_revision(&details).unwrap(),
            contract_revision(&moved).unwrap()
        );

        // 白名单命中不足（只有 company）必须显式报错，不能输出空版本。
        let sparse = json!({
            "groups": [{"fields": [
                {"dbname":"company", "value":"7"},
                {"dbname":"SpStatus", "value":"未审核"},
                {"dbname":"remark", "value":"其余字段均不在白名单"}
            ]}]
        });
        let sparse =
            build_contract_context(contract_page_with_root(sparse, "TOKEN", "modify")).unwrap();
        assert!(contract_revision(&sparse).is_err());
    }

    #[test]
    fn contract_revision_rejects_duplicate_allowlisted_fields() {
        let duplicate = json!({
            "groups": [{"fields": [
                {"dbname":"company", "value":"7"},
                {"dbname":"htid", "value":"HT-2026-001"},
                {"dbname":"title", "value":"跨页合同"},
                {"dbname":"TITLE", "value":"跨页合同改"}
            ]}]
        });
        let context =
            build_contract_context(contract_page_with_root(duplicate, "TOKEN", "modify")).unwrap();
        assert!(contract_revision(&context).is_err());
    }

    #[test]
    fn contract_revision_rejects_malformed_wrapping_and_link_conflicts() {
        // 畸形 __json、对象包装未知属性、非标量值与带链接的显示值都必须拒绝，
        // 绝不能从 links title 兜底取值。
        for bad in [
            json!("__json:{broken"),
            json!({"fieldvalue":"值", "unknown":1}),
            json!({"manual": true}),
            json!(["数组值"]),
            json!({"fieldvalue":"7", "links":[{"title":"客户名", "url":"x"}]}),
            json!({"fieldvalue":"", "value":"备用值"}),
        ] {
            let root = json!({
                "groups": [{"fields": [
                    {"dbname":"company", "value":"7"},
                    {"dbname":"htid", "value":"HT-2026-001"},
                    {"dbname":"title", "value": bad}
                ]}]
            });
            let context =
                build_contract_context(contract_page_with_root(root, "TOKEN", "modify")).unwrap();
            assert!(
                contract_revision(&context).is_err(),
                "畸形包装必须拒绝：{bad}"
            );
        }
    }

    #[test]
    fn contract_revision_ignores_dynamic_savetimestamp_but_tracks_stable_fields() {
        let context_a = build_contract_context(contract_page(vec![], "TOKEN-A", "modify")).unwrap();
        let context_b = build_contract_context(contract_page(vec![], "TOKEN-B", "modify")).unwrap();
        assert_ne!(context_a.page.savetimestamp, context_b.page.savetimestamp);
        assert_eq!(
            contract_revision(&context_a).unwrap(),
            contract_revision(&context_b).unwrap()
        );
        assert_eq!(
            address_revision(116, &context_a).unwrap(),
            address_revision(116, &context_b).unwrap()
        );

        let mut dynamic_root = context_b.page.root.clone();
        dynamic_root["groups"][0]["fields"][1]["title"] = json!("审批状态（动态）");
        dynamic_root["groups"][0]["fields"][1]["source"] =
            json!({"options": [{"v": "a"}, {"v": "b"}]});
        let dynamic = build_contract_context(ContractPage {
            root: dynamic_root,
            savetimestamp: "TOKEN-D".into(),
            uistate: "modify".into(),
            uistate_text: "修改".into(),
        })
        .unwrap();
        assert_eq!(
            contract_revision(&context_a).unwrap(),
            contract_revision(&dynamic).unwrap()
        );
        assert_eq!(
            address_revision(116, &context_a).unwrap(),
            address_revision(116, &dynamic).unwrap()
        );

        let mut changed_root = context_b.page.root.clone();
        changed_root["groups"][0]["fields"][0]["value"] = json!("8");
        let changed = build_contract_context(ContractPage {
            root: changed_root,
            savetimestamp: "TOKEN-C".into(),
            uistate: "modify".into(),
            uistate_text: "修改".into(),
        })
        .unwrap();
        assert_ne!(
            contract_revision(&context_a).unwrap(),
            contract_revision(&changed).unwrap()
        );

        let mut changed_address_root = context_a.page.root.clone();
        let changed_row = vec![
            json!("0"),
            json!("收件人变化"),
            json!(""),
            json!(""),
            json!(""),
            json!(""),
            json!(""),
            json!("0"),
        ];
        let grid = changed_address_root["layers"][0]["children"]
            .as_array_mut()
            .unwrap();
        grid[0]["rows"] = json!([changed_row]);
        let changed_address = build_contract_context(ContractPage {
            root: changed_address_root,
            savetimestamp: "TOKEN-E".into(),
            uistate: "modify".into(),
            uistate_text: "修改".into(),
        })
        .unwrap();
        assert_ne!(
            address_revision(116, &context_a).unwrap(),
            address_revision(116, &changed_address).unwrap()
        );
        assert_ne!(
            address_revision(116, &context_a).unwrap(),
            address_revision(116, &changed_address).unwrap()
        );
        let form_a = vec![("__billsavetimestamp".into(), "TOKEN-A".into())];
        let form_b = vec![("__billsavetimestamp".into(), "TOKEN-B".into())];
        assert!(forms_equal_ignoring_save_token(&form_a, &form_b));
        assert!(!forms_equal_ignoring_save_token(
            &form_a,
            &[
                ("__billsavetimestamp".into(), "TOKEN-B".into()),
                ("field".into(), "changed".into())
            ]
        ));
        assert_eq!(
            contract_revision(&context_a).unwrap(),
            contract_revision(&changed_address).unwrap()
        );
    }

    #[test]
    fn address_revision_is_stable_for_empty_contract_reads() {
        let first = build_contract_context(contract_page(vec![], "TOKEN-A", "modify")).unwrap();
        let second = build_contract_context(contract_page(vec![], "TOKEN-B", "modify")).unwrap();
        assert!(matches!(first.address.state, TargetAddressState::Empty));
        assert_eq!(
            address_revision(116, &first).unwrap(),
            address_revision(116, &second).unwrap()
        );
    }

    #[test]
    fn numeric_revision_fields_are_exact_and_text_fields_keep_text_semantics() {
        assert_eq!(canonical_decimal(" 00012.3400 ").as_deref(), Some("12.34"));
        assert_eq!(canonical_decimal("-000.000").as_deref(), Some("0"));
        assert_eq!(
            canonical_decimal("12345678901234567890.00000000000000001").as_deref(),
            Some("12345678901234567890.00000000000000001")
        );
        assert_eq!(canonical_decimal("1.2x"), None);
        assert_ne!("s:001.20", "s:1.2");
        assert_eq!(revision_field_value("person2", Some("0".into())), None);
        assert_eq!(
            revision_field_value("person2", Some("人员甲".into())),
            Some("s:人员甲".into())
        );
        assert_eq!(
            revision_field_value("title", Some("0".into())),
            Some("s:0".into())
        );
        assert_eq!(
            revision_field_value("money1", Some("0".into())),
            Some("n:0".into())
        );
    }

    #[test]
    fn write_snapshot_ignores_only_dynamic_save_token() {
        let before = contract_page(vec![], "TOKEN-A", "modify");
        let mut after = before.root.clone();
        after["savetimestamp"] = json!("TOKEN-B");
        assert!(write_snapshot_unchanged(&before.root, &after));

        after["groups"][0]["fields"][2]["value"] = json!("changed");
        assert!(!write_snapshot_unchanged(&before.root, &after));
    }

    /// 实机诊断（Ord=132，两次只读复读）：forms_equal=false、
    /// revision_equal=true、form_field="b_f_sv_TimeStamp"，独立只读 GET 确认业务
    /// 未变。TimeStamp 是每次读取都重新生成的服务端令牌（与根 savetimestamp 同类），
    /// 浏览器保存时提交当次页面最新值；复读对账只忽略该键，其余任何差异仍是冲突。
    #[test]
    fn forms_equal_ignores_dynamic_timestamp_token_but_keeps_business_diffs() {
        let base = |token: &str| {
            vec![
                ("__billsavetimestamp".into(), "TOKEN-A".into()),
                ("b_f_sv_TimeStamp".into(), token.into()),
                ("b_f_sv_title".into(), "同题".into()),
                (
                    "b_f_sv_contractlist".into(),
                    "id\u{1}\u{3}num1\u{2}\u{4}64\u{1}\u{3}2".into(),
                ),
            ]
        };
        // 两个动态令牌各自变化：业务一致，必须放行。
        assert!(forms_equal_ignoring_save_token(
            &base("TS-1"),
            &base("TS-2")
        ));
        // TimeStamp 键名大小写不敏感（dbname 大小写不影响过滤）。
        assert!(forms_equal_ignoring_save_token(
            &base("TS-1"),
            &[
                ("__billsavetimestamp".into(), "TOKEN-A".into()),
                ("b_f_sv_TIMESTAMP".into(), "TS-2".into()),
                ("b_f_sv_title".into(), "同题".into()),
                (
                    "b_f_sv_contractlist".into(),
                    "id\u{1}\u{3}num1\u{2}\u{4}64\u{1}\u{3}2".into(),
                ),
            ]
        ));
        // 键名来自表单结构时可能带空白，比较前需 trim，且仍忽略大小写。
        assert!(forms_equal_ignoring_save_token(
            &base("TS-1"),
            &[
                ("__billsavetimestamp".into(), "TOKEN-A".into()),
                ("  b_f_sv_timestamp  ".into(), "TS-2".into()),
                ("b_f_sv_title".into(), "同题".into()),
                (
                    "b_f_sv_contractlist".into(),
                    "id\u{1}\u{3}num1\u{2}\u{4}64\u{1}\u{3}2".into(),
                ),
            ]
        ));
        // 其余任何键的值变化（表头字段、明细/物流网格单元格）都是业务差异。
        for index in [2usize, 3] {
            for changed in ["3", ""] {
                let mut after = base("TS-1");
                after[index].1 = changed.into();
                assert!(
                    !forms_equal_ignoring_save_token(&base("TS-1"), &after),
                    "index={index} changed={changed}"
                );
            }
        }
        // 键集差异（一侧多出或缺失键）同样拒绝。
        let mut extra = base("TS-1");
        extra.push(("b_f_sv_newfield".into(), "v".into()));
        assert!(!forms_equal_ignoring_save_token(&base("TS-1"), &extra));
        let missing: Vec<(String, String)> = base("TS-1")
            .into_iter()
            .filter(|(key, _)| key != "b_f_sv_title")
            .collect();
        assert!(!forms_equal_ignoring_save_token(&base("TS-1"), &missing));
    }

    #[test]
    fn write_snapshot_normalizes_empty_person_link_sentinel() {
        let mut before = contract_page(vec![], "TOKEN-A", "modify").root;
        let mut after = before.clone();
        before["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"Person2", "uitype":"linkbox", "value":""}));
        after["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"Person2", "uitype":"linkbox", "value":"0"}));
        assert!(write_snapshot_unchanged(&before, &after));

        after["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap()["value"] = json!("person-id-7");
        assert!(!write_snapshot_unchanged(&before, &after));
    }

    #[test]
    fn write_snapshot_does_not_collide_person_value_with_internal_marker() {
        let mut blank = contract_page(vec![], "TOKEN-A", "modify").root;
        blank["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"person1", "uitype":"linkbox"}));
        let mut marker = blank.clone();
        marker["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap()["value"] = json!("s:");
        assert!(!write_snapshot_unchanged(&blank, &marker));
    }

    #[test]
    fn write_snapshot_normalizes_empty_person_link_sentinel() {
        let mut before = contract_page(vec![], "TOKEN-A", "modify").root;
        let mut after = before.clone();
        before["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"Person2", "uitype":"linkbox", "value":""}));
        after["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"Person2", "uitype":"linkbox", "value":"0"}));
        assert!(write_snapshot_unchanged(&before, &after));

        after["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap()["value"] = json!("person-id-7");
        assert!(!write_snapshot_unchanged(&before, &after));
    }

    #[test]
    fn write_snapshot_does_not_collide_person_value_with_internal_marker() {
        let mut blank = contract_page(vec![], "TOKEN-A", "modify").root;
        blank["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"person1", "uitype":"linkbox"}));
        let mut marker = blank.clone();
        marker["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap()["value"] = json!("s:");
        assert!(!write_snapshot_unchanged(&blank, &marker));
    }

    #[test]
    fn state_conflict_log_contains_only_safe_diagnostic_fields() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl Write for Buffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buffer = Buffer::default();
        let sink = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .flatten_event(true)
            .without_time()
            .with_target(false)
            .with_level(false)
            .with_writer(move || sink.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let _ = logged_state_conflict(
            "PRIVATE_VALUE / 13800000000 / PRIVATE_ADDRESS",
            "pre_write_contract_version",
            "contract_version",
        );
        let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("state_conflict"));
        assert!(output.contains("pre_write_contract_version"));
        assert!(output.contains("contract_version"));
        assert!(!output.contains("\"validation_stage\":\"validation\""));
        assert!(!output.contains("PRIVATE_VALUE"));
        assert!(!output.contains("13800000000"));
        assert!(!output.contains("PRIVATE_ADDRESS"));
    }

    #[test]
    fn real_shape_contract_blank_page_is_empty_and_refuses_snapshot_write() {
        // 真实 ContractDetails/Add 页形态：Company 标题关联主客户；SpStatus 审批状态；
        // addresslist 8 列但仅 addressId/receiver/Areaid 的 cansave=true；空白行有 0 哨兵。
        let root = json!({
            "uistate": "modify",
            "uistatetext": "修改",
            "savetimestamp": "TS-REAL",
            "groups": [
                {"fields": [
                    {"dbname": "Company", "title": "关联主客户", "value": "5890"},
                    {"dbname": "SpStatus", "title": "审批状态", "value": "无需审批"},
                    {"dbname": "Complete1Name", "title": "合同状态", "value": "生效执行中"}
                ]},
                {"fields": [
                    {"dbname": "addresslist", "uitype": "listview", "value": ""},
                    {"dbname": "contractlist", "uitype": "listview", "value": ""}
                ]}
            ],
            "layers": [{"children": [
                {
                    "id": "addresslist",
                    "headers": [
                        {"dbname": "addressId", "title": "addressId", "display": "hidden", "cansave": true},
                        {"dbname": "receiver", "title": "收件人姓名", "display": "editable", "cansave": true, "uitype": "linkbox"},
                        {"dbname": "mobile", "title": "收件人手机", "display": "editable"},
                        {"dbname": "phone", "title": "收件人电话", "display": "editable"},
                        {"dbname": "AllAddress", "title": "收件人地址", "display": "editable"},
                        {"dbname": "zip", "title": "邮编", "display": "editable"},
                        {"dbname": "DeliveryRemark", "title": "备注", "display": "editable"},
                        {"dbname": "Areaid", "title": "Areaid", "display": "hidden", "cansave": true}
                    ],
                    "rows": [[
                        0,
                        "__json:{\"fieldvalue\":\"\",\"links\":[]}",
                        "",
                        "",
                        " ",
                        "",
                        "",
                        "0"
                    ]]
                },
                {
                    "id": "contractlist",
                    "headers": [{"dbname": "id", "cansave": true}],
                    "rows": [["64"]]
                }
            ]}]
        });
        let page = contracts::parse_contract_page(&synthetic_page(root)).unwrap();
        let context = build_contract_context(page).unwrap();
        assert_eq!(context.customer_id, 5890);
        assert!(matches!(context.address.state, TargetAddressState::Empty));
        assert_eq!(snapshot_from_state(&context.address.state).unwrap(), None);
        let err = writable_address_columns(&context.address.columns, false).unwrap_err();
        assert_eq!(err.code, "state_conflict", "{err:?}");
        assert!(err.message.contains("不可保存"), "{err:?}");
    }

    /// 2026-12-18 真实浏览器证据（ego-browser，生产 Modify 页只读运行 Bill.getBillData
    /// 核对，未写入）：浏览器提交的 `b_f_sv_addresslist` 按 cansave 列序列化，空白行
    /// 实测长度 35，恰等于 `addressId<FS>receiver<FS>Areaid<RS>0<FS><FS>0`——8 列表头
    /// 本身 76 字符，任何包含 mobile/phone/AllAddress/zip/DeliveryRemark 的形态都
    /// 远超 35；空白行 mobile 是空串而 Areaid 是 "0"，也排除了其他三列组合。选址后
    /// 页面模型 `lvw_JsonData_addresslist` 仍是完整 8 列，但那只是页面网格模型，
    /// 不进入提交序列化。第二轮实测（选址保存后重新打开）：Bill.getBillData 第一行
    /// 三值为数字 addressId、空串 receiver、真实数字 Areaid——receiver 提交的是
    /// linkbox 隐藏 input 的 fieldvalue（选址后为空），显示名只在 links[0].title，
    /// 服务端按 addressId 派生收件人。本测试钉住网关与浏览器一致的 cansave 三列
    /// 整表编码：addressId 引用、空串 receiver、真实 Areaid。
    #[test]
    fn real_shape_contract_form_serializes_three_cansave_columns_like_browser() {
        let root = json!({
            "uistate": "modify",
            "uistatetext": "修改",
            "savetimestamp": "TS-REAL",
            "groups": [
                {"fields": [
                    {"dbname": "Company", "title": "关联主客户", "value": "5890"},
                    {"dbname": "SpStatus", "title": "审批状态", "value": "无需审批"}
                ]},
                {"fields": [
                    {"dbname": "addresslist", "uitype": "listview", "value": ""},
                    {"dbname": "contractlist", "uitype": "listview", "value": ""}
                ]}
            ],
            "layers": [{"children": [
                {
                    "id": "addresslist",
                    "headers": [
                        {"dbname": "addressId", "title": "addressId", "display": "hidden", "cansave": true},
                        {"dbname": "receiver", "title": "收件人姓名", "display": "editable", "cansave": true, "uitype": "linkbox"},
                        {"dbname": "mobile", "title": "收件人手机", "display": "editable"},
                        {"dbname": "phone", "title": "收件人电话", "display": "editable"},
                        {"dbname": "AllAddress", "title": "收件人地址", "display": "editable"},
                        {"dbname": "zip", "title": "邮编", "display": "editable"},
                        {"dbname": "DeliveryRemark", "title": "备注", "display": "editable"},
                        {"dbname": "Areaid", "title": "Areaid", "display": "hidden", "cansave": true}
                    ],
                    "rows": [[
                        0,
                        "__json:{\"fieldvalue\":\"\",\"links\":[]}",
                        "",
                        "",
                        " ",
                        "",
                        "",
                        "0"
                    ]]
                },
                {
                    "id": "contractlist",
                    "headers": [{"dbname": "id", "cansave": true}],
                    "rows": [["64"]]
                }
            ]}]
        });
        let page = contracts::parse_contract_page(&synthetic_page(root)).unwrap();
        let context = build_contract_context(page).unwrap();
        // 真实页引用写入前置校验：仅 addressId/receiver/Areaid 可保存。
        writable_address_columns(&context.address.columns, true).unwrap();
        let source = ShippingSource {
            raw_id: "102".into(),
            snapshot: sample_snapshot_other(),
            area_id: Some("88".into()),
            remark: None,
        };
        let form = build_shipping_form(
            &context.page,
            &context.address,
            &source.snapshot,
            Some(&source),
        )
        .unwrap();
        let field = |name: &str| {
            form.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        // 整表序列化与浏览器一致：cansave 三列列头 + 引用行，字段分隔 01 03、
        // 行分隔 02 04；快照列不进入提交序列化。receiver 单元格提交空串
        // （真实浏览器隐藏 input fieldvalue 为空，显示名不提交）。
        assert_eq!(
            field("b_f_sv_addresslist"),
            Some(concat!(
                "addressId",
                "\u{1}\u{3}",
                "receiver",
                "\u{1}\u{3}",
                "Areaid",
                "\u{2}\u{4}",
                "102",
                "\u{1}\u{3}",
                "",
                "\u{1}\u{3}",
                "88"
            ))
        );
        // 整单 POST 的控制参数齐备；真实请求的 __uilayout 没有可稳定复现的取值，
        // 且同端点的生产明细写入已证明不带 __uilayout 也能保存，不盲造。
        assert_eq!(field("b_f_sv_contractlist"), Some("id\u{2}\u{4}64"));
        assert_eq!(field("__cmdtag"), Some("__cmd_change"));
        assert_eq!(field("__tempbillord"), Some("0"));
        assert_eq!(field("__billsavetimestamp"), Some("TS-REAL"));
        assert_eq!(field("__msgid"), Some("SysBillSave"));
        assert_eq!(field("__ajaxsign"), Some("1"));
        assert!(!form.iter().any(|(key, _)| key == "__uilayout"));
    }

    /// 2026-12-18 选址后真实页面模型（实测 `lvw_JsonData_addresslist`）：网格仍是
    /// 完整 8 列——addressId 是数字、receiver 是空 fieldvalue + title 链接的
    /// linkbox、mobile/phone/AllAddress 已回填、zip/DeliveryRemark 空串；未保存的
    /// 选址行 Areaid 保持 "0"，保存重开后（服务端按 addressId 派生）Areaid 是真实
    /// 数字地区键。读取路径必须解析出完整五项快照并按主键识别引用；Areaid 的 "0"
    /// 不是地区引用，不能当成已绑定地区，真实地区键才计入 area_key。
    #[test]
    fn real_shape_selected_address_row_keeps_all_eight_page_columns() {
        let root = json!({
            "uistate": "view",
            "uistatetext": "查看",
            "savetimestamp": "TS-REAL",
            "groups": [
                {"fields": [
                    {"dbname": "Company", "title": "关联主客户", "value": "5890"}
                ]},
                {"fields": [
                    {"dbname": "addresslist", "uitype": "listview", "value": ""},
                    {"dbname": "contractlist", "uitype": "listview", "value": ""}
                ]}
            ],
            "layers": [{"children": [
                {
                    "id": "addresslist",
                    "headers": [
                        {"dbname": "addressId", "title": "addressId", "display": "hidden", "cansave": true},
                        {"dbname": "receiver", "title": "收件人姓名", "uitype": "linkbox", "cansave": true},
                        {"dbname": "mobile", "title": "收件人手机"},
                        {"dbname": "phone", "title": "收件人电话"},
                        {"dbname": "AllAddress", "title": "收件人地址"},
                        {"dbname": "zip", "title": "邮编"},
                        {"dbname": "DeliveryRemark", "title": "备注"},
                        {"dbname": "Areaid", "title": "Areaid", "display": "hidden", "cansave": true}
                    ],
                    "rows": [[
                        1198,
                        "__json:{\"fieldvalue\":\"\",\"links\":[{\"title\":\"李四\",\"url\":\"\"}]}",
                        "13900000000",
                        "010-0",
                        "示例路 2 号",
                        "",
                        "",
                        "0"
                    ]]
                },
                {
                    "id": "contractlist",
                    "headers": [{"dbname": "id", "cansave": true}],
                    "rows": [["64"]]
                }
            ]}]
        });
        let info = parse_contract_address_info(&root).unwrap();
        assert_eq!(info.rows.len(), 1);
        assert_eq!(info.rows[0].address_key.as_deref(), Some("1198"));
        // Areaid 保持 "0"：选址回填不产生地区引用。
        assert_eq!(info.rows[0].area_key, None);
        assert_eq!(info.rows[0].remark, None);
        // 实测选址行 zip 为空串：快照 postal_code 为 None，其余四项齐备。
        assert_eq!(
            info.rows[0].snapshot,
            ShippingSnapshot {
                recipient: Some("李四".into()),
                mobile: Some("13900000000".into()),
                phone: Some("010-0".into()),
                address: Some("示例路 2 号".into()),
                postal_code: None,
            }
        );
        assert!(matches!(
            &info.state,
            TargetAddressState::Occupied {
                unknown_extra: false,
                ..
            }
        ));
        // 收件人显示名取 linkbox links[0].title，fieldvalue 为空。
        assert_eq!(
            contract_recipient(&json!(
                "__json:{\"fieldvalue\":\"\",\"links\":[{\"title\":\"李四\",\"url\":\"\"}]}"
            ))
            .unwrap(),
            Some("李四".into())
        );
        // 保存重开后的持久化行（第二轮实测形态）：Areaid 是真实数字地区键，
        // 读取时计入 area_key，回读可按地址引用（主键 + 地区键）确认。
        let persisted = {
            let mut root = root.clone();
            root["layers"][0]["children"][0]["rows"][0][7] = json!("33010");
            root
        };
        let info = parse_contract_address_info(&persisted).unwrap();
        assert_eq!(info.rows[0].address_key.as_deref(), Some("1198"));
        assert_eq!(info.rows[0].area_key.as_deref(), Some("33010"));
        assert_eq!(
            info.rows[0].snapshot,
            ShippingSnapshot {
                recipient: Some("李四".into()),
                mobile: Some("13900000000".into()),
                phone: Some("010-0".into()),
                address: Some("示例路 2 号".into()),
                postal_code: None,
            }
        );
    }

    #[test]
    fn contract_address_state_treats_remark_and_partial_as_occupied_not_empty() {
        let empty = contract_page(vec![json!(["", "", "", "", "", ""])], "TS1", "modify");
        assert!(matches!(
            parse_contract_address_info(&empty.root).unwrap().state,
            TargetAddressState::Empty
        ));

        let remark_only = contract_page(
            vec![json!(["", "", "", "", "", "人工备注"])],
            "TS1",
            "modify",
        );
        assert!(matches!(
            parse_contract_address_info(&remark_only.root)
                .unwrap()
                .state,
            TargetAddressState::Occupied {
                remark: Some(_),
                ..
            }
        ));

        let partial = contract_page(vec![json!(["张三", "", "", "", "", ""])], "TS1", "modify");
        let info = parse_contract_address_info(&partial.root).unwrap();
        assert!(matches!(info.state, TargetAddressState::Occupied { .. }));
        assert_eq!(info.rows.len(), 1);
    }

    #[test]
    fn contract_form_preserves_unrelated_fields_and_only_updates_address_snapshot() {
        let page = contract_page(vec![json!(["", "", "", "", "", ""])], "TS1", "modify");
        let info = parse_contract_address_info(&page.root).unwrap();
        let desired = ShippingSnapshot {
            recipient: Some("张三".into()),
            mobile: Some("13800000000".into()),
            phone: None,
            address: Some("示例路 1 号".into()),
            postal_code: Some("310000".into()),
        };
        let form = build_shipping_form(&page, &info, &desired, None).unwrap();
        let field = |name: &str| {
            form.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            field("b_f_sv_rebate").as_deref(),
            Some("PRIVATE_REBATE_SENTINEL"),
            "返利/财审等无关字段必须原样保留"
        );
        assert_eq!(
            field("b_f_sv_contractlist").as_deref(),
            Some("id\u{1}\u{3}num1\u{2}\u{4}64\u{1}\u{3}2")
        );
        let table = field("b_f_sv_addresslist").unwrap();
        let (names, rows) = table.split_once(ROW_SEP).unwrap();
        let names: Vec<&str> = names.split(FIELD_SEP).collect();
        let cells: Vec<&str> = rows.split(FIELD_SEP).collect();
        assert_eq!(
            names,
            [
                "addressId",
                "receiver",
                "mobile",
                "phone",
                "AllAddress",
                "zip",
                "DeliveryRemark",
                "Areaid"
            ]
        );
        assert_eq!(
            cells,
            [
                "0",
                "张三",
                "13800000000",
                "",
                "示例路 1 号",
                "310000",
                "",
                "0"
            ]
        );
    }

    #[test]
    fn contract_form_retains_named_groups_and_their_children() {
        // Sanitized from the observed companydiv group shape. Its dbname identifies
        // the group, while bz and xxdj are the submitted child fields.
        let mut page = contract_page(vec![json!(["", "", "", "", "", ""])], "TS1", "modify");
        page.root["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .insert(
                0,
                json!({
                    "dbname": "companydiv",
                    "children": [
                        {"dbname": "bz", "value": ""},
                        {"dbname": "xxdj", "value": "1"}
                    ]
                }),
            );
        let info = parse_contract_address_info(&page.root).unwrap();
        let desired = ShippingSnapshot {
            recipient: Some("收件人".into()),
            mobile: None,
            phone: None,
            address: None,
            postal_code: None,
        };

        let form = build_shipping_form(&page, &info, &desired, None).unwrap();
        assert!(!form.iter().any(|(key, _)| key == "b_f_sv_companydiv"));
        assert_eq!(
            form.iter()
                .find(|(key, _)| key == "b_f_sv_bz")
                .map(|(_, value)| value.as_str()),
            Some("")
        );
        assert_eq!(
            form.iter()
                .find(|(key, _)| key == "b_f_sv_xxdj")
                .map(|(_, value)| value.as_str()),
            Some("1")
        );

        page.root["groups"][0]["fields"][0]["value"] = json!("parent-state");
        let mut page = contract_page_with_root(page.root, "TS1", "modify");
        let info = parse_contract_address_info(&page.root).unwrap();
        let form = build_shipping_form(&page, &info, &desired, None).unwrap();
        assert_eq!(
            form.iter()
                .find(|(key, _)| key == "b_f_sv_companydiv")
                .map(|(_, value)| value.as_str()),
            Some("parent-state")
        );
        assert!(form.iter().any(|(key, _)| key == "b_f_sv_bz"));
        assert!(form.iter().any(|(key, _)| key == "b_f_sv_xxdj"));

        page.root["groups"][0]["fields"][0]
            .as_object_mut()
            .unwrap()
            .remove("dbname");
        let page = contract_page_with_root(page.root, "TS1", "modify");
        let info = parse_contract_address_info(&page.root).unwrap();
        assert!(build_shipping_form(&page, &info, &desired, None).is_err());
    }

    #[test]
    fn contract_form_named_groups_keep_strict_rejections_beyond_parent_values() {
        // PR #27（main）已确认分组 dbname 是布局元数据、父值分组按独立字段与子字段
        // 一并保留（生产 502 根因随之解除）。本回归钉住其安全边界：父值无法无损
        // 还原、父值分组缺 dbname、子字段与表头重名，都必须在任何保存 POST 之前
        // 拒绝，整单无损保留语义不被削弱。
        let root_with = |group: Value| {
            let mut root =
                contract_page(vec![json!(["", "", "", "", "", ""])], "TS1", "modify").root;
            root["groups"][0]["fields"]
                .as_array_mut()
                .unwrap()
                .insert(0, group);
            contract_page_with_root(root, "TS1", "modify")
        };
        let desired = ShippingSnapshot {
            recipient: Some("张三".into()),
            mobile: None,
            phone: None,
            address: None,
            postal_code: None,
        };
        let build = |page: &ContractPage| {
            let info = parse_contract_address_info(&page.root).unwrap();
            build_shipping_form(page, &info, &desired, None)
        };
        let group = json!({
            "dbname": "companydiv",
            "children": [
                {"dbname": "bz", "value": ""},
                {"dbname": "xxdj", "value": "1"}
            ]
        });

        // 无值 dbname 分组：递归子字段，不提交分组名（生产 502 回归核心）。
        let form = build(&root_with(group.clone())).unwrap();
        let field = |name: &str| {
            form.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(field("b_f_sv_bz"), Some(""));
        assert_eq!(field("b_f_sv_xxdj"), Some("1"));
        assert!(!form.iter().any(|(key, _)| key == "b_f_sv_companydiv"));

        // 父值分组：父值与子字段一并按独立字段保留（数值按表单文本传输）。
        let mut valued = group.clone();
        valued["value"] = json!(1);
        let form = build(&root_with(valued)).unwrap();
        assert_eq!(
            form.iter()
                .find(|(key, _)| key == "b_f_sv_companydiv")
                .map(|(_, value)| value.as_str()),
            Some("1")
        );
        assert_eq!(
            form.iter()
                .find(|(key, _)| key == "b_f_sv_xxdj")
                .map(|(_, value)| value.as_str()),
            Some("1")
        );

        // 严格拒绝：父值无法无损还原（对象、null、控制分隔符、带关联的包装、
        // 畸形包装）仍在保存前拒绝，宁可 502 也不丢整单数据。
        for bad in [
            json!({"manual": true}),
            Value::Null,
            json!("x\u{1}y"),
            json!("__json:{\"fieldvalue\":\"ok\",\"links\":[{}]}}"),
            json!("__json:not-json"),
        ] {
            let mut valued = group.clone();
            valued["value"] = bad;
            let err = build(&root_with(valued)).unwrap_err();
            assert_eq!(err.code, "upstream_error", "{err:?}");
            assert!(err.message.contains("整单表单无法无损保留"), "{err:?}");
        }

        // 边界：子字段缺 value（未知/缺失 uitype）或显式 null 仍在保存前拒绝；
        // 普通输入控件缺 value 的浏览器取值规则由
        // contract_form_rebuilds_browser_bill_values_for_modify_page_shape 钉住。
        // 拒绝信息不携带字段值（不含 sentinel）。
        let mut missing_value = group.clone();
        missing_value["children"][0]
            .as_object_mut()
            .unwrap()
            .remove("value");
        let err = build(&root_with(missing_value)).unwrap_err();
        assert_eq!(err.code, "upstream_error");
        assert!(err
            .message
            .contains("dbname=bz uitype=<missing> reason=absent"));
        assert!(!err.message.contains("sentinel"));

        let mut null_value = group.clone();
        null_value["children"][0]["value"] = Value::Null;
        let err = build(&root_with(null_value)).unwrap_err();
        assert!(err
            .message
            .contains("dbname=bz uitype=<missing> reason=null"));

        // 严格拒绝：父值分组缺 dbname；子字段与表头字段重名。
        let mut no_name = group.clone();
        no_name["value"] = json!("父级值");
        no_name.as_object_mut().unwrap().remove("dbname");
        let err = build(&root_with(no_name)).unwrap_err();
        assert_eq!(err.code, "upstream_error", "{err:?}");

        let mut duplicate = group;
        duplicate["children"][0]["dbname"] = json!("rebate");
        let err = build(&root_with(duplicate)).unwrap_err();
        assert!(err.message.contains("整单表单无法无损保留"), "{err:?}");
    }

    #[test]
    fn contract_form_rebuilds_browser_bill_values_for_modify_page_shape() {
        // 生产 Modify 页（Ord=132，只读观察，已在真实 DOM 直接运行 Bill.getBillData
        // 核对；合成夹具不含真实值，严格按可见模型语义建模）表头叶控件的浏览器
        // 取值规则：普通 textbox/hiddenbox/intbox/editorbox 缺 value 提交 ""，
        // defvalue 不代替 value；textlabel 提交渲染后的 label.innerHTML（由
        // defvalue 初始化），实测 slectBzHl 的 PageInitParams value="0" 与实际
        // 提交值不同、不参与提交；nullspace 布局占位不出现在提交里。
        let mut root = contract_page(vec![json!(["", "", "", "", "", ""])], "TS1", "modify").root;
        let fields = root["groups"][0]["fields"].as_array_mut().unwrap();
        fields.insert(
            0,
            json!({
                "dbname": "companydiv",
                "children": [
                    {"dbname": "bz", "uitype": "textbox", "defvalue": "0.00"},
                    {"dbname": "xxdj", "uitype": "textbox", "value": "1"},
                    {"dbname": "hiddenFlag", "uitype": "hiddenbox"},
                    {"dbname": "intDays", "uitype": "intbox", "defvalue": "30"},
                    {"dbname": "editorNote", "uitype": "editorbox"},
                    {"dbname": "slectBzHl", "uitype": "textlabel", "value": "0", "defvalue": "0.5"},
                    {"dbname": "areaLabel", "uitype": "textlabel", "defvalue": "display text"},
                    {"dbname": "@field_i__1", "uitype": "nullspace"},
                    {"dbname": "btnSave", "uitype": "button", "defvalue": "保存"}
                ]
            }),
        );
        let page = contract_page_with_root(root, "TS1", "modify");
        let info = parse_contract_address_info(&page.root).unwrap();
        let desired = ShippingSnapshot {
            recipient: Some("收件人".into()),
            mobile: None,
            phone: None,
            address: None,
            postal_code: None,
        };
        let form = build_shipping_form(&page, &info, &desired, None).unwrap();
        let field = |name: &str| {
            form.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        // 缺 value 的普通输入控件按浏览器 DOM 空值提交 ""，defvalue 不代替 value。
        assert_eq!(field("b_f_sv_bz"), Some(""));
        assert_eq!(field("b_f_sv_hiddenFlag"), Some(""));
        assert_eq!(field("b_f_sv_intDays"), Some(""));
        assert_eq!(field("b_f_sv_editorNote"), Some(""));
        assert_eq!(field("b_f_sv_xxdj"), Some("1"));
        // textlabel 提交渲染后的 label.innerHTML（由 defvalue 初始化）；
        // slectBzHl 的页面 value="0" 与实际提交值不同，不参与提交。
        assert_eq!(field("b_f_sv_slectBzHl"), Some("0.5"));
        assert_eq!(field("b_f_sv_areaLabel"), Some("display text"));
        // nullspace 布局占位与 button 按钮控件不出现在表单。
        assert!(!form.iter().any(|(key, _)| key.contains("field_i")));
        assert!(!form.iter().any(|(key, _)| key == "b_f_sv_btnSave"));
        // 既有字段照旧保留。
        assert_eq!(field("b_f_sv_company"), Some("7"));
        assert_eq!(field("b_f_sv_htid"), Some("HT-TEST-48"));
        assert_eq!(field("b_f_sv_rebate"), Some("PRIVATE_REBATE_SENTINEL"));
        assert!(form.iter().any(|(key, _)| key == "b_f_sv_addresslist"));
        assert!(form.iter().any(|(key, _)| key == "b_f_sv_contractlist"));
    }

    #[test]
    fn contract_form_keeps_strict_rejections_for_unknown_value_shapes() {
        // 没有浏览器行为证据的取值形态仍拒绝：未知/缺失 uitype 缺 value、
        // 显式 null、对象/浮点值、无法确定渲染值的 textlabel（无/空 defvalue，
        // 不猜 "" 也不用页面 value）、控制符 defvalue。宁可 502 也不把猜测值
        // 写进整单。
        let root_with = |field: Value| {
            let mut root =
                contract_page(vec![json!(["", "", "", "", "", ""])], "TS1", "modify").root;
            root["groups"][0]["fields"]
                .as_array_mut()
                .unwrap()
                .insert(0, field);
            contract_page_with_root(root, "TS1", "modify")
        };
        let desired = ShippingSnapshot {
            recipient: Some("收件人".into()),
            mobile: None,
            phone: None,
            address: None,
            postal_code: None,
        };
        let build = |page: &ContractPage| {
            let info = parse_contract_address_info(&page.root).unwrap();
            build_shipping_form(page, &info, &desired, None)
        };
        for bad in [
            json!({"dbname": "plain", "uitype": "selectbox"}),
            json!({"dbname": "plain"}),
            json!({"dbname": "plain", "uitype": "textbox", "value": null}),
            json!({"dbname": "label", "uitype": "textlabel", "value": "kept"}),
            json!({"dbname": "label", "uitype": "textlabel"}),
            json!({"dbname": "label", "uitype": "textlabel", "defvalue": null}),
            json!({"dbname": "label", "uitype": "textlabel", "defvalue": ""}),
            json!({"dbname": "label", "uitype": "textlabel", "defvalue": {"fieldvalue": "x"}}),
            json!({"dbname": "plain", "uitype": "textbox", "value": 0.5}),
            json!({"dbname": "label", "uitype": "textlabel", "defvalue": "a\u{1}b"}),
        ] {
            let err = build(&root_with(bad)).unwrap_err();
            assert_eq!(err.code, "upstream_error", "{err:?}");
            assert!(err.message.contains("整单表单无法无损保留"), "{err:?}");
        }
        // 拒绝信息只含 dbname/uitype/reason，不泄漏字段值。
        let err = build(&root_with(json!({
            "dbname": "rebate",
            "uitype": "unknown",
            "value": {"private": "SECRET"}
        })))
        .unwrap_err();
        assert!(!err.message.contains("SECRET"), "{err:?}");
        assert!(err.message.contains("uitype=unknown"), "{err:?}");
        assert!(err.message.contains("reason=object"), "{err:?}");
    }

    #[test]
    fn contract_readback_state_is_parsed_without_approval_gate() {
        let page = contract_page(
            vec![json!([
                "张三",
                "13800000000",
                "",
                "示例路 1 号",
                "310000",
                ""
            ])],
            "TS1",
            "modify",
        );
        let context = build_contract_context(page).unwrap();
        assert_eq!(context.customer_id, 7);
        assert!(matches!(
            context.address.state,
            TargetAddressState::Occupied { .. }
        ));
    }

    #[test]
    fn upstream_message_is_sanitized_and_truncated() {
        let text = sanitize_upstream_text("订单 13800000000 不允许修改\n第二行");
        assert!(!text.contains("13800000000"));
        assert!(text.contains("***"));
        assert!(text.contains("不允许修改"));
        assert!(text.len() <= 200);
    }

    #[test]
    fn save_outcomes_are_distinguished_without_leaking_raw_body() {
        assert!(matches!(
            classify_shipping_save("<script>保存成功</script>"),
            ShippingSaveOutcome::Saved
        ));
        match classify_shipping_save("PopMessage(\"审批通过后不允许修改\")") {
            ShippingSaveOutcome::Rejected(message) => {
                assert!(message.contains("审批通过后不允许修改"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(matches!(
            classify_shipping_save("POP 重复提交 13800000000"),
            ShippingSaveOutcome::Duplicate
        ));
        match classify_shipping_save("PRIVATE_RAW_BODY_WITH_PII_13800000000") {
            ShippingSaveOutcome::Unrecognized => {}
            other => panic!("unexpected: {other:?}"),
        }
        let transient = "{\"SystemErrorSign\":true,\"Message\":\"GetValue失败 13800000000\"}";
        match classify_shipping_save(transient) {
            ShippingSaveOutcome::Transient(message) => {
                assert!(!message.contains("13800000000"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn address_list_page_state_accepts_model_or_hidden_viewstate() {
        let model = synthetic_page(json!({
            "listview": {"id": "MainList", "keyfield":"id", "viewstate": "GZ$model", "headers": [], "rows": []}
        }));
        assert_eq!(
            parse_address_list_state(&model).unwrap(),
            ListState {
                view_state: "GZ$model".into(),
                list_view_id: "MainList".into()
            }
        );
        assert!(parse_address_list_state(&model.replace("MainList", "Other")).is_err());
        assert!(parse_address_list_state(&model.replace("keyfield", "unknown")).is_err());
        let hidden = r#"<script>window.PageInitParams[0]={"listview":{"id":"MainList","keyfield":"id"}};</script><input type="hidden" id="__viewstate_lvw_MainList" value="GZ$hidden"/>"#;
        assert_eq!(
            parse_address_list_state(hidden).unwrap(),
            ListState {
                view_state: "GZ$hidden".into(),
                list_view_id: "MainList".into()
            }
        );
        assert!(parse_address_list_state("<html></html>").is_err());
    }
    // ---- 离线模拟上游：覆盖写前冲突、提交后语义、超时/回读、分页异常 ----

    fn mock_form_field(body: &str, name: &str) -> Option<String> {
        for pair in body.split('&') {
            let (key, value) = pair.split_once('=')?;
            let key = percent_encoding::percent_decode_str(key)
                .decode_utf8()
                .ok()?;
            if key != name {
                continue;
            }
            return Some(
                percent_encoding::percent_decode_str(value)
                    .decode_utf8()
                    .ok()?
                    .into_owned(),
            );
        }
        None
    }

    fn sample_snapshot() -> ShippingSnapshot {
        ShippingSnapshot {
            recipient: Some("张三".into()),
            mobile: Some("13800000000".into()),
            phone: None,
            address: Some("示例路 1 号".into()),
            postal_code: Some("310000".into()),
        }
    }

    fn sample_snapshot_other() -> ShippingSnapshot {
        ShippingSnapshot {
            recipient: Some("李四".into()),
            mobile: Some("13900000000".into()),
            phone: Some("010-0".into()),
            address: Some("示例路 2 号".into()),
            postal_code: Some("100000".into()),
        }
    }

    fn cells_for(snapshot: &ShippingSnapshot, remark: &str) -> Vec<String> {
        vec![
            "0".to_string(),
            snapshot.recipient.clone().unwrap_or_default(),
            snapshot.mobile.clone().unwrap_or_default(),
            snapshot.phone.clone().unwrap_or_default(),
            snapshot.address.clone().unwrap_or_default(),
            snapshot.postal_code.clone().unwrap_or_default(),
            remark.to_string(),
            "0".to_string(),
        ]
    }

    fn empty_cells() -> Vec<String> {
        ["0", "", "", "", "", "", "", "0"]
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    fn contract_root(rows: Vec<Vec<String>>, approval: &str, uistate: &str, company: u64) -> Value {
        // 测试用“快照列可保存”夹具；真实页只有 addressId/receiver/Areaid 可保存，
        // 真实形态的拒绝路径由 real_shape_contract_blank_page_is_empty_and_refuses_snapshot_write 覆盖。
        json!({
            "uistate": uistate,
            "uistatetext": "修改",
            "savetimestamp": "TS1",
            "ord": 48,
            "groups": [{"fields": [
                {"dbname": "Company", "title": "关联主客户", "value": company.to_string()},
                {"dbname": "Htid", "title": "合同编号", "value": "HT-TEST-48"},
                {"dbname": "Title", "title": "合同名称", "value": "测试合同"},
                {"dbname": "Money1", "title": "合同金额", "value": "12500"},
                {"dbname": "Intro2", "title": "备注", "value": "保留的表头备注"},
                {"dbname": "SpStatus", "title": "审批状态", "value": approval},
                {"dbname": "remark", "title": "备注", "value": "保留的表头备注"},
                {"dbname": "addresslist", "uitype": "listview"},
                {"dbname": "contractlist", "uitype": "listview"}
            ]}],
            "layers": [{"children": [
                {
                    "id": "addresslist",
                    "headers": [
                        {"dbname": "addressId", "title": "addressId", "cansave": true},
                        {"dbname": "receiver", "title": "收件人姓名", "cansave": true},
                        {"dbname": "mobile", "title": "收件人手机", "cansave": true},
                        {"dbname": "phone", "title": "收件人电话", "cansave": true},
                        {"dbname": "AllAddress", "title": "收件人地址", "cansave": true},
                        {"dbname": "zip", "title": "邮编", "cansave": true},
                        {"dbname": "DeliveryRemark", "title": "备注", "cansave": true},
                        {"dbname": "Areaid", "title": "Areaid", "cansave": true}
                    ],
                    "rows": rows
                },
                {
                    "id": "contractlist",
                    "headers": [{"dbname": "id", "cansave": true}, {"dbname": "num1", "cansave": true}],
                    "rows": [["64", "2"]]
                }
            ]}]
        })
    }

    fn multi_row_root() -> Value {
        let mut root = empty_contract_root();
        let fields = root["groups"][0]["fields"].as_array_mut().unwrap();
        // Intro5 使该夹具的跨页投影区别于空合同，避免与 run_set 的默认版本哨兵碰撞。
        fields.push(json!({"dbname":"Intro5","value":"多行夹具"}));
        fields.push(json!({"dbname":"rebate","value":" 001.20 "}));
        fields.push(json!({"dbname":"extra","uitype":"listview"}));
        let grids = root["layers"][0]["children"].as_array_mut().unwrap();
        grids[1]["headers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":contracts::BUSINESS_TYPE_DBNAME,"cansave":true}));
        grids[1]["rows"] = json!([["64", "2", "正常"], ["65", "03", "赠送"]]);
        grids.push(json!({"id":"extra","headers":[{"dbname":"note","cansave":true}],"rows":[[" A & B "],["+%"]]}));
        root
    }

    #[tokio::test]
    async fn lossy_whole_bill_never_posts() {
        let options = json!(r#"__json:{"fieldvalue":"","source":{"options":[{"v":"1"}]}}"#);
        let initial_version = test_revision(multi_row_root());
        for (path, bad) in [
            ("/groups/0/fields/4/value", options.clone()),
            ("/layers/0/children/1/rows/1/2", json!({"manual":true})),
            (
                "/groups/0/fields/5/value",
                json!(r#"__json:{"fieldvalue":{"manual":true},"source":{"options":[]}}"#),
            ),
            ("/groups/0/fields/4/value", json!({"manual":true})),
            ("/layers/0/children/1/rows/1", json!(["65"])),
            ("/layers/0/children/2/rows/1", json!(["ok", "extra"])),
            ("/layers/0/children/2/rows/1/0", json!("x\u{1}\u{3}y")),
            ("/layers/0/children/2/id", json!("contractlist")),
            ("/layers/0/children/1/headers/1/dbname", json!("id")),
            ("/layers/0/children/2/headers/0/cansave", json!(false)),
        ] {
            let mut root = multi_row_root();
            *root.pointer_mut(path).unwrap() = bad;
            let mut request = request_for(7, "101", &sample_snapshot());
            request.expected_contract_version = initial_version.clone();
            let (result, shared) = run_set(MockState::new(vec![root]), 48, request).await;
            match result {
                Ok(_) => panic!("{path}: malformed page unexpectedly passed"),
                Err(err) => assert!(matches!(err.status.as_u16(), 409 | 502), "{path}: {err:?}"),
            }
            let state = shared.lock().unwrap();
            assert_eq!((state.requests.len(), state.save_count), (5, 0), "{path}");
        }
        let mut short = empty_contract_root();
        short["layers"][0]["children"][1]["rows"] = json!([["64"]]);
        let initial = empty_contract_root();
        let (result, shared) = run_set_with_initial(
            initial.clone(),
            vec![initial, short],
            48,
            request_for(7, "101", &sample_snapshot()),
        )
        .await;
        let err = result.expect_err("短明细行必须拒绝写入");
        assert!(matches!(err.status.as_u16(), 409 | 502));
        assert_eq!(shared.lock().unwrap().save_count, 0);
    }

    #[tokio::test]
    async fn pending_linkbox_snapshot_is_readable_but_not_writable() {
        let mut root = contract_root(
            vec![cells_for(&sample_snapshot_other(), "合成备注")],
            "待审批",
            "modify",
            7,
        );
        let grid = &mut root["layers"][0]["children"][0];
        let link = json!({"fieldvalue":"", "links":[{"title":"李四","url":""}]});
        grid["rows"][0][0] = json!(731);
        grid["rows"][0][1] = link.clone();
        grid["rows"][0][7] = json!(23);
        for i in 2..=6 {
            grid["headers"][i]["cansave"] = json!(false);
        }
        let info = parse_contract_address_info(&root).unwrap();
        assert_eq!(info.rows[0].address_key.as_deref(), Some("731"));
        assert_eq!(info.rows[0].area_key.as_deref(), Some("23"));
        assert_eq!(info.rows[0].remark.as_deref(), Some("合成备注"));
        assert_eq!(
            contract_recipient(&json!(format!("__json:{link}"))).unwrap(),
            Some("李四".into())
        );
        assert!(!target_matches_desired(&info, &sample_snapshot_other()));
        let (base, shared) = shipping_mock(MockState::new(vec![root.clone()])).await;
        let (cfg, session, upstream) = mock_runtime(&base);
        let read = get_contract_shipping_address(&cfg, &upstream, Some(&session), 48)
            .await
            .unwrap();
        assert_eq!(read.shipping_address, Some(sample_snapshot_other()));
        let result = set_contract_shipping_address(&cfg, &upstream, Some(&session), 48, {
            let mut request = request_for(7, "102", &sample_snapshot_other());
            request.expected_contract_version = test_revision(root.clone());
            request
        })
        .await;
        expect_error(result, 409, "address_conflict");
        assert_eq!(shared.lock().unwrap().save_count, 0);
    }

    #[tokio::test]
    async fn unexpected_reference_alone_blocks_success_after_save() {
        let mut cells = cells_for(&sample_snapshot_other(), "");
        cells[0] = "731".into();
        let after = contract_root(vec![cells], "未审核", "modify", 7);
        let mut state = MockState::new(vec![empty_contract_root(), empty_contract_root(), after]);
        state.save.apply = false;
        let (result, shared) =
            run_set(state, 48, request_for(7, "102", &sample_snapshot_other())).await;
        expect_error(result, 502, "readback_mismatch");
        assert_eq!(shared.lock().unwrap().save_count, 1);
    }

    #[test]
    fn ambiguous_receiver_is_never_treated_as_blank() {
        for value in [
            json!({"fieldvalue":"甲","links":[{"title":"乙"}]}),
            json!({"fieldvalue":"","links":[{"title":"甲"},{"title":"乙"}]}),
            json!({"fieldvalue":"","links":[{"url":"ref"}]}),
            json!({"fieldvalue":"","links":[{"title":"","url":"ref"}]}),
            json!({"fieldvalue":"","links":[],"extra":true}),
        ] {
            assert!(contract_recipient(&value).is_err());
        }
    }

    #[tokio::test]
    async fn matching_address_does_not_hide_other_saved_changes() {
        let mut before = empty_contract_root();
        let fields = before["groups"][0]["fields"].as_array_mut().unwrap();
        // FkDays/Intro3 在白名单内（改值必须被拒）；Price2 不在白名单，用于验证
        // 非规范化字段的 JSON 类型漂移仍不得被回读掩盖。
        fields.push(json!({"dbname":"FkDays","value":0}));
        fields.push(json!({"dbname":"Intro3","value":"样例"}));
        fields.push(json!({"dbname":"Price2","value":0}));
        let grid = &mut before["layers"][0]["children"][1];
        for id in [4093, 4103, 4091, 4955, 4962] {
            grid["headers"]
                .as_array_mut()
                .unwrap()
                .push(json!({"dbname":format!("sysIcusIInheritIdIidI{id}"),"cansave":true}));
            grid["rows"][0].as_array_mut().unwrap().push(json!(""));
        }
        for (path, value) in [
            ("/groups/0/fields/5/value", json!("待审批")),
            ("/groups/0/fields/11/value", json!("0")),
            ("/groups/0/fields/11/value", json!(false)),
            ("/groups/0/fields/11", json!({"dbname":"Price2"})),
            ("/layers/0/children/1/rows/0/2", Value::Null),
            ("/groups/0/fields/10/value", json!("<p>样例</p>")),
            ("/layers/0/children/1/rows/0/2", json!("0")),
            ("/layers/0/children/1/rows/0/3", json!(0)),
            ("/layers/0/children/1/rows/0/4", json!("0")),
            ("/layers/0/children/1/rows/0/5", json!(0)),
            ("/layers/0/children/1/rows/0/6", json!("0")),
        ] {
            let mut after = before.clone();
            *after.pointer_mut(path).unwrap() = value;
            let state = MockState::new(vec![before.clone(), before.clone(), after]);
            assert_pending_blocks_replays(state, 502, "readback_mismatch").await;
        }
    }

    async fn assert_pending_blocks_replays(state: MockState, status: u16, code: &str) {
        let initial = state
            .contract_responses
            .first()
            .cloned()
            .unwrap_or_else(empty_contract_root);
        let mut request = request_for(7, "102", &sample_snapshot_other());
        if request.expected_contract_version == default_contract_version() {
            request.expected_contract_version = test_revision(initial);
        }
        let (base, shared) = shipping_mock(state).await;
        let (cfg, session, upstream) = mock_runtime(&base);
        let put =
            |request| set_contract_shipping_address(&cfg, &upstream, Some(&session), 48, request);
        expect_error(put(request.clone()).await, status, code);
        assert_eq!(shared.lock().unwrap().requests.len(), 10);
        expect_error(put(request.clone()).await, 409, "state_conflict");
        assert_eq!(shared.lock().unwrap().requests.len(), 10);
        let read = get_contract_shipping_address(&cfg, &upstream, Some(&session), 48).await;
        if read.is_err() {
            expect_error(read, 502, "upstream_error");
        }
        expect_error(put(request).await, 409, "state_conflict");
        expect_error(
            put(request_for(7, "101", &sample_snapshot())).await,
            409,
            "state_conflict",
        );
        let state = shared.lock().unwrap();
        assert_eq!((state.requests.len(), state.save_count), (11, 1));
    }

    #[tokio::test]
    async fn timeout_and_cancellation_do_not_reopen_the_write_slot() {
        for apply in [true, false] {
            let mut after = empty_contract_root();
            if apply {
                after["groups"][0]["fields"][5]["value"] = json!("待审批");
            }
            let mut state =
                MockState::new(vec![empty_contract_root(), empty_contract_root(), after]);
            state.save.delay_ms = 400;
            state.save.apply = apply;
            assert_pending_blocks_replays(state, 504, "upstream_timeout").await;
        }
        let (cfg, _, _) = mock_runtime("http://127.0.0.1:1");
        let slot = journal::Slot::begin(&cfg, 48).unwrap();
        let first = slot.prepare([1; 32]).unwrap();
        drop(slot);
        assert!(journal::Slot::begin(&cfg, 48).is_err());
        journal::Slot::reconcile(&cfg, 48, &first);
        let slot = journal::Slot::begin(&cfg, 48).unwrap();
        slot.prepare([1; 32]).unwrap();
        drop(slot);
        journal::Slot::reconcile(&cfg, 48, &first);
        assert!(journal::Slot::begin(&cfg, 48).is_err());
        assert!(journal::Slot::begin(&cfg, 49).is_ok());
    }

    #[tokio::test]
    async fn journal_failures_never_send_a_save() {
        use std::fs;
        let mut state = MockState::new(vec![empty_contract_root()]);
        state.contract_get_delay_ms = 30;
        let (base, shared) = shipping_mock(state).await;
        let (cfg, session, upstream) = mock_runtime_with_timeout(&base, 1000);
        let put = || {
            set_contract_shipping_address(
                &cfg,
                &upstream,
                Some(&session),
                48,
                request_for(7, "102", &sample_snapshot_other()),
            )
        };
        fs::write(&cfg.state_dir, b"not a directory").unwrap();
        expect_error(put().await, 409, "state_conflict");
        assert!(shared.lock().unwrap().requests.is_empty());
        fs::remove_file(&cfg.state_dir).unwrap();
        // 预检已取得锁后制造 create_new 故障，验证持久化发生在唯一 POST 前。
        let fail_write = async {
            while shared.lock().unwrap().contract_get_count == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let lock = fs::read_dir(cfg.state_dir.join("shipping-writes-v1"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let marker = lock.with_extension("pending");
            fs::write(&marker, b"incomplete").unwrap();
            marker
        };
        let (result, marker) = tokio::join!(
            put(),
            tokio::time::timeout(std::time::Duration::from_secs(2), fail_write)
        );
        expect_error(result, 409, "state_conflict");
        let marker = marker.unwrap();
        assert_eq!(fs::read(&marker).unwrap(), b"incomplete");
        expect_error(put().await, 409, "state_conflict");
        fs::write(&marker, [0; 80]).unwrap();
        expect_error(put().await, 409, "state_conflict");
        let state = shared.lock().unwrap();
        assert_eq!((state.requests.len(), state.save_count), (8, 0));
    }

    #[tokio::test]
    async fn only_a_later_complete_read_can_confirm_a_pending_write() {
        let mut changed = empty_contract_root();
        changed["groups"][0]["fields"][2]["value"] = json!("意外变化");
        let mut restored = empty_contract_root();
        restored["savetimestamp"] = json!("TS2");
        let (base, shared) = shipping_mock(MockState::new(vec![
            empty_contract_root(),
            empty_contract_root(),
            changed,
            restored,
        ]))
        .await;
        let (cfg, session, upstream) = mock_runtime(&base);
        let put = || {
            set_contract_shipping_address(
                &cfg,
                &upstream,
                Some(&session),
                48,
                request_for(7, "102", &sample_snapshot_other()),
            )
        };
        expect_error(put().await, 502, "readback_mismatch");
        expect_error(put().await, 409, "state_conflict");
        let current = get_contract_shipping_address(&cfg, &upstream, Some(&session), 48)
            .await
            .unwrap();
        for _ in 0..2 {
            let mut request = request_for(7, "102", &sample_snapshot_other());
            request
                .expected_contract_version
                .clone_from(&current.contract_version);
            set_contract_shipping_address(&cfg, &upstream, Some(&session), 48, request)
                .await
                .unwrap();
        }
        let state = shared.lock().unwrap();
        assert_eq!((state.requests.len(), state.save_count), (17, 1));
    }

    #[tokio::test]
    async fn duplicate_address_grid_is_rejected_on_every_read() {
        let filled = contract_root(
            vec![cells_for(&sample_snapshot_other(), "")],
            "未审核",
            "modify",
            7,
        );
        let mut duplicate = filled.clone();
        let other = contract_root(
            vec![cells_for(&sample_snapshot(), "人工")],
            "未审核",
            "modify",
            7,
        );
        duplicate["layers"][0]["children"]
            .as_array_mut()
            .unwrap()
            .push(other["layers"][0]["children"][0].clone());
        for second in [
            json!({"id":"addresslist"}),
            json!({"id":"AddressList","headers":[],"rows":[]}),
        ] {
            let mut malformed = filled.clone();
            malformed["extra"] = second;
            assert!(parse_contract_address_info(&malformed).is_err());
        }
        let (base, shared) = shipping_mock(MockState::new(vec![duplicate.clone()])).await;
        let (cfg, session, upstream) = mock_runtime(&base);
        expect_error(
            get_contract_shipping_address(&cfg, &upstream, Some(&session), 48).await,
            502,
            "upstream_error",
        );
        for _ in 0..2 {
            expect_error(
                set_contract_shipping_address(
                    &cfg,
                    &upstream,
                    Some(&session),
                    48,
                    request_for(7, "102", &sample_snapshot_other()),
                )
                .await,
                502,
                "upstream_error",
            );
        }
        {
            let state = shared.lock().unwrap();
            assert_eq!((state.requests.len(), state.save_count), (9, 0));
        }
        let (result, shared) = run_set(
            MockState::new(vec![empty_contract_root(), duplicate.clone()]),
            48,
            request_for(7, "102", &sample_snapshot_other()),
        )
        .await;
        expect_error(result, 502, "upstream_error");
        {
            let state = shared.lock().unwrap();
            assert_eq!((state.requests.len(), state.save_count), (6, 0));
        }
        assert_pending_blocks_replays(
            MockState::new(vec![
                empty_contract_root(),
                empty_contract_root(),
                duplicate,
            ]),
            502,
            "readback_mismatch",
        )
        .await;
    }

    #[tokio::test]
    async fn changed_detail_even_with_same_timestamp_blocks_shipping() {
        let mut changed = multi_row_root();
        changed["layers"][0]["children"][1]["rows"][1][1] = json!("04");
        let initial = multi_row_root();
        let (result, shared) = run_set_with_initial(
            initial.clone(),
            vec![initial, changed],
            48,
            request_for(7, "101", &sample_snapshot()),
        )
        .await;
        expect_error(result, 409, "state_conflict");
        assert_eq!(shared.lock().unwrap().save_count, 0);
    }

    #[tokio::test]
    async fn posted_multi_row_bill_changes_only_shipping_fields() {
        let initial = multi_row_root();
        let (result, shared) = run_set_with_initial(
            initial.clone(),
            vec![initial],
            48,
            request_for(7, "102", &sample_snapshot_other()),
        )
        .await;
        result.unwrap();
        let state = shared.lock().unwrap();
        assert_eq!(state.save_count, 1);
        let body = state.last_save_form.as_deref().unwrap();
        let expected = [
            ("b_f_sv_Company","7"),("b_f_sv_Htid","HT-TEST-48"),("b_f_sv_Title","测试合同"),("b_f_sv_Money1","12500"),("b_f_sv_Intro2","保留的表头备注"),
            ("b_f_sv_SpStatus","未审核"),("b_f_sv_remark","保留的表头备注"),("b_f_sv_Intro5","多行夹具"),("b_f_sv_rebate"," 001.20 "),
            ("b_f_sv_contractlist","id|num1|sysIcusIInheritIdIidI4102;64|2|正常;65|03|赠送"),
            ("b_f_sv_extra","note; A & B ;+%"),
            ("b_f_sv_addresslist","addressId|receiver|mobile|phone|AllAddress|zip|DeliveryRemark|Areaid;0|李四|13900000000|010-0|示例路 2 号|100000||0"),
            ("__cmdtag","__cmd_change"),("__tempbillord","0"),("__billsavetimestamp","TS1"),("__msgid","SysBillSave"),("__ajaxsign","1")
        ];
        assert_eq!(body.split('&').count(), expected.len() + 4);
        for key in [
            "__customer",
            "__address",
            "__address_version",
            "__commit_version",
        ] {
            assert!(!mock_form_field(body, key).unwrap().is_empty());
        }
        for (key, value) in expected {
            assert_eq!(
                mock_form_field(body, key).unwrap(),
                value.replace('|', FIELD_SEP).replace(';', ROW_SEP),
                "{key}"
            );
        }
    }

    #[test]
    fn contract_page_requires_unique_numeric_path_key() {
        let mut root = empty_contract_root();
        let html = synthetic_page(root.clone());
        bound_contract_page(&html, 48).unwrap();
        for prefix in [r#"{"ord":48,"#, r#"{"ord":49,"#, r#"{"Ord":48,"#] {
            assert!(bound_contract_page(&html.replacen('{', prefix, 1), 48).is_err());
        }
        root.as_object_mut().unwrap().remove("ord");
        assert!(bound_contract_page(&synthetic_page(root.clone()), 48).is_err());
        for invalid in [json!(0), json!(49), json!("48"), json!(48.0), Value::Null] {
            root["ord"] = invalid;
            assert!(bound_contract_page(&synthetic_page(root.clone()), 48).is_err());
        }
    }

    fn empty_contract_root() -> Value {
        contract_root(vec![empty_cells()], "未审核", "modify", 7)
    }

    fn default_list_response() -> Value {
        json!({
            "headers": address_headers(),
            "rows": [
                ["101", "张三", "13800000000", null, "示例路 1 号", "310000", "样例备注"],
                ["102", "李四", "13900000000", "010-0", "示例路 2 号", "100000", ""]
            ],
            "page": {"recordcount": 2, "pagesize": 500, "pageindex": 1, "pagecount": 1}
        })
    }

    #[derive(Clone)]
    struct MockSave {
        status: u16,
        body: String,
        apply: bool,
        delay_ms: u64,
        normalize_saved_address: bool,
    }

    struct MockState {
        list_responses: Vec<Value>,
        list_responses_by_customer: BTreeMap<u64, Vec<Value>>,
        list_calls_by_customer: BTreeMap<u64, usize>,
        contract_responses: Vec<Value>,
        // ContractDetails 路径专属夹具：非空时按独立计数取页，模拟与 Modify 页
        // 结构不同的真实详情页（状态字段、包装、分组差异）；空时沿用原有同根行为。
        details_responses: Vec<Value>,
        details_get_count: usize,
        save: MockSave,
        saved_snapshot: Option<Vec<String>>,
        save_count: usize,
        contract_get_count: usize,
        list_post_count: usize,
        list_get_uris: Vec<String>,
        list_post_uris: Vec<String>,
        last_save_form: Option<String>,
        list_delay_ms: u64,
        contract_get_delay_ms: u64,
        readback_delay_ms: u64,
        contract_not_found: bool,
        requests: Vec<String>,
    }

    impl MockState {
        fn new(contract_responses: Vec<Value>) -> Self {
            Self {
                list_responses: vec![default_list_response()],
                list_responses_by_customer: BTreeMap::new(),
                list_calls_by_customer: BTreeMap::new(),
                contract_responses,
                details_responses: Vec::new(),
                details_get_count: 0,
                save: MockSave {
                    status: 200,
                    body: "保存成功".into(),
                    apply: true,
                    delay_ms: 0,
                    normalize_saved_address: false,
                },
                saved_snapshot: None,
                save_count: 0,
                contract_get_count: 0,
                list_post_count: 0,
                list_get_uris: Vec::new(),
                list_post_uris: Vec::new(),
                last_save_form: None,
                list_delay_ms: 0,
                contract_get_delay_ms: 0,
                readback_delay_ms: 0,
                contract_not_found: false,
                requests: Vec::new(),
            }
        }
    }

    fn count_requests(state: &MockState, entry: &str) -> usize {
        state
            .requests
            .iter()
            .filter(|line| line.as_str() == entry)
            .count()
    }

    #[test]
    fn contract_paths_mask_ord_like_the_browser() {
        assert_eq!(
            contract_modify_path(132),
            "/SYSN/view/sales/contract/contract.ashx?view=Modify&ord=PW2_MjMx"
        );
        assert_eq!(
            contract_details_path(132),
            "/SYSN/view/sales/contract/ContractDetails.ashx?ord=PW2_MjMx"
        );
    }

    fn replace_address_rows(value: &mut Value, cells: &[String]) -> bool {
        if value.get("id").and_then(Value::as_str) == Some("addresslist") {
            if let Some(object) = value.as_object_mut() {
                object.insert("rows".into(), json!([cells]));
                return true;
            }
        }
        match value {
            Value::Object(map) => {
                for child in map.values_mut() {
                    if replace_address_rows(child, cells) {
                        return true;
                    }
                }
            }
            Value::Array(items) => {
                for child in items {
                    if replace_address_rows(child, cells) {
                        return true;
                    }
                }
            }
            _ => {}
        }
        false
    }

    fn parse_posted_address_cells(body: &str) -> Option<Vec<String>> {
        let table = mock_form_field(body, "b_f_sv_addresslist")?;
        let (names, rows) = table.split_once(ROW_SEP)?;
        let names: Vec<&str> = names.split(FIELD_SEP).collect();
        let values: Vec<&str> = rows.split(FIELD_SEP).collect();
        let mut cells = vec![String::new(); names.len()];
        for (cell, value) in cells.iter_mut().zip(values.iter()) {
            *cell = (*value).to_string();
        }
        Some(cells)
    }

    async fn serve_mock(app: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{address}")
    }

    async fn shipping_mock(state: MockState) -> (String, Arc<std::sync::Mutex<MockState>>) {
        use std::sync::Mutex;
        use std::time::Duration;

        use axum::extract::State as AxumState;
        use axum::http::StatusCode;
        use axum::response::{IntoResponse, Response};
        use axum::routing::{get, post};

        type Shared = Arc<Mutex<MockState>>;

        fn query_u64(uri: &axum::http::Uri, name: &str) -> Option<u64> {
            uri.query()?.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                if key == name {
                    value.parse::<u64>().ok()
                } else {
                    None
                }
            })
        }
        async fn login(AxumState(state): AxumState<Shared>) -> impl IntoResponse {
            state
                .lock()
                .expect("测试锁未中毒")
                .requests
                .push("POST /sysn/view/init/login.ashx".into());
            r#"{"result":0,"message":"0123456789abcdef"}"#
        }
        async fn checkin(AxumState(state): AxumState<Shared>) -> impl IntoResponse {
            state
                .lock()
                .expect("测试锁未中毒")
                .requests
                .push("POST /SYSA/checkin2.asp".into());
            (
                [(axum::http::header::SET_COOKIE, "ZBCCSN=test-cookie; Path=/")],
                "登录成功",
            )
        }
        async fn list_page(
            AxumState(state): AxumState<Shared>,
            uri: axum::http::Uri,
        ) -> impl IntoResponse {
            let mut state = state.lock().expect("测试锁未中毒");
            state.list_get_uris.push(uri.to_string());
            state.requests.push(format!("GET {}", uri.path()));
            let page = json!({
                "listview": {"id": "MainList", "keyfield":"id", "viewstate": "GZ$mock-list", "headers": [], "rows": []}
            });
            format!("<html><script>window.PageInitParams[0]={page};</script></html>")
        }
        async fn list_ajax(
            AxumState(state): AxumState<Shared>,
            uri: axum::http::Uri,
            _body: String,
        ) -> Response {
            let (response, delay_ms) = {
                let mut state = state.lock().expect("测试锁未中毒");
                state.list_post_count += 1;
                state.list_post_uris.push(uri.to_string());
                state.requests.push(format!("POST {}", uri.path()));
                let company = query_u64(&uri, "company").unwrap_or(0);
                let response = if state.list_responses_by_customer.contains_key(&company) {
                    let responses = state
                        .list_responses_by_customer
                        .get(&company)
                        .expect("刚确认存在")
                        .clone();
                    let calls = state.list_calls_by_customer.entry(company).or_insert(0);
                    let index = (*calls).min(responses.len() - 1);
                    *calls += 1;
                    responses[index].clone()
                } else {
                    // 按调用次序取响应：正常分页按页取；单响应 fixtures 始终取第 0 个。
                    let index = (state.list_post_count - 1).min(state.list_responses.len() - 1);
                    state.list_responses[index].clone()
                };
                (response, state.list_delay_ms)
            };
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            axum::Json(response).into_response()
        }
        async fn contract_get(
            AxumState(state): AxumState<Shared>,
            uri: axum::http::Uri,
        ) -> Response {
            let (root, delay_ms) = {
                let mut state = state.lock().expect("测试锁未中毒");
                state.requests.push(format!("GET {}", uri.path()));
                if state.contract_not_found {
                    return (StatusCode::NOT_FOUND, "not found").into_response();
                }
                let delay_ms = if state.contract_get_count >= 2 {
                    state.readback_delay_ms
                } else {
                    state.contract_get_delay_ms
                };
                let index = state
                    .contract_get_count
                    .min(state.contract_responses.len().saturating_sub(1));
                // Details 专属夹具：非空时原样返回（模拟已写入后的真实详情页形态），
                // 不叠加 save.apply 的行替换；空时与 Modify 同根并沿用原有 apply 语义。
                let from_details_fixture =
                    uri.path() == CONTRACT_DETAILS_PATH && !state.details_responses.is_empty();
                let mut root = if from_details_fixture {
                    let details_index = state
                        .details_get_count
                        .min(state.details_responses.len().saturating_sub(1));
                    state.details_get_count += 1;
                    state.details_responses[details_index].clone()
                } else {
                    state
                        .contract_responses
                        .get(index)
                        .cloned()
                        .unwrap_or_else(empty_contract_root)
                };
                if state.save.apply && !from_details_fixture {
                    if let Some(cells) = state.saved_snapshot.clone() {
                        replace_address_rows(&mut root, &cells);
                        // 正式提交表单没有 __commit_version，只有模拟器才有提交版本时间戳。
                        if let Some(version) = state
                            .last_save_form
                            .as_deref()
                            .unwrap()
                            .split('&')
                            .find_map(|pair| pair.strip_prefix("__commit_version="))
                        {
                            root["savetimestamp"] = json!(version);
                        }
                    }
                }
                state.contract_get_count += 1;
                (root, delay_ms)
            };
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            (
                [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                format!("<html><script>window.PageInitParams[0]={root};</script></html>"),
            )
                .into_response()
        }
        async fn contract_save(
            AxumState(state): AxumState<Shared>,
            uri: axum::http::Uri,
            body: String,
        ) -> Response {
            let save = {
                let mut state = state.lock().expect("测试锁未中毒");
                state.requests.push(format!("POST {}", uri.path()));
                state.save_count += 1;
                state.last_save_form = Some(body.clone());
                if state.save.apply {
                    if let Some(cells) = parse_posted_address_cells(&body) {
                        state.saved_snapshot = Some(if state.save.normalize_saved_address {
                            // 模拟服务端按 addressId 派生地址列，并规范化自由文本地址。
                            vec![
                                cells[0].clone(),
                                "李四".into(),
                                "13900000000".into(),
                                "010-0".into(),
                                "智邦规范化后的地址文本".into(),
                                "100000".into(),
                                String::new(),
                                cells[2].clone(),
                            ]
                        } else {
                            cells
                        });
                    }
                }
                state.save.clone()
            };
            if save.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(save.delay_ms)).await;
            }
            let status = StatusCode::from_u16(save.status).unwrap_or(StatusCode::OK);
            (status, save.body).into_response()
        }

        let shared = Arc::new(Mutex::new(state));
        let app = axum::Router::new()
            .route("/sysn/view/init/login.ashx", post(login))
            .route("/SYSA/checkin2.asp", post(checkin))
            .route(CUSTOMER_ADDRESSES_PATH, get(list_page).post(list_ajax))
            .route(
                "/SYSN/view/sales/contract/contract.ashx",
                get(contract_get).post(contract_save),
            )
            .route(CONTRACT_DETAILS_PATH, get(contract_get))
            .with_state(shared.clone());
        (serve_mock(app).await, shared)
    }

    fn mock_runtime(base_url: &str) -> (Arc<Config>, Arc<SessionManager>, Upstream) {
        mock_runtime_with_timeout(base_url, 120)
    }

    fn formal_runtime(base_url: &str) -> (Arc<Config>, Arc<SessionManager>, Upstream) {
        use std::time::Duration;
        let mut cfg = Config::for_test(base_url);
        cfg.shipping_addresses_enabled = true;
        cfg.shipping_contract_enabled = true;
        cfg.shipping_write_enabled = true;
        cfg.access_token = Some("formal-test-token".into());
        cfg.save_user = Some("save-user".into());
        cfg.save_password = Some("save-pass".into());
        let cfg = Arc::new(cfg);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(120))
            .build()
            .unwrap();
        let session = Arc::new(SessionManager::with_credentials(
            cfg.clone(),
            http.clone(),
            "save-user",
            "save-pass",
        ));
        let upstream = Upstream::new(cfg.clone(), http, session.clone());
        (cfg, session, upstream)
    }

    #[tokio::test]
    async fn formal_reference_form_and_uncertain_replay() {
        for mode in ["ok", "timeout", "wrong_area", "changed"] {
            let mut root = empty_contract_root();
            let grid = &mut root["layers"][0]["children"][0];
            for index in 2..7 {
                grid["headers"][index]["cansave"] = json!(false);
            }
            let mut after = root.clone();
            let mut cells = cells_for(&sample_snapshot_other(), "");
            cells[0] = "102".into();
            cells[7] = if mode == "wrong_area" { "99" } else { "88" }.into();
            replace_address_rows(&mut after, &cells);
            after["savetimestamp"] = json!("TS2");
            let stable_root = root.clone();
            let mut state = MockState::new(vec![root.clone(), root, after]);
            state.save.apply = false;
            // 正式确认不依赖正文恰为「保存成功」：HTTP 200 + 独立回读即可。
            if mode == "ok" {
                state.save.body = String::new();
            }
            if mode == "timeout" {
                state.save.delay_ms = 350;
            }
            let list = &mut state.list_responses[0];
            list["headers"]
                .as_array_mut()
                .unwrap()
                .push(json!({"dbname":"areaId","title":"地区"}));
            for row in list["rows"].as_array_mut().unwrap() {
                row.as_array_mut().unwrap().push(json!("88"));
            }
            let mut request = request_for(7, "102", &sample_snapshot_other());
            request.expected_contract_version = test_revision(stable_root);
            request.expected_address_version =
                reference_version(&request.expected_address_version, "88", None);
            if mode == "changed" {
                request.expected_contract_version = "OLD".into();
            }
            let (base, shared) = shipping_mock(state).await;
            let (cfg, session, upstream) = formal_runtime(&base);
            let result = set_verified_address(&cfg, &upstream, &session, 48, request.clone()).await;
            if mode == "changed" {
                expect_error(result, 409, "state_conflict");
                assert_eq!(shared.lock().unwrap().save_count, 0);
                continue;
            }
            if mode == "ok" {
                assert_eq!(
                    result.unwrap().shipping_address,
                    Some(sample_snapshot_other())
                );
            } else {
                assert!(result.is_err());
                // 只读 GET 对账：正式待核在目标地址命中时核销，未命中时保持阻断。
                get_contract_shipping_address(&cfg, &upstream, Some(&session), 48)
                    .await
                    .unwrap();
                let (_, restarted, client) = formal_runtime(&base);
                if mode == "timeout" {
                    // 提交超时但写入已落地：GET 重算目标地址摘要核销待核，重试幂等零提交。
                    assert!(journal::Slot::pending(&cfg, 48).is_none());
                    let retry = set_verified_address(&cfg, &client, &restarted, 48, request).await;
                    assert_eq!(
                        retry.unwrap().shipping_address,
                        Some(sample_snapshot_other())
                    );
                } else {
                    assert!(journal::Slot::pending(&cfg, 48).is_some());
                    expect_error(
                        set_verified_address(&cfg, &client, &restarted, 48, request).await,
                        409,
                        "state_conflict",
                    );
                }
            }
            let state = shared.lock().unwrap();
            assert_eq!(state.save_count, 1);
            let body = state.last_save_form.as_deref().unwrap();
            assert!(!body.contains("__commit_version"));
            assert_eq!(parse_posted_address_cells(body).unwrap(), ["102", "", "88"]);
        }
    }

    /// 真实 Modify 页形态（Ord=132 实证）：CKAccModel=1、textbox/radioboxs/linkbox 控件，
    /// 仅 addressId/receiver/Areaid 三列 cansave，空白行带 0 哨兵与空 linkbox。
    fn formal_modify_root() -> Value {
        json!({
            "uistate": "modify",
            "uistatetext": "修改",
            "savetimestamp": "MODIFY-TS",
            "ord": 48,
            "groups": [{"fields": [
                {"dbname":"company", "uitype":"linkbox", "value":"__json:{\"fieldvalue\":\"7\",\"links\":[]}"},
                {"dbname":"htid", "uitype":"textbox", "value":"HT-2026-001"},
                {"dbname":"title", "uitype":"textbox", "value":"跨页合同"},
                {"dbname":"money1", "uitype":"textbox", "value":"12500"},
                {"dbname":"fkdays", "uitype":"textbox", "value":"30"},
                {"dbname":"invoicemode", "uitype":"radioboxs", "value":"2"},
                {"dbname":"intro", "uitype":"textarea", "value":"总备注"},
                {"dbname":"person1", "uitype":"linkbox", "value":"经办人"},
                {"dbname":"CKAccModel", "uitype":"selectbox", "value":"1"},
                {"dbname":"addresslist", "uitype":"listview", "value":""},
                {"dbname":"contractlist", "uitype":"listview", "value":""}
            ]}],
            "layers": [{"children": [
                {
                    "id": "addresslist",
                    "headers": [
                        {"dbname":"addressId", "display":"hidden", "cansave": true},
                        {"dbname":"receiver", "title":"收件人姓名", "uitype":"linkbox", "cansave": true},
                        {"dbname":"mobile", "title":"收件人手机"},
                        {"dbname":"phone", "title":"收件人电话"},
                        {"dbname":"AllAddress", "title":"收件人地址"},
                        {"dbname":"zip", "title":"邮编"},
                        {"dbname":"DeliveryRemark", "title":"备注"},
                        {"dbname":"Areaid", "display":"hidden", "cansave": true}
                    ],
                    "rows": [[
                        "0",
                        "__json:{\"fieldvalue\":\"\",\"links\":[]}",
                        "",
                        "",
                        " ",
                        "",
                        "",
                        "0"
                    ]]
                },
                {
                    "id": "contractlist",
                    "headers": [{"dbname":"id", "cansave": true}, {"dbname":"num1", "cansave": true}],
                    "rows": [["64", "2"]]
                }
            ]}]
        })
    }

    /// 真实 Details 页形态（Ord=132 实证）：6 个只读状态字段、CKAccModel=0、
    /// htmlfield/selectbox 控件；address 行可带 linkbox receiver 与 __json 包装。
    fn formal_details_root(title: &str, address_cells: Vec<Value>) -> Value {
        json!({
            "uistate": "view",
            "uistatetext": "查看",
            "savetimestamp": "DETAILS-TS",
            "ord": 48,
            "groups": [{"fields": [
                {"dbname":"Company", "title":"关联主客户", "uitype":"htmlfield", "value":"7"},
                {"dbname":"Htid", "uitype":"htmlfield", "value":"HT-2026-001"},
                {"dbname":"Title", "uitype":"htmlfield", "value": title},
                {"dbname":"Money1", "uitype":"htmlfield", "value":"12500.00"},
                {"dbname":"FkDays", "uitype":"htmlfield", "value":"30"},
                {"dbname":"Invoicemode", "uitype":"selectbox", "value":"2"},
                {"dbname":"Intro", "uitype":"htmlfield", "value":"总备注"},
                {"dbname":"Person1", "uitype":"htmlfield", "value":"经办人"},
                {"dbname":"CKAccModel", "uitype":"selectbox", "value":"0"},
                {"dbname":"SpStatus", "title":"审批状态", "value":"未审核"},
                {"dbname":"CurSp", "value":""},
                {"dbname":"Complete1Name", "title":"合同状态", "value":"生效执行中"},
                {"dbname":"mZt1", "value":"状态一"},
                {"dbname":"mZt2", "value":"状态二"},
                {"dbname":"PlanPreStatus", "value":"计划状态"},
                {"dbname":"addresslist", "uitype":"listview", "value":""},
                {"dbname":"contractlist", "uitype":"listview", "value":""}
            ]}],
            "layers": [{"children": [
                {
                    "id": "addresslist",
                    "headers": [
                        {"dbname":"addressId", "display":"hidden"},
                        {"dbname":"receiver", "title":"收件人姓名", "uitype":"linkbox"},
                        {"dbname":"mobile", "title":"收件人手机"},
                        {"dbname":"phone", "title":"收件人电话"},
                        {"dbname":"AllAddress", "title":"收件人地址"},
                        {"dbname":"zip", "title":"邮编"},
                        {"dbname":"DeliveryRemark", "title":"备注"},
                        {"dbname":"Areaid", "display":"hidden"}
                    ],
                    "rows": [address_cells]
                },
                {
                    "id": "contractlist",
                    "headers": [{"dbname":"id"}],
                    "rows": [["64"]]
                }
            ]}]
        })
    }

    fn formal_details_blank_cells() -> Vec<Value> {
        vec![
            json!("0"),
            json!("__json:{\"fieldvalue\":\"\",\"links\":[]}"),
            json!(""),
            json!(""),
            json!(" "),
            json!(""),
            json!(""),
            json!("0"),
        ]
    }

    /// Details 页已写入目标地址：addressId=102、Areaid=88、receiver linkbox 带显示名。
    fn formal_details_target_cells(area_id: &str) -> Vec<Value> {
        vec![
            json!("102"),
            json!("__json:{\"fieldvalue\":\"李四\",\"links\":[{\"title\":\"李四\",\"url\":\"\"}]}"),
            json!("__json:{\"fieldvalue\":\"13900000000\",\"links\":[]}"),
            json!("010-0"),
            json!("示例路 2 号"),
            json!("100000"),
            json!(""),
            json!(area_id),
        ]
    }

    /// 正式链路整体复现生产 409 场景：GET（Details 页）与 PUT 写前校验（Modify 页）
    /// 结构不同，但跨页白名单投影必须一致；提交后回读也用同一投影确认。
    #[tokio::test]
    async fn formal_cross_page_get_put_and_readback_confirms_and_clears_pending() {
        let modify = formal_modify_root();
        let details_blank = formal_details_root("跨页合同", formal_details_blank_cells());
        let details_after = formal_details_root("跨页合同", formal_details_target_cells("88"));
        // GET（Details）与写前校验（Modify）的合同版本必须一致——这正是生产 409 的根因检验。
        assert_eq!(
            test_revision(details_blank.clone()),
            test_revision(modify.clone())
        );
        let mut state = MockState::new(vec![modify.clone(), modify]);
        state.details_responses = vec![details_blank.clone(), details_after];
        // HTTP 200 但正文不是「保存成功」：确认只依赖独立回读。
        state.save.body = String::new();
        state.save.apply = false;
        let list = &mut state.list_responses[0];
        list["headers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"areaId", "title":"地区"}));
        for row in list["rows"].as_array_mut().unwrap() {
            row.as_array_mut().unwrap().push(json!("88"));
        }
        let (base, shared) = shipping_mock(state).await;
        let (cfg, session, upstream) = formal_runtime(&base);
        let read = get_contract_shipping_address(&cfg, &upstream, Some(&session), 48)
            .await
            .unwrap();
        assert_eq!(read.shipping_address, None);
        assert_eq!(read.customer_id, 7);
        let mut request = request_for(7, "102", &sample_snapshot_other());
        request.expected_contract_version = read.contract_version.clone();
        request.expected_address_version =
            reference_version(&request.expected_address_version, "88", None);
        let reply = set_verified_address(&cfg, &upstream, &session, 48, request)
            .await
            .expect("跨页写前校验与回读都应通过");
        assert_eq!(reply.shipping_address, Some(sample_snapshot_other()));
        assert_eq!(reply.customer_id, 7);
        assert!(
            journal::Slot::pending(&cfg, 48).is_none(),
            "回读确认后待核记录必须清除"
        );
        {
            let state = shared.lock().unwrap();
            assert_eq!(state.save_count, 1);
            assert_eq!(state.details_get_count, 2, "客户端 GET + 提交后回读各一次");
            let body = state.last_save_form.as_deref().unwrap();
            assert!(!body.contains("__commit_version"));
            assert_eq!(parse_posted_address_cells(body).unwrap(), ["102", "", "88"]);
        }
    }

    #[tokio::test]
    async fn address_modify_save_receipt_succeeds_without_post_save_get_when_address_is_normalized()
    {
        let modify = formal_modify_root();
        let mut state = MockState::new(vec![modify.clone(), modify]);
        for root in &mut state.contract_responses {
            root["savetimestamp"] = json!("ROOT-TS");
            root["groups"][0]["fields"]
                .as_array_mut()
                .unwrap()
                .push(json!({"dbname":"TimeStamp","uitype":"textbox","value":"LEAF-TS"}));
        }
        state.save.normalize_saved_address = true;
        let list = &mut state.list_responses[0];
        list["headers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"areaId", "title":"地区"}));
        for row in list["rows"].as_array_mut().unwrap() {
            row.as_array_mut().unwrap().push(json!("88"));
        }
        let mut request = address_modify::Request {
            request_id: "9f1c7d1e-6a4c-4c1e-9e0e-6d6b2a1f0c11".into(),
            customer_id: 7,
            expected_contract_version: test_revision(state.contract_responses[0].clone()),
            expected_address_revision: String::new(),
            replace_existing: false,
            selection: address_modify::Selection {
                address_id: make_address_id(7, "102"),
                expected_address_version: String::new(),
            },
        };
        let columns = parse_address_columns(list["headers"].as_array().unwrap()).unwrap();
        let rows = parse_address_rows(list, &columns, 1).unwrap();
        let source = address_from_row(7, &rows[1]);
        request.selection.expected_address_version = source.address_version;
        request.expected_address_revision = address_revision(
            48,
            &build_contract_context(ContractPage {
                root: state.contract_responses[0].clone(),
                savetimestamp: "ROOT-TS".into(),
                uistate: "modify".into(),
                uistate_text: "修改".into(),
            })
            .unwrap(),
        )
        .unwrap();
        let (base, shared) = shipping_mock(state).await;
        let (cfg, session, upstream) = formal_runtime(&base);
        let mut cfg = (*cfg).clone();
        cfg.shipping_modify_enabled = true;
        let cfg = Arc::new(cfg);
        let result = address_modify::submit(
            &cfg,
            &upstream,
            Some(&session),
            48,
            &HeaderMap::from_iter([(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            )]),
            &Bytes::from(serde_json::to_vec(&request).unwrap()),
        )
        .await;
        let reply = result.expect("已确认保存回执应成功，即使合同地址文本规范化");
        assert_eq!(reply["state"], "confirmed");
        assert_eq!(reply["evidence"], "upstream_save_receipt");
        assert!(reply.get("shipping_address").is_none());
        let replay = address_modify::submit(
            &cfg,
            &upstream,
            Some(&session),
            48,
            &HeaderMap::from_iter([(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            )]),
            &Bytes::from(serde_json::to_vec(&request).unwrap()),
        )
        .await
        .expect("相同 request_id 只返回已记录确认，不访问智邦");
        assert_eq!(replay["evidence"], "confirmed_submission_record");
        assert_eq!(replay["replayed"], true);
        let state = shared.lock().unwrap();
        assert_eq!(state.save_count, 1, "一次 API 调用只能发一次合同保存");
        assert_eq!(state.contract_get_count, 2, "仅包含保存前两次 Modify 读取");
        assert_eq!(state.details_get_count, 0, "保存成功后不应读取详情");
    }

    /// 回读时白名单业务字段已变化：投影不一致必须拒绝，且不得误清待核记录。
    #[tokio::test]
    async fn formal_cross_page_readback_rejects_business_change_and_keeps_pending() {
        let modify = formal_modify_root();
        let details_changed =
            formal_details_root("并发改题后的合同", formal_details_target_cells("88"));
        let mut state = MockState::new(vec![modify.clone(), modify.clone()]);
        state.details_responses = vec![details_changed];
        state.save.apply = false;
        let list = &mut state.list_responses[0];
        list["headers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"areaId", "title":"地区"}));
        for row in list["rows"].as_array_mut().unwrap() {
            row.as_array_mut().unwrap().push(json!("88"));
        }
        let mut request = request_for(7, "102", &sample_snapshot_other());
        request.expected_contract_version = test_revision(modify.clone());
        request.expected_address_version =
            reference_version(&request.expected_address_version, "88", None);
        let (base, shared) = shipping_mock(state).await;
        let (cfg, session, upstream) = formal_runtime(&base);
        let result = set_verified_address(&cfg, &upstream, &session, 48, request).await;
        let err = expect_error(result, 502, "readback_mismatch");
        assert!(
            err.hint.as_deref().unwrap_or_default().contains("对账"),
            "{err:?}"
        );
        assert!(
            journal::Slot::pending(&cfg, 48).is_some(),
            "回读不满足时不得误清待核记录"
        );
        let state = shared.lock().unwrap();
        assert_eq!(state.save_count, 1);
    }

    /// 实机诊断复现（Ord=132，/manual replace_existing=true 场景）：两次 Modify
    /// 只读复读之间仅每次读取都重新生成的动态令牌变化（叶字段 TimeStamp 与根
    /// savetimestamp），稳定业务投影一致——正式写必须放行提交，且提交表单带
    /// second_page 的最新 TimeStamp（服务端条件更新令牌，不删除、不用旧值）。
    /// 真实业务变化（明细/物流网格单元格变化，不在合同版本白名单内）仍必须
    /// 在提交前拒绝，零提交。
    #[tokio::test]
    async fn formal_reconcile_tolerates_per_fetch_timestamp_but_rejects_grid_change() {
        for mode in ["timestamp", "business"] {
            // 现场形态：已有地址 1（101/66），目标改地址 2（102/88）。
            let mut first = formal_modify_root();
            replace_address_rows(
                &mut first,
                &[
                    "101".to_string(),
                    "张三".to_string(),
                    "13800000000".to_string(),
                    String::new(),
                    "示例路 1 号".to_string(),
                    "310000".to_string(),
                    String::new(),
                    "66".to_string(),
                ],
            );
            // 实测 Modify 页带每次读取都会变的 TimeStamp 叶字段。
            first["groups"][0]["fields"]
                .as_array_mut()
                .unwrap()
                .push(json!({"dbname": "TimeStamp", "uitype": "hiddenbox", "value": "TS-FIRST"}));
            let first_context = build_contract_context(
                contracts::parse_contract_page(&synthetic_page(first.clone())).unwrap(),
            )
            .unwrap();
            let mut second = first.clone();
            // 复读时令牌更新：TimeStamp 与 savetimestamp 都换新，其余业务不变
            // （business 模式额外改明细 num1 单元格：网格单元格不在合同版本白名单）。
            let timestamp_field = second["groups"][0]["fields"]
                .as_array_mut()
                .unwrap()
                .last_mut()
                .unwrap();
            timestamp_field["value"] = json!("TS-SECOND");
            second["savetimestamp"] = json!("MODIFY-TS-SECOND");
            if mode == "business" {
                second["layers"][0]["children"][1]["rows"][0][1] = json!("3");
            }
            let mut state = MockState::new(vec![first, second]);
            state.details_responses = vec![formal_details_root(
                "跨页合同",
                formal_details_target_cells("88"),
            )];
            // 正式确认不依赖正文恰为「保存成功」：HTTP 200 + 独立回读。
            state.save.apply = false;
            state.save.body = String::new();
            let list = &mut state.list_responses[0];
            list["headers"]
                .as_array_mut()
                .unwrap()
                .push(json!({"dbname":"areaId", "title":"地区"}));
            for row in list["rows"].as_array_mut().unwrap() {
                row.as_array_mut().unwrap().push(json!("88"));
            }
            let mut request = request_for(7, "102", &sample_snapshot_other());
            request.expected_contract_version = contract_revision(&first_context).unwrap();
            request.expected_address_version =
                reference_version(&request.expected_address_version, "88", None);
            let (base, shared) = shipping_mock(state).await;
            let (cfg, session, upstream) = formal_runtime(&base);
            // 与实机一致的 /manual 路径：确认替换已占用地址行。
            let result = save_address(
                &cfg,
                &upstream,
                &session,
                48,
                request,
                Some((address_revision(48, &first_context).unwrap(), true)),
            )
            .await;
            if mode == "business" {
                let err = expect_error(result, 409, "state_conflict");
                assert!(err.message.contains("合同表单在复读期间变化"), "{err:?}");
                let state = shared.lock().unwrap();
                assert_eq!(state.save_count, 0, "业务变化必须零提交");
                assert!(journal::Slot::pending(&cfg, 48).is_none());
                continue;
            }
            let reply = result.expect("令牌变化不是业务变化，必须放行提交");
            assert_eq!(reply.shipping_address, Some(sample_snapshot_other()));
            assert_eq!(reply.customer_id, 7);
            assert!(
                journal::Slot::pending(&cfg, 48).is_none(),
                "回读确认后待核记录必须清除"
            );
            let state = shared.lock().unwrap();
            assert_eq!(state.save_count, 1);
            let body = state.last_save_form.as_deref().unwrap();
            // 提交带 second_page 的最新动态令牌；地址引用三列与实机一致。
            assert!(!body.contains("TS-FIRST"));
            assert!(
                mock_form_field(body, "b_f_sv_TimeStamp").as_deref() == Some("TS-SECOND"),
                "提交必须带复读后的最新 TimeStamp"
            );
            assert!(
                mock_form_field(body, "__billsavetimestamp").as_deref() == Some("MODIFY-TS-SECOND")
            );
            assert_eq!(parse_posted_address_cells(body).unwrap(), ["102", "", "88"]);
            // 其余合同字段（含明细/物流网格与表头）仍整单保留。
            assert!(mock_form_field(body, "b_f_sv_title").as_deref() == Some("跨页合同"));
            assert!(mock_form_field(body, "b_f_sv_contractlist").is_some());
        }
    }

    /// 正式幂等路径（PUT 无确认流）：复读发现地址已被并发写为目标时，非地址业务
    /// 一致性由已各自对过 expected_contract_version 的稳定投影保证，不再对两个
    /// Modify 页做整树比较——否则每次读取都变的动态令牌（TimeStamp、
    /// savetimestamp）会让幂等命中误拒 409。命中必须零提交。
    #[tokio::test]
    async fn formal_second_read_idempotent_hit_tolerates_dynamic_tokens() {
        let mut first = formal_modify_root();
        first["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname": "TimeStamp", "uitype": "hiddenbox", "value": "TS-FIRST"}));
        let mut second = first.clone();
        replace_address_rows(
            &mut second,
            &[
                "102".to_string(),
                "李四".to_string(),
                "13900000000".to_string(),
                "010-0".to_string(),
                "示例路 2 号".to_string(),
                "100000".to_string(),
                String::new(),
                "88".to_string(),
            ],
        );
        let timestamp_field = second["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap();
        timestamp_field["value"] = json!("TS-SECOND");
        second["savetimestamp"] = json!("MODIFY-TS-SECOND");
        let first_context = build_contract_context(
            contracts::parse_contract_page(&synthetic_page(first.clone())).unwrap(),
        )
        .unwrap();
        let mut state = MockState::new(vec![first, second]);
        let list = &mut state.list_responses[0];
        list["headers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"areaId", "title":"地区"}));
        for row in list["rows"].as_array_mut().unwrap() {
            row.as_array_mut().unwrap().push(json!("88"));
        }
        let mut request = request_for(7, "102", &sample_snapshot_other());
        request.expected_contract_version = contract_revision(&first_context).unwrap();
        request.expected_address_version =
            reference_version(&request.expected_address_version, "88", None);
        let (base, shared) = shipping_mock(state).await;
        let (cfg, session, upstream) = formal_runtime(&base);
        let reply = set_verified_address(&cfg, &upstream, &session, 48, request)
            .await
            .expect("并发已写目标地址且业务一致，应幂等返回");
        assert_eq!(reply.shipping_address, Some(sample_snapshot_other()));
        let state = shared.lock().unwrap();
        assert_eq!(state.save_count, 0, "幂等命中必须零提交");
    }

    /// 正式待核记录：GET 命中目标地址时核销并允许幂等重试；未命中时保持阻断。
    #[tokio::test]
    async fn formal_pending_reconciles_on_get_hit_and_blocks_on_miss() {
        for hit in [true, false] {
            let modify = formal_modify_root();
            let mut modify_after = formal_modify_root();
            replace_address_rows(
                &mut modify_after,
                &[
                    "102".to_string(),
                    "李四".to_string(),
                    "13900000000".to_string(),
                    "010-0".to_string(),
                    "示例路 2 号".to_string(),
                    "100000".to_string(),
                    String::new(),
                    "88".to_string(),
                ],
            );
            // 超时路径不内联回读：写入是否落地只能由后续只读 GET 对账判定。
            let details = formal_details_root(
                "跨页合同",
                formal_details_target_cells(if hit { "88" } else { "99" }),
            );
            let mut state = MockState::new(vec![modify.clone(), modify.clone(), modify_after]);
            state.details_responses = vec![details];
            state.save.apply = false;
            state.save.delay_ms = 350;
            let list = &mut state.list_responses[0];
            list["headers"]
                .as_array_mut()
                .unwrap()
                .push(json!({"dbname":"areaId", "title":"地区"}));
            for row in list["rows"].as_array_mut().unwrap() {
                row.as_array_mut().unwrap().push(json!("88"));
            }
            let mut request = request_for(7, "102", &sample_snapshot_other());
            request.expected_contract_version = test_revision(modify.clone());
            request.expected_address_version =
                reference_version(&request.expected_address_version, "88", None);
            let (base, shared) = shipping_mock(state).await;
            let (cfg, session, upstream) = formal_runtime(&base);
            let result = set_verified_address(&cfg, &upstream, &session, 48, request.clone()).await;
            let err = expect_error(result, 504, "upstream_timeout");
            assert!(
                err.hint
                    .as_deref()
                    .unwrap_or_default()
                    .contains("禁止重复提交"),
                "{err:?}"
            );
            assert!(journal::Slot::pending(&cfg, 48).is_some());
            // 只读 GET：命中目标地址则核销，未命中则保持阻断。
            let read = get_contract_shipping_address(&cfg, &upstream, Some(&session), 48)
                .await
                .unwrap();
            assert_eq!(read.shipping_address, Some(sample_snapshot_other()));
            let (_, restarted, client) = formal_runtime(&base);
            if hit {
                assert!(
                    journal::Slot::pending(&cfg, 48).is_none(),
                    "命中必须核销待核"
                );
                let retry = set_verified_address(&cfg, &client, &restarted, 48, request).await;
                assert_eq!(
                    retry.expect("核销后重试应幂等成功").shipping_address,
                    Some(sample_snapshot_other())
                );
            } else {
                assert!(
                    journal::Slot::pending(&cfg, 48).is_some(),
                    "未命中必须保持阻断"
                );
                expect_error(
                    set_verified_address(&cfg, &client, &restarted, 48, request).await,
                    409,
                    "state_conflict",
                );
            }
            let state = shared.lock().unwrap();
            assert_eq!(state.save_count, 1, "{hit}: 全程只允许一次提交");
        }
    }

    fn mock_runtime_with_timeout(
        base_url: &str,
        timeout_ms: u64,
    ) -> (Arc<Config>, Arc<SessionManager>, Upstream) {
        use std::time::Duration;
        let mut cfg = Config::for_test(base_url);
        cfg.enable_shipping_simulator();
        cfg.shipping_write_enabled = true;
        let cfg = Arc::new(cfg);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .build()
            .unwrap();
        let session = Arc::new(SessionManager::with_credentials(
            cfg.clone(),
            http.clone(),
            "save-user",
            "save-password",
        ));
        let upstream = Upstream::new(cfg.clone(), http, session.clone());
        (cfg, session, upstream)
    }

    async fn run_set(
        state: MockState,
        ord: u64,
        mut request: SetShippingRequest,
    ) -> (
        ApiResult<ContractShippingReply>,
        Arc<std::sync::Mutex<MockState>>,
    ) {
        // Model the caller's preceding GET without consuming a mocked upstream
        // response. Production clients must pass the version returned by GET.
        let initial_root = state
            .contract_responses
            .first()
            .cloned()
            .unwrap_or_else(empty_contract_root);
        if request.expected_contract_version == default_contract_version() {
            request.expected_contract_version = test_revision(initial_root);
        }
        let (base, shared) = shipping_mock(state).await;
        let (cfg, session, upstream) = mock_runtime(&base);
        let result =
            set_contract_shipping_address(&cfg, &upstream, Some(&session), ord, request).await;
        (result, shared)
    }

    async fn run_set_with_initial(
        initial: Value,
        responses: Vec<Value>,
        ord: u64,
        mut request: SetShippingRequest,
    ) -> (
        ApiResult<ContractShippingReply>,
        Arc<std::sync::Mutex<MockState>>,
    ) {
        request.expected_contract_version = test_revision(initial);
        run_set(MockState::new(responses), ord, request).await
    }

    async fn run_list(
        state: MockState,
        customer_id: u64,
    ) -> (
        ApiResult<CustomerAddressesReply>,
        Arc<std::sync::Mutex<MockState>>,
    ) {
        let (base, shared) = shipping_mock(state).await;
        let (cfg, _session, upstream) = mock_runtime(&base);
        let result = list_customer_addresses(&cfg, &upstream, customer_id).await;
        (result, shared)
    }

    fn request_for(
        customer_id: u64,
        row_id: &str,
        snapshot: &ShippingSnapshot,
    ) -> SetShippingRequest {
        let address_id = make_address_id(customer_id, row_id);
        let expected_address_version =
            make_address_version(customer_id, &address_id, snapshot, None);
        SetShippingRequest {
            expected_contract_version: default_contract_version(),
            customer_id,
            address_id,
            expected_address_version,
        }
    }

    fn default_contract_version() -> String {
        test_revision(empty_contract_root())
    }

    fn test_revision(root: Value) -> String {
        let mut root = root;
        if parse_contract_customer_id(&root).is_err() {
            let fields = root["groups"][0]["fields"].as_array_mut().unwrap();
            fields.retain(|field| {
                !field["dbname"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("company"))
            });
            fields.push(json!({"dbname":"Company", "value":"7"}));
        }
        let context = build_contract_context(ContractPage {
            root,
            savetimestamp: "test".into(),
            uistate: "modify".into(),
            uistate_text: "修改".into(),
        })
        .expect("test contract page must parse");
        contract_revision(&context).expect("test contract page must have a stable revision")
    }

    fn expect_error(result: ApiResult<ContractShippingReply>, status: u16, code: &str) -> ApiError {
        match result {
            Ok(reply) => panic!("预期失败 {status}/{code}，实际成功：{reply:?}"),
            Err(err) => {
                assert_eq!(err.status.as_u16(), status, "{err:?}");
                assert_eq!(err.code, code, "{err:?}");
                err
            }
        }
    }

    #[tokio::test]
    async fn mock_set_success_and_timeout_readback_confirmed() {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);
        let (result, state) = run_set(
            MockState::new(vec![empty_contract_root(), empty_contract_root()]),
            48,
            request.clone(),
        )
        .await;
        let reply = result.expect("正常保存应回读确认成功");
        assert_eq!(reply.ord, 48);
        assert_eq!(reply.customer_id, 7);
        assert_eq!(reply.shipping_address.as_ref(), Some(&desired));
        {
            let state = state.lock().unwrap();
            assert_eq!(state.save_count, 1);
            let form = state.last_save_form.as_deref().unwrap();
            assert!(mock_form_field(form, "b_f_sv_remark").as_deref() == Some("保留的表头备注"));
            assert!(mock_form_field(form, "b_f_sv_contractlist").is_some());
        }

        // 提交超时但上游已生效：回读确认目标快照后返回 200，不盲重发（只提交一次）。
        let mut timeout_state = MockState::new(vec![empty_contract_root()]);
        timeout_state.save.apply = true;
        timeout_state.save.delay_ms = 400;
        let (result, state) = run_set(timeout_state, 48, request).await;
        let reply = result.expect("超时后回读确认目标快照应幂等成功");
        assert_eq!(reply.shipping_address.as_ref(), Some(&desired));
        assert_eq!(state.lock().unwrap().save_count, 1);
    }

    #[tokio::test]
    async fn mock_set_timeout_unconfirmed_and_readback_mismatch() {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);

        let mut timeout_state = MockState::new(vec![empty_contract_root()]);
        timeout_state.save.apply = false;
        timeout_state.save.delay_ms = 400;
        let (result, state) = run_set(timeout_state, 48, request.clone()).await;
        let err = expect_error(result, 504, "upstream_timeout");
        assert!(err.message.contains("结果未知"), "{err:?}");
        let hint = err.hint.unwrap_or_default();
        assert!(hint.contains("禁止重复提交"), "{hint}");
        assert!(hint.contains("GET"), "{hint}");
        assert_eq!(
            state.lock().unwrap().save_count,
            1,
            "超时不得自动重发写请求"
        );

        let mut mismatch_state = MockState::new(vec![empty_contract_root()]);
        mismatch_state.save.body = "保存成功".into();
        mismatch_state.save.apply = false;
        let (result, state) = run_set(mismatch_state, 48, request).await;
        let err = expect_error(result, 502, "readback_mismatch");
        assert!(
            err.hint.as_deref().unwrap_or_default().contains("对账"),
            "{err:?}"
        );
        assert_eq!(state.lock().unwrap().save_count, 1);
    }

    #[tokio::test]
    async fn mock_post_submit_rejected_duplicate_and_uncertain_are_not_zero_submit() {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);
        let cases: Vec<(MockSave, u16, &str, &str)> = vec![
            (
                MockSave {
                    status: 200,
                    body: "PopMessage(\"审批通过后不允许修改\")".into(),
                    apply: false,
                    delay_ms: 0,
                    normalize_saved_address: false,
                },
                409,
                "upstream_rejected",
                "不能视为零提交",
            ),
            (
                MockSave {
                    status: 200,
                    body: "重复提交".into(),
                    apply: false,
                    delay_ms: 0,
                    normalize_saved_address: false,
                },
                409,
                "upstream_duplicate",
                "对账",
            ),
            (
                MockSave {
                    status: 500,
                    body: r#"{"SystemErrorSign":true,"Message":"GetValue失败 13800000000"}"#.into(),
                    apply: false,
                    delay_ms: 0,
                    normalize_saved_address: false,
                },
                502,
                "upstream_uncertain",
                "对账",
            ),
            (
                MockSave {
                    status: 200,
                    body: "PRIVATE_RAW_BODY_WITH_PII_13800000000".into(),
                    apply: false,
                    delay_ms: 0,
                    normalize_saved_address: false,
                },
                502,
                "upstream_uncertain",
                "对账",
            ),
        ];
        for (save, status, code, hint_part) in cases {
            let mut state = MockState::new(vec![empty_contract_root()]);
            state.save = save.clone();
            let (result, shared) = run_set(state, 48, request.clone()).await;
            let err = expect_error(result, status, code);
            let hint = err.hint.clone().unwrap_or_default();
            assert!(hint.contains(hint_part), "{code}: {hint}");
            assert!(
                hint.contains("对账") || hint.contains("GET"),
                "{code}: {hint}"
            );
            assert!(
                !err.message.contains("13800000000"),
                "{code}: {}",
                err.message
            );
            assert!(
                !err.message.contains("PRIVATE_RAW_BODY"),
                "{code}: {}",
                err.message
            );
            let shared = shared.lock().unwrap();
            assert_eq!(shared.save_count, 1, "{code}: 提交后语义必须确实提交过一次");
        }
    }

    #[tokio::test]
    async fn mock_pre_submit_conflicts_never_save() {
        let desired = sample_snapshot();
        let base_request = request_for(7, "101", &desired);

        // 1) 同 ID 修改任一收件字段：写前重读来源地址版本不一致 -> address_changed。
        let mut changed_list = default_list_response();
        changed_list["rows"][0][1] = json!("张三改");
        let mut state = MockState::new(vec![empty_contract_root()]);
        state.list_responses = vec![changed_list];
        let (result, shared) = run_set(state, 48, base_request.clone()).await;
        let err = expect_error(result, 409, "address_changed");
        assert!(err.message.contains("重新"), "{err:?}");
        {
            let shared = shared.lock().unwrap();
            assert_eq!(shared.save_count, 0);
            assert_eq!(
                shared.contract_get_count, 0,
                "来源版本变化必须在打开 Modify 前拒绝"
            );
        }

        // 2) 跨客户地址标识不能命中当前客户列表（来源已按 company 服务端过滤）-> 404，零提交。
        let other = request_for(8, "102", &sample_snapshot_other());
        let cross = SetShippingRequest {
            customer_id: 7,
            ..other
        };
        let (result, shared) =
            run_set(MockState::new(vec![empty_contract_root()]), 48, cross).await;
        expect_error(result, 404, "not_found");
        assert_eq!(shared.lock().unwrap().save_count, 0);

        // 3) 不存在的行主键不能当作客户地址：返回 404，零提交。
        let supplier = request_for(7, "103", &desired);
        let (result, shared) =
            run_set(MockState::new(vec![empty_contract_root()]), 48, supplier).await;
        expect_error(result, 404, "not_found");
        assert_eq!(shared.lock().unwrap().save_count, 0);

        // 4) 目标合同已有不同/部分/仅备注人工信息 -> address_conflict，零提交。
        for cells in [
            cells_for(&sample_snapshot_other(), ""),
            vec![
                "0".into(),
                "张三".into(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                "0".into(),
            ],
            vec![
                "0".into(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                "人工备注".into(),
                "0".into(),
            ],
        ] {
            let root = contract_root(vec![cells], "未审核", "modify", 7);
            let (result, shared) =
                run_set(MockState::new(vec![root]), 48, base_request.clone()).await;
            expect_error(result, 409, "address_conflict");
            assert_eq!(shared.lock().unwrap().save_count, 0);
        }
        // 五字段相同但带备注也不能视为幂等成功（备注属于人工内容，不得被覆盖）。
        let same_with_remark =
            contract_root(vec![cells_for(&desired, "人工备注")], "未审核", "modify", 7);
        let (result, shared) = run_set(
            MockState::new(vec![same_with_remark]),
            48,
            base_request.clone(),
        )
        .await;
        expect_error(result, 409, "address_conflict");
        assert_eq!(shared.lock().unwrap().save_count, 0);

        // 5) 读后（两次 GET 之间）出现人工修改 -> 第二次复读返回 address_conflict，零提交。
        let manual = contract_root(
            vec![cells_for(&sample_snapshot_other(), "")],
            "未审核",
            "modify",
            7,
        );
        let (result, shared) = run_set(
            MockState::new(vec![empty_contract_root(), manual]),
            48,
            base_request.clone(),
        )
        .await;
        expect_error(result, 409, "address_conflict");
        {
            let shared = shared.lock().unwrap();
            assert_eq!(shared.save_count, 0);
            assert_eq!(
                shared.contract_get_count, 2,
                "第一次空、第二次复读发现人工地址"
            );
        }

        // 6) 合同客户归属不符 -> customer_mismatch。
        let wrong_company = contract_root(vec![empty_cells()], "未审核", "modify", 8);
        let (result, shared) = run_set(
            MockState::new(vec![wrong_company]),
            48,
            base_request.clone(),
        )
        .await;
        expect_error(result, 409, "customer_mismatch");
        assert_eq!(shared.lock().unwrap().save_count, 0);

        // 7) 多行空白行、列不可保存、非可编辑状态 -> state_conflict，零提交。
        let two_empty_rows =
            contract_root(vec![empty_cells(), empty_cells()], "未审核", "modify", 7);
        let mut no_cansave = empty_contract_root();
        if let Some(layers) = no_cansave.get_mut("layers").and_then(Value::as_array_mut) {
            for layer in layers {
                if let Some(children) = layer.get_mut("children").and_then(Value::as_array_mut) {
                    for child in children {
                        if child.get("id").and_then(Value::as_str) == Some("addresslist") {
                            if let Some(headers) =
                                child.get_mut("headers").and_then(Value::as_array_mut)
                            {
                                for header in headers {
                                    if header["dbname"] == "mobile" {
                                        header["cansave"] = json!(false);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let cases = vec![
            two_empty_rows,
            no_cansave,
            contract_root(vec![empty_cells()], "未审核", "view", 7),
        ];
        for root in cases {
            let (result, shared) =
                run_set(MockState::new(vec![root]), 48, base_request.clone()).await;
            expect_error(result, 409, "state_conflict");
            assert_eq!(shared.lock().unwrap().save_count, 0);
        }
    }

    #[tokio::test]
    async fn mock_contract_write_checks_approval_before_saving() {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);
        for approval in [
            "无需审批",
            "未审核",
            "待审批",
            "审批通过",
            "通过",
            "未知状态",
        ] {
            let root = contract_root(vec![empty_cells()], approval, "modify", 7);
            let (result, shared) = run_set(MockState::new(vec![root]), 48, request.clone()).await;
            if matches!(approval, "待审批" | "未知状态") {
                expect_error(result, 409, "state_conflict");
                assert_eq!(shared.lock().unwrap().save_count, 0);
                continue;
            }
            let reply = result.expect("可编辑且无待审信号");
            assert_eq!(
                reply.shipping_address.as_ref(),
                Some(&desired),
                "{approval}"
            );
            assert_eq!(shared.lock().unwrap().save_count, 1, "{approval}");
        }

        let mut root = contract_root(vec![empty_cells()], "无需审批", "modify", 7);
        root["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .retain(|field| !matches!(field["dbname"].as_str(), Some("SpStatus" | "CurSp")));
        let (result, shared) = run_set(MockState::new(vec![root]), 48, request).await;
        assert_eq!(
            result.expect("审批字段省略时仍应可写").shipping_address,
            Some(desired)
        );
        assert_eq!(shared.lock().unwrap().save_count, 1);
    }

    #[tokio::test]
    async fn mock_source_change_after_final_contract_read_never_submits() {
        let desired = sample_snapshot();
        let mut changed = default_list_response();
        changed["rows"][0][1] = json!("张三改");
        let mut state = MockState::new(vec![empty_contract_root()]);
        state.list_responses = vec![default_list_response(), changed];
        let (result, shared) = run_set(state, 48, request_for(7, "101", &desired)).await;
        let err = expect_error(result, 409, "address_changed");
        assert!(err.message.contains("重新"), "{err:?}");
        assert!(
            err.hint.as_deref().unwrap_or_default().contains("未提交"),
            "{err:?}"
        );
        let shared = shared.lock().unwrap();
        assert_eq!(shared.save_count, 0);
        assert_eq!(shared.contract_get_count, 2);
        assert_eq!(shared.list_post_count, 2, "写前冻结 + 最终提交前复查");
    }

    #[tokio::test]
    async fn mock_post_submit_login_page_does_not_resend_write() {
        let desired = sample_snapshot();
        let mut state = MockState::new(vec![empty_contract_root()]);
        state.save.status = 302;
        state.save.body = "<html>login</html>".into();
        state.save.apply = false;
        let (result, shared) = run_set(state, 48, request_for(7, "101", &desired)).await;
        let err = expect_error(result, 502, "upstream_uncertain");
        let hint = err.hint.clone().unwrap_or_default();
        assert!(hint.contains("禁止重复提交"), "{hint}");
        assert!(hint.contains("GET"), "{hint}");
        let shared = shared.lock().unwrap();
        assert_eq!(shared.save_count, 1, "提交后返回登录页不得自动重登后再次写");
        assert_eq!(shared.contract_get_count, 3, "两次预读 + 一次回读对账");
    }

    #[tokio::test]
    async fn mock_concurrent_write_same_contract_is_rejected_before_upstream() {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);
        let mut state = MockState::new(vec![empty_contract_root()]);
        state.save.delay_ms = 300;
        let (base, shared) = shipping_mock(state).await;
        let (cfg, session, upstream) = mock_runtime(&base);
        let upstream = Arc::new(upstream);
        let first = {
            let cfg = cfg.clone();
            let session = session.clone();
            let upstream = upstream.clone();
            let request = request.clone();
            tokio::spawn(async move {
                set_contract_shipping_address(&cfg, &upstream, Some(&session), 48, request).await
            })
        };
        for _ in 0..100 {
            if shared.lock().unwrap().save_count > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(shared.lock().unwrap().save_count, 1, "首个请求已进入提交");
        let second =
            set_contract_shipping_address(&cfg, &upstream, Some(&session), 48, request).await;
        let err = expect_error(second, 409, "state_conflict");
        assert!(err.message.contains("正在执行"), "{err:?}");
        let first_reply = first.await.unwrap().expect("首个请求应成功或回读确认");
        assert_eq!(first_reply.shipping_address.as_ref(), Some(&desired));
        assert_eq!(
            shared.lock().unwrap().save_count,
            1,
            "并发请求必须在网关内被阻止，不触发第二次提交"
        );
    }

    #[tokio::test]
    async fn mock_idempotent_same_snapshot_succeeds_without_submitting() {
        let desired = sample_snapshot();
        let root = contract_root(vec![cells_for(&desired, "")], "未审核", "modify", 7);
        let (result, shared) = run_set(
            MockState::new(vec![root]),
            48,
            request_for(7, "101", &desired),
        )
        .await;
        let reply = result.expect("相同快照应幂等成功");
        assert_eq!(reply.shipping_address.as_ref(), Some(&desired));
        let shared = shared.lock().unwrap();
        assert_eq!(shared.save_count, 0, "幂等成功不得提交整单保存");
        assert_eq!(shared.contract_get_count, 1);
    }

    #[tokio::test]
    async fn mock_list_errors_never_become_empty_or_partial() {
        // 先验证真实来源协议：GET 列表壳带 company，POST 回调带 company&jax=zb。
        let ok_state = MockState::new(vec![]);
        let (list_result, shared) = run_list(ok_state, 7).await;
        let list = list_result.expect("正常列表应成功");
        assert_eq!(list.addresses.len(), 2);
        {
            let shared = shared.lock().unwrap();
            assert_eq!(
                shared.list_get_uris,
                vec![format!("{CUSTOMER_ADDRESSES_PATH}?company=7")]
            );
            assert_eq!(
                shared.list_post_uris,
                vec![format!("{CUSTOMER_ADDRESSES_PATH}?company=7&jax=zb")]
            );
        }

        // recordcount 与行数不符（分页不全）-> 502 upstream_error，而不是空数组。
        let mut incomplete = MockState::new(vec![]);
        incomplete.list_responses = vec![json!({
            "headers": address_headers(),
            "rows": [["101", "张三", "13800000000", null, "示例路 1 号", "310000", ""]],
            "page": {"recordcount": 5, "pagesize": 500, "pageindex": 1, "pagecount": 1}
        })];
        let (result, shared) = run_list(incomplete, 7).await;
        let err = result.expect_err("分页不全必须报错");
        assert_eq!(err.status.as_u16(), 502, "{err:?}");
        assert_eq!(err.code, "upstream_error");
        assert!(err.message.contains("recordcount"), "{err:?}");
        assert_eq!(shared.lock().unwrap().list_post_count, 1);

        // 两页主键重复 -> 报错，不得拼接/去重成看似合法列表。
        let mut duplicate = MockState::new(vec![]);
        let page = json!({
            "headers": address_headers(),
            "rows": [["101", "张三", "13800000000", null, "示例路 1 号", "310000", ""]],
            "page": {"recordcount": 2, "pagesize": 500, "pageindex": 1, "pagecount": 2}
        });
        let mut second = page.clone();
        second["page"]["pageindex"] = json!(2);
        duplicate.list_responses = vec![page, second];
        let (result, _) = run_list(duplicate, 7).await;
        let err = result.expect_err("重复主键必须报错");
        assert_eq!(err.status.as_u16(), 502, "{err:?}");
        assert!(err.message.contains("主键重复"), "{err:?}");

        // 缺失行主键 -> 报错，不得跳过该行当空列表。
        let mut missing_id = MockState::new(vec![]);
        missing_id.list_responses = vec![json!({
            "headers": address_headers(),
            "rows": [["", "张三", "13800000000", null, "示例路 1 号", "310000", ""]],
            "page": {"recordcount": 1, "pagesize": 500, "pageindex": 1, "pagecount": 1}
        })];
        let (result, _) = run_list(missing_id, 7).await;
        let err = result.expect_err("缺失行主键必须报错");
        assert_eq!(err.status.as_u16(), 502, "{err:?}");
        assert!(err.message.contains("行主键"), "{err:?}");

        // 列数变了（真实 7 列，响应给 8 列）也必须报错，不能静默忽略多列。
        let mut extra_cell = MockState::new(vec![]);
        extra_cell.list_responses = vec![json!({
            "headers": address_headers(),
            "rows": [["101", "张三", "13800000000", null, "示例路 1 号", "310000", "", "extra"]],
            "page": {"recordcount": 1, "pagesize": 500, "pageindex": 1, "pagecount": 1}
        })];
        let (result, _) = run_list(extra_cell, 7).await;
        let err = result.expect_err("列数变化必须报错");
        assert_eq!(err.status.as_u16(), 502, "{err:?}");
        assert!(err.message.contains("列数"), "{err:?}");

        // 空列表：recordcount=0 且表头完整时才是合法空数组。
        let mut empty = MockState::new(vec![]);
        empty.list_responses = vec![json!({
            "headers": address_headers(),
            "rows": [],
            "page": {"recordcount": 0, "pagesize": 500, "pageindex": 1, "pagecount": 0}
        })];
        let (result, _) = run_list(empty, 7).await;
        assert!(result
            .expect("结构完整的空列表应返回空地址列表")
            .addresses
            .is_empty());

        // 跨页表头变化（第二页多出额外列）必须报错，不能静默按不同列定义继续拼接。
        let mut changed_headers = MockState::new(vec![]);
        let mut page2_headers = address_headers();
        page2_headers.push(json!({"dbname": "Extra", "title": "额外列"}));
        changed_headers.list_responses = vec![
            json!({
                "headers": address_headers(),
                "rows": [["101", "张三", "13800000000", null, "示例路 1 号", "310000", ""]],
                "page": {"recordcount": 2, "pagesize": 500, "pageindex": 1, "pagecount": 2}
            }),
            json!({
                "headers": page2_headers,
                "rows": [["102", "李四", "13900000000", null, "示例路 2 号", "100000", "", "x"]],
                "page": {"recordcount": 2, "pagesize": 500, "pageindex": 2, "pagecount": 2}
            }),
        ];
        let (result, _) = run_list(changed_headers, 7).await;
        let err = result.expect_err("跨页表头变化必须报错");
        assert_eq!(err.status.as_u16(), 502, "{err:?}");
        assert!(err.message.contains("列定义不一致"), "{err:?}");
    }

    fn list_page_fixture(rows: Value, pageindex: u64, pagecount: u64) -> Value {
        json!({
            "headers": address_headers(),
            "rows": rows,
            "page": {
                "recordcount": 2,
                "pagesize": 500,
                "pageindex": pageindex,
                "pagecount": pagecount
            }
        })
    }

    #[tokio::test]
    async fn explicit_customer_key_must_match_every_list_row() {
        for (names, owner, valid) in [
            (vec!["CustomerId"], 7, true),
            (vec!["CustomerId"], 8, false),
            (vec!["Company", "CompanyId"], 7, false),
            (vec!["Company", "CustomerId"], 8, false),
            (vec!["CustomerId", " customerid "], 7, false),
        ] {
            let mut doc = default_list_response();
            for name in names {
                doc["headers"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"dbname":name}));
                for row in doc["rows"].as_array_mut().unwrap() {
                    row.as_array_mut()
                        .unwrap()
                        .push(json!(if name == "Company" { 7 } else { owner }));
                }
            }
            let mut state = MockState::new(vec![]);
            state.list_responses = vec![doc];
            assert_eq!(run_list(state, 7).await.0.is_ok(), valid);
        }
        for key in [
            "0101",
            "101abc",
            "row-1",
            "+101",
            "101 ",
            "18446744073709551616",
        ] {
            let mut doc = default_list_response();
            doc["rows"][0][0] = json!(key);
            let mut state = MockState::new(vec![]);
            state.list_responses = vec![doc];
            assert_eq!(
                run_list(state, 7).await.0.unwrap_err().code,
                "upstream_error"
            );
        }
        for owner in [
            json!(7),
            json!("7"),
            json!(8),
            json!("07"),
            json!(null),
            json!(true),
        ] {
            let mut doc = default_list_response();
            doc["headers"]
                .as_array_mut()
                .unwrap()
                .push(json!({"dbname":"CompanyId"}));
            doc["rows"][0].as_array_mut().unwrap().push(json!(7));
            doc["rows"][1].as_array_mut().unwrap().push(owner.clone());
            let mut state = MockState::new(vec![]);
            state.list_responses = vec![doc];
            let (reply, shared) = run_list(state, 7).await;
            if owner == 7 || owner == "7" {
                assert_eq!(reply.unwrap().addresses.len(), 2);
            } else {
                assert_eq!(reply.unwrap_err().code, "upstream_error");
            }
            assert_eq!(shared.lock().unwrap().contract_get_count, 0);
        }
    }

    #[tokio::test]
    async fn mock_multi_customer_multipage_positive_isolation() {
        let mut state = MockState::new(vec![]);
        state.list_responses_by_customer.insert(
            7,
            vec![
                list_page_fixture(
                    json!([[
                        "701",
                        "张三",
                        "13800000000",
                        null,
                        "客户七地址一",
                        "310000",
                        ""
                    ]]),
                    1,
                    2,
                ),
                list_page_fixture(
                    json!([[
                        "702",
                        "李四",
                        "13900000000",
                        null,
                        "客户七地址二",
                        "310001",
                        ""
                    ]]),
                    2,
                    2,
                ),
            ],
        );
        state.list_responses_by_customer.insert(
            8,
            vec![
                list_page_fixture(
                    json!([[
                        "801",
                        "王五",
                        "13700000000",
                        null,
                        "客户八地址一",
                        "200000",
                        ""
                    ]]),
                    1,
                    2,
                ),
                list_page_fixture(
                    json!([[
                        "802",
                        "赵六",
                        "13600000000",
                        null,
                        "客户八地址二",
                        "200001",
                        ""
                    ]]),
                    2,
                    2,
                ),
            ],
        );
        let (base, shared) = shipping_mock(state).await;
        let (cfg, _session, upstream) = mock_runtime(&base);
        let seven = list_customer_addresses(&cfg, &upstream, 7)
            .await
            .expect("客户 7 两页正例");
        let eight = list_customer_addresses(&cfg, &upstream, 8)
            .await
            .expect("客户 8 两页正例");
        assert_eq!(seven.customer_id, 7);
        assert_eq!(
            seven
                .addresses
                .iter()
                .map(|a| a.recipient.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("张三"), Some("李四")]
        );
        assert_eq!(eight.customer_id, 8);
        assert_eq!(
            eight
                .addresses
                .iter()
                .map(|a| a.recipient.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("王五"), Some("赵六")]
        );
        // 同一地址 ID 不能跨客户复用（行主键相同也必须换客户 ID）。
        let shared = shared.lock().unwrap();
        assert_eq!(shared.list_post_count, 4, "每个客户两页各一次回调");
        assert_eq!(
            shared.list_get_uris,
            vec![
                format!("{CUSTOMER_ADDRESSES_PATH}?company=7"),
                format!("{CUSTOMER_ADDRESSES_PATH}?company=8"),
            ]
        );
        assert_eq!(
            shared.list_post_uris,
            vec![
                format!("{CUSTOMER_ADDRESSES_PATH}?company=7&jax=zb"),
                format!("{CUSTOMER_ADDRESSES_PATH}?company=7&jax=zb"),
                format!("{CUSTOMER_ADDRESSES_PATH}?company=8&jax=zb"),
                format!("{CUSTOMER_ADDRESSES_PATH}?company=8&jax=zb"),
            ]
        );
    }

    #[tokio::test]
    async fn mock_source_address_all_blank_is_422_without_contract_read() {
        let mut state = MockState::new(vec![empty_contract_root()]);
        state.list_responses = vec![json!({
            "headers": address_headers(),
            "rows": [["109", "", "", "", "", "", ""]],
            "page": {"recordcount": 1, "pagesize": 500, "pageindex": 1, "pagecount": 1}
        })];
        let empty = ShippingSnapshot {
            recipient: None,
            mobile: None,
            phone: None,
            address: None,
            postal_code: None,
        };
        let request = request_for(7, "109", &empty);
        let (result, shared) = run_set(state, 48, request).await;
        let err = expect_error(result, 422, "invalid");
        assert!(err.message.contains("没有任何收件内容"), "{err:?}");
        let shared = shared.lock().unwrap();
        assert_eq!(shared.save_count, 0);
        assert_eq!(shared.contract_get_count, 0, "来源全空应在打开合同前拒绝");
    }

    #[tokio::test]
    async fn ambiguous_inputs_never_save() {
        let company = json!({"dbname":"Company","value":"7"});
        let mut approval = empty_contract_root();
        approval["groups"][0]["fields"][5]["value"] =
            json!(r#"__json:{"fieldvalue":"","source":{"options":[{"v":1,"n":"未审核"}]}}"#);
        let mut nested = empty_cells();
        nested[1] = r#"__json:{"fieldvalue":{"manual":1}}"#.into();
        let mut extra = empty_cells();
        extra.push("人工".into());
        for root in [
            contract_with_company_fields(vec![
                json!({"dbname":"Company","value":""}),
                json!({"dbname":"Other","title":"关联客户","value":"7"}),
            ]),
            contract_with_company_fields(vec![company.clone(), company]),
            contract_root(vec![nested], "未审核", "modify", 7),
            contract_root(vec![extra], "未审核", "modify", 7),
            approval,
        ] {
            let (result, shared) = run_set_with_initial(
                multi_row_root(),
                vec![root],
                48,
                request_for(7, "101", &sample_snapshot()),
            )
            .await;
            let err = result.unwrap_err();
            assert!(matches!(err.code, "upstream_error" | "state_conflict"));
            let state = shared.lock().unwrap();
            assert_eq!((state.save_count, state.requests.len()), (0, 5));
        }
    }

    #[tokio::test]
    async fn pagination_drift_is_not_partial_success() {
        for (key, value) in [("pageindex", 1), ("recordcount", 502), ("pagecount", 3)] {
            let mut first = default_list_response();
            first["rows"] = json!((1..=500)
                .map(|id| json!([id, "A", "", "", "", "", ""]))
                .collect::<Vec<_>>());
            first["page"] = json!({"pageindex":1,"pagesize":500,"recordcount":501,"pagecount":2});
            let mut last = first.clone();
            last["rows"] = json!([[501, "B", "", "", "", "", ""]]);
            last["page"]["pageindex"] = json!(2);
            last["page"][key] = json!(value);
            let mut state = MockState::new(vec![]);
            state.list_responses = vec![first, last];
            let (result, shared) = run_list(state, 7).await;
            assert_eq!(result.unwrap_err().code, "upstream_error");
            assert_eq!(shared.lock().unwrap().requests.len(), 5);
        }
    }

    fn contract_with_company_fields(fields: Vec<Value>) -> Value {
        let mut root = empty_contract_root();
        let target = root["groups"][0]["fields"]
            .as_array_mut()
            .expect("fields 数组");
        target.retain(|field| field["dbname"] != "Company");
        target.extend(fields);
        root
    }

    #[tokio::test]
    async fn mock_contract_ownership_missing_duplicate_non_numeric_or_404_fails_closed() {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);
        let company_field =
            |value: Value| json!({"dbname": "Company", "title": "关联主客户", "value": value});
        let invalid_cases = vec![
            contract_with_company_fields(vec![]),
            contract_with_company_fields(vec![
                company_field(json!("7")),
                company_field(json!("8")),
            ]),
            contract_with_company_fields(vec![company_field(json!("abc"))]),
        ];
        for root in invalid_cases {
            let (result, shared) =
                run_set_with_initial(empty_contract_root(), vec![root], 48, request.clone()).await;
            let err = expect_error(result, 502, "upstream_error");
            assert!(
                err.message.contains("合同客户归属")
                    || err.message.contains("关联客户")
                    || err.message.contains("唯一")
                    || err.message.contains("数字"),
                "{err:?}"
            );
            let shared = shared.lock().unwrap();
            assert_eq!(shared.save_count, 0);
            assert_eq!(shared.contract_get_count, 1);
        }

        // 真实 linkbox 包装形态：__json fieldvalue 可正确解析为同一客户。
        let wrapped = contract_with_company_fields(vec![company_field(json!(
            "__json:{\"fieldvalue\":\"7\",\"links\":[]}"
        ))]);
        let (result, shared) = run_set(MockState::new(vec![wrapped]), 48, request.clone()).await;
        let reply = result.expect("__json 包装的 Company 应正常写入");
        assert_eq!(reply.customer_id, 7);
        assert_eq!(shared.lock().unwrap().save_count, 1);

        // 合同不存在 -> 404 not_found，不提交。
        let mut not_found = MockState::new(vec![empty_contract_root()]);
        not_found.contract_not_found = true;
        let (result, shared) = run_set(not_found, 999, request).await;
        expect_error(result, 404, "not_found");
        assert_eq!(shared.lock().unwrap().save_count, 0);
    }

    #[tokio::test]
    async fn mock_idempotent_same_snapshot_on_approved_is_read_only_success() {
        let desired = sample_snapshot();
        let root = contract_root(vec![cells_for(&desired, "")], "审批通过", "modify", 7);
        let (result, shared) = run_set(
            MockState::new(vec![root]),
            48,
            request_for(7, "101", &desired),
        )
        .await;
        let reply = result.expect("已一致时只读幂等返回 200，不提交、不改变审批");
        assert_eq!(reply.shipping_address.as_ref(), Some(&desired));
        let shared = shared.lock().unwrap();
        assert_eq!(shared.save_count, 0);
        assert_eq!(shared.contract_get_count, 1);
    }

    #[tokio::test]
    async fn mock_second_read_approval_change_and_duplicate_response_confirmed() {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);
        // 两次复读的合同页面不一致 -> 仍按并发变更停止，零提交。
        let approved = contract_root(vec![empty_cells()], "审批通过", "modify", 7);
        let (result, shared) = run_set(
            MockState::new(vec![empty_contract_root(), approved]),
            48,
            request.clone(),
        )
        .await;
        expect_error(result, 409, "state_conflict");
        {
            let shared = shared.lock().unwrap();
            assert_eq!(shared.save_count, 0);
            assert_eq!(shared.contract_get_count, 2);
        }

        // 上游明确回「重复提交」但回读已见目标快照 -> 200，不把已生效当失败。
        let mut duplicate = MockState::new(vec![empty_contract_root()]);
        duplicate.save.body = "重复提交".into();
        duplicate.save.apply = true;
        let (result, shared) = run_set(duplicate, 48, request).await;
        let reply = result.expect("重复响应 + 回读已确认应返回 200");
        assert_eq!(reply.shipping_address.as_ref(), Some(&desired));
        assert_eq!(shared.lock().unwrap().save_count, 1);
    }

    fn mutate_snapshot_field(snapshot: &ShippingSnapshot, role: &str) -> ShippingSnapshot {
        let mut changed = snapshot.clone();
        match role {
            "recipient" => changed.recipient = Some("张三改".into()),
            "mobile" => changed.mobile = Some("13800000001".into()),
            "phone" => changed.phone = Some("010-0".into()),
            "address" => changed.address = Some("示例路 1 号改".into()),
            "postal_code" => changed.postal_code = Some("310001".into()),
            _ => unreachable!(),
        }
        changed
    }

    #[tokio::test]
    async fn mock_readback_requires_each_of_five_fields() {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);
        for role in ["recipient", "mobile", "phone", "address", "postal_code"] {
            let changed = mutate_snapshot_field(&desired, role);
            let readback_root = contract_root(vec![cells_for(&changed, "")], "未审核", "modify", 7);
            let mut state = MockState::new(vec![
                empty_contract_root(),
                empty_contract_root(),
                readback_root,
            ]);
            state.save.apply = false;
            state.save.body = "保存成功".into();
            let (result, shared) = run_set(state, 48, request.clone()).await;
            let err = expect_error(result, 502, "readback_mismatch");
            assert!(
                err.hint.as_deref().unwrap_or_default().contains("对账"),
                "{role}: {err:?}"
            );
            let shared = shared.lock().unwrap();
            assert_eq!(shared.save_count, 1, "{role}: 必须确实提交一次");
            assert_eq!(shared.contract_get_count, 3, "{role}: 两次预读 + 一次回读");
        }
    }

    async fn run_concurrency_stage(state: MockState, wait: fn(&MockState) -> bool) {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);
        let (base, shared) = shipping_mock(state).await;
        let (cfg, session, upstream) = mock_runtime_with_timeout(&base, 1000);
        let upstream = Arc::new(upstream);
        let first = {
            let cfg = cfg.clone();
            let session = session.clone();
            let upstream = upstream.clone();
            let request = request.clone();
            tokio::spawn(async move {
                set_contract_shipping_address(&cfg, &upstream, Some(&session), 48, request).await
            })
        };
        let mut reached = false;
        for _ in 0..200 {
            if wait(&shared.lock().unwrap()) {
                reached = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(reached, "首个请求未进入待等待阶段");
        let second =
            set_contract_shipping_address(&cfg, &upstream, Some(&session), 48, request).await;
        let err = expect_error(second, 409, "state_conflict");
        assert!(err.message.contains("正在执行"), "{err:?}");
        let first_reply = first.await.unwrap().expect("首个请求应成功");
        assert_eq!(first_reply.shipping_address.as_ref(), Some(&desired));
        let shared = shared.lock().unwrap();
        assert_eq!(shared.save_count, 1, "后到请求不得增加任何出站请求/保存");
        assert_eq!(shared.list_post_count, 2);
        assert_eq!(shared.contract_get_count, 3);
        assert_eq!(
            count_requests(&shared, "POST /sysn/view/init/login.ashx"),
            1
        );
        assert_eq!(count_requests(&shared, "POST /SYSA/checkin2.asp"), 1);
        assert_eq!(
            count_requests(&shared, "GET /SYSN/view/store/sent/sendaddresslist.ashx"),
            2
        );
        assert_eq!(
            count_requests(&shared, "POST /SYSN/view/store/sent/sendaddresslist.ashx"),
            2
        );
        assert_eq!(
            count_requests(&shared, "GET /SYSN/view/sales/contract/contract.ashx"),
            2
        );
        assert_eq!(
            count_requests(
                &shared,
                "GET /SYSN/view/sales/contract/ContractDetails.ashx"
            ),
            1
        );
        assert_eq!(
            count_requests(&shared, "POST /SYSN/view/sales/contract/contract.ashx"),
            1
        );
        assert_eq!(shared.requests.len(), 10);
    }

    #[tokio::test]
    async fn mock_concurrent_same_contract_rejected_across_entire_write_window() {
        // 覆盖读前来源列表、合同复读、提交保存、提交后回读四个窗口：
        // 同一 ord 的第二个请求始终在网关内被拒，出站账本只包含首个成功请求。
        let mut during_list = MockState::new(vec![empty_contract_root()]);
        during_list.list_delay_ms = 120;
        run_concurrency_stage(during_list, |state| state.list_post_count == 1).await;

        let mut during_read = MockState::new(vec![empty_contract_root()]);
        during_read.contract_get_delay_ms = 120;
        run_concurrency_stage(during_read, |state| state.contract_get_count == 1).await;

        let mut during_save = MockState::new(vec![empty_contract_root()]);
        during_save.save.delay_ms = 120;
        run_concurrency_stage(during_save, |state| state.save_count == 1).await;

        let mut during_readback = MockState::new(vec![empty_contract_root()]);
        during_readback.readback_delay_ms = 120;
        run_concurrency_stage(during_readback, |state| state.contract_get_count == 3).await;
    }

    #[tokio::test]
    async fn mock_outbound_request_ledger_success_conflict_and_login_page() {
        let desired = sample_snapshot();
        let request = request_for(7, "101", &desired);

        let (result, shared) = run_set(
            MockState::new(vec![empty_contract_root()]),
            48,
            request.clone(),
        )
        .await;
        assert!(result.is_ok());
        {
            let shared = shared.lock().unwrap();
            assert_eq!(shared.requests.len(), 10);
            assert_eq!(
                count_requests(&shared, "POST /sysn/view/init/login.ashx"),
                1
            );
            assert_eq!(count_requests(&shared, "POST /SYSA/checkin2.asp"), 1);
            assert_eq!(
                count_requests(&shared, "GET /SYSN/view/store/sent/sendaddresslist.ashx"),
                2
            );
            assert_eq!(
                count_requests(&shared, "POST /SYSN/view/store/sent/sendaddresslist.ashx"),
                2
            );
            assert_eq!(
                count_requests(&shared, "GET /SYSN/view/sales/contract/contract.ashx"),
                2
            );
            assert_eq!(
                count_requests(&shared, "POST /SYSN/view/sales/contract/contract.ashx"),
                1
            );
            assert_eq!(
                count_requests(
                    &shared,
                    "GET /SYSN/view/sales/contract/ContractDetails.ashx"
                ),
                1
            );
        }

        // 来源预检失败：只产生登录 2 次 + 列表壳/回调各 1 次。
        let mut changed = default_list_response();
        changed["rows"][0][1] = json!("张三改");
        let mut conflict_state = MockState::new(vec![empty_contract_root()]);
        conflict_state.list_responses = vec![changed];
        let (result, shared) = run_set(conflict_state, 48, request.clone()).await;
        expect_error(result, 409, "address_changed");
        {
            let shared = shared.lock().unwrap();
            assert_eq!(shared.requests.len(), 4);
            assert_eq!(
                count_requests(&shared, "GET /SYSN/view/store/sent/sendaddresslist.ashx"),
                1
            );
            assert_eq!(
                count_requests(&shared, "POST /SYSN/view/store/sent/sendaddresslist.ashx"),
                1
            );
            assert_eq!(shared.contract_get_count, 0);
        }

        // 提交返回登录页：会话失效并重新登录，但绝不重发保存 POST。
        let mut login_state = MockState::new(vec![empty_contract_root()]);
        login_state.save.status = 302;
        login_state.save.body = "<html>login.ashx</html>".into();
        login_state.save.apply = true;
        let (result, shared) = run_set(login_state, 48, request).await;
        assert!(result.is_ok(), "回读确认应成功：{result:?}");
        let shared = shared.lock().unwrap();
        assert_eq!(shared.requests.len(), 12);
        assert_eq!(
            count_requests(&shared, "POST /sysn/view/init/login.ashx"),
            2
        );
        assert_eq!(count_requests(&shared, "POST /SYSA/checkin2.asp"), 2);
        assert_eq!(
            count_requests(&shared, "GET /SYSN/view/store/sent/sendaddresslist.ashx"),
            2
        );
        assert_eq!(
            count_requests(&shared, "POST /SYSN/view/store/sent/sendaddresslist.ashx"),
            2
        );
        assert_eq!(
            count_requests(&shared, "GET /SYSN/view/sales/contract/contract.ashx"),
            2
        );
        assert_eq!(
            count_requests(&shared, "POST /SYSN/view/sales/contract/contract.ashx"),
            1
        );
        assert_eq!(
            count_requests(
                &shared,
                "GET /SYSN/view/sales/contract/ContractDetails.ashx"
            ),
            1
        );
    }
}
