//! 合同明细自定义字段写入：智邦只在老版 WebForms「合同修改」页保存这些字段。
//!
//! OpenAPI 的 contract/add 与 sales/contract/detail(/edit) 都写不进明细自定义字段
//! （前者静默忽略，后者 500），唯一可行路径是复现浏览器保存：GET 修改页拿页面模型，
//! 按 cansave 列重建 b_f_sv_* 表单再 POST。该路径需要具备「合同修改」权限的账号，
//! 因此使用独立的 ZB_SAVE_USER 会话，不影响只读的 ZB_WEB_USER。

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use serde_json::Value;

use crate::error::ApiError;
use crate::session::SessionManager;
use crate::upstream::Upstream;

mod logistics_skip;

/// 合同明细「业务类型」自定义字段（原点实例：正常/赠送/样品/…）。
pub const BUSINESS_TYPE_DBNAME: &str = "sysIcusIInheritIdIidI4102";
pub(crate) mod submissions;
/// 单据自定义表格的字段分隔符：控制字符 01 03。
pub(crate) const FIELD_SEP: &str = "\u{1}\u{3}";
/// 单据自定义表格的行分隔符：控制字符 02 04。
pub(crate) const ROW_SEP: &str = "\u{2}\u{4}";
const SAVE_ATTEMPTS: usize = 2;
/// 合同明细表格在单据页面里的 listview 名称。
pub(crate) const CONTRACT_LIST: &str = "contractlist";

/// 一行要写入的明细字段。
#[derive(Debug, Clone, Default, serde::Deserialize, Serialize)]
pub struct RowUpdate {
    /// 智邦合同明细行 Id（合同详情 contractlist[].Id）。
    pub row_id: i64,
    /// 业务类型下拉文本，例如「赠送」「正常」。
    pub business_type: String,
    /// 其它明细列：页面 dbname → 文本值。智邦页面按文本提交，这里不做数值转换；
    /// 不在合同明细可保存列里的键会被跳过，并在响应的 notes 里说明。
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
pub struct RowOutcome {
    pub row_id: i64,
    pub business_type: String,
    pub previous: String,
}

#[derive(Debug, Serialize)]
pub struct SaveReport {
    pub ord: u64,
    pub saved: bool,
    pub attempts: usize,
    pub rows: Vec<RowOutcome>,
    /// 被跳过或需要人工留意的项（如明细列不存在）；为空时不输出，保持与旧版响应一致。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("{0}")]
    Config(String),
    #[error("合同审批状态或当前审批人无法确认，已停止保存")]
    ApprovalConflict,
    #[error("{0}")]
    BadRequest(String),
    #[error("智邦合同保存失败：{0}")]
    Upstream(String),
}

impl From<SaveError> for ApiError {
    fn from(err: SaveError) -> Self {
        match err {
            SaveError::ApprovalConflict => ApiError::conflict("state_conflict", err.to_string()),
            SaveError::Config(message) => ApiError::config(message).with_hint(
                "在网关配置 ZB_SAVE_USER / ZB_SAVE_PASSWORD（账号需具备智邦「合同修改」权限）",
            ),
            SaveError::BadRequest(message) => ApiError::bad(message),
            SaveError::Upstream(message) => ApiError::upstream(message),
        }
    }
}

fn as_upstream(err: anyhow::Error) -> SaveError {
    SaveError::Upstream(format!("{err:#}"))
}

/// 按行 Id 改写合同明细「业务类型」，返回实际写入了哪些行。
pub async fn save_business_types(
    upstream: &Upstream,
    session: &SessionManager,
    ord: u64,
    updates: &[RowUpdate],
) -> Result<SaveReport, SaveError> {
    validate_updates(updates)?;
    let path = format!("/SYSN/view/sales/contract/contract.ashx?view=Modify&ord={ord}");
    let mut attempt = 1;
    let page = loop {
        match upstream.web_get_with(session, &path).await {
            Ok(page) => break page,
            Err(err) if attempt < SAVE_ATTEMPTS => {
                tracing::warn!(ord, attempt, error = %err, "读取合同修改页失败，重试");
                sleep_before_retry().await;
                attempt += 1;
            }
            Err(err) => return Err(SaveError::Upstream(format!("读取合同修改页失败：{err:#}"))),
        }
    };
    let parsed = parse_contract_page(&page.body).map_err(as_upstream)?;
    check_modify(&parsed)?;
    let prepared = build_save_form(&parsed, updates)?;
    let uncertain = || SaveError::Upstream("合同保存结果未确认，请先核对详情，勿重复提交".into());
    let response = upstream
        .web_post_form_once_with(session, &path, &prepared.form)
        .await
        .map_err(|_| uncertain())?;
    if response.status != 200 {
        return Err(uncertain());
    }
    match classify_save(&response.body) {
        SaveOutcome::Saved => {
            if let Some(reason) = prepared.logistics_skip_reason {
                tracing::warn!(target: logistics_skip::LOG_TARGET, parent: None, ?reason);
            }
            Ok(SaveReport {
                ord,
                saved: true,
                attempts: attempt,
                rows: prepared.rows,
                notes: prepared.notes,
            })
        }
        SaveOutcome::Duplicate => Err(uncertain()),
        SaveOutcome::Transient(message) => Err(SaveError::Upstream(format!(
            "智邦保存返回异常：{message}，请先核对详情，勿重复提交"
        ))),
        SaveOutcome::Rejected(message) => Err(SaveError::Upstream(message)),
    }
}

async fn sleep_before_retry() {
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

fn validate_updates(updates: &[RowUpdate]) -> Result<(), SaveError> {
    if updates.is_empty() {
        return Err(SaveError::BadRequest("没有需要写入的合同明细行".into()));
    }
    for update in updates {
        if let Some(value) = update.fields.get(BUSINESS_TYPE_DBNAME) {
            return Err(SaveError::BadRequest(format!(
                "合同明细行 {} 的 fields 里出现了业务类型列 {BUSINESS_TYPE_DBNAME}（值「{value}」）；请改用 business_type 字段",
                update.row_id
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct ContractPage {
    pub(crate) root: Value,
    pub(crate) savetimestamp: String,
    pub(crate) uistate: String,
    pub(crate) uistate_text: String,
}

pub(crate) fn parse_contract_page(html: &str) -> Result<ContractPage> {
    let marker = "window.PageInitParams[0]=";
    let index = html
        .find(marker)
        .ok_or_else(|| anyhow!("页面里没有 PageInitParams（可能不是合同修改页，或会话已失效）"))?;
    let tail = &html[index + marker.len()..];
    let parsed = serde_json::Deserializer::from_str(tail)
        .into_iter::<Value>()
        .next();
    let root = parsed
        .transpose()
        .context("解析合同修改页数据失败")?
        .ok_or_else(|| anyhow!("合同修改页数据为空"))?;
    if !root.is_object() {
        bail!("合同修改页数据不是对象");
    }
    let text = |key: &str| {
        root.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let savetimestamp = text("savetimestamp");
    if savetimestamp.is_empty() {
        bail!("合同修改页缺少 savetimestamp，无法保存");
    }
    Ok(ContractPage {
        uistate: text("uistate"),
        uistate_text: text("uistatetext"),
        savetimestamp,
        root,
    })
}

pub(crate) fn allows_status(status: &Value) -> bool {
    matches!(
        status.as_str(),
        Some("无需审批" | "审批通过" | "通过" | "未审核")
    )
}

/// 修改页字段会随整单提交。先检查原始值，避免表单编码把 null 变成空串。
pub(crate) fn check_write_approval(root: &Value) -> Result<(), SaveError> {
    let mut seen = BTreeSet::new();
    for field in crate::shipping::header_leaf_fields(root) {
        let key = field["dbname"].as_str().unwrap_or_default();
        let accepted = match key.trim().to_ascii_lowercase().as_str() {
            "spstatus" => key == "SpStatus" && allows_status(&field["value"]),
            "cursp" => key == "CurSp" && field["value"] == "",
            _ => continue,
        };
        if !accepted || !seen.insert(key) {
            return Err(SaveError::ApprovalConflict);
        }
    }
    Ok(())
}

fn check_modify(page: &ContractPage) -> Result<(), SaveError> {
    if page.uistate == "modify" {
        return Ok(());
    }
    Err(SaveError::Config(format!(
        "智邦把合同页渲染成「{}」状态（uistate={}），写入账号没有合同修改权限",
        if page.uistate_text.is_empty() {
            page.uistate.as_str()
        } else {
            page.uistate_text.as_str()
        },
        page.uistate
    )))
}

#[derive(Debug)]
pub(crate) struct PreparedSave {
    pub(crate) row_ids: BTreeSet<i64>,
    pub(crate) form: Vec<(String, String)>,
    rows: Vec<RowOutcome>,
    pub(crate) notes: Vec<String>,
    logistics_skip_reason: Option<logistics_skip::Reason>,
}

pub(crate) fn build_save_form(
    page: &ContractPage,
    updates: &[RowUpdate],
) -> Result<PreparedSave, SaveError> {
    check_write_approval(&page.root)?;
    let listviews = listview_ids(&page.root);
    let mut form = collect_header_fields(&page.root).map_err(as_upstream)?;
    // listview 字段在页面模型里的 value 是空串，真实数据要序列化成自定义表格参数；
    // 先清掉同名占位值，避免同一个 b_f_sv_* 出现两次。
    for name in &listviews {
        form.retain(|(key, _)| key != &format!("b_f_sv_{name}"));
    }

    let grid = find_grid_by_id(&page.root, CONTRACT_LIST).ok_or_else(|| {
        SaveError::Upstream("合同修改页里没有合同明细表格（contractlist）".into())
    })?;
    let built = grid_rows(grid, updates)?;
    let contract_list = table_text(&built.columns, &built.rows);
    form.push((format!("b_f_sv_{CONTRACT_LIST}"), contract_list));

    for name in listviews
        .iter()
        .filter(|name| name.as_str() != CONTRACT_LIST)
    {
        let Some(grid) = find_grid_by_id(&page.root, name) else {
            tracing::debug!(table = %name, "页面没有该 listview 的表格数据，跳过");
            continue;
        };
        let columns = save_columns(grid);
        let rows = plain_rows(grid, &columns);
        form.push((format!("b_f_sv_{name}"), table_text(&columns, &rows)));
    }

    for (key, value) in [
        ("__cmdtag", "__cmd_change"),
        ("__tempbillord", "0"),
        ("__billsavetimestamp", page.savetimestamp.as_str()),
        ("__msgid", "SysBillSave"),
        ("__ajaxsign", "1"),
    ] {
        form.push((key.to_string(), value.to_string()));
    }

    let rows = updates
        .iter()
        .zip(built.previous)
        .zip(built.business_types)
        .map(|((update, previous), business_type)| RowOutcome {
            row_id: update.row_id,
            business_type,
            previous: previous.unwrap_or_default(),
        })
        .collect();
    Ok(PreparedSave {
        row_ids: built.row_ids,
        form,
        rows,
        notes: built.skipped,
        logistics_skip_reason: built.logistics_skip_reason,
    })
}

pub(crate) fn table_text(columns: &[(String, usize)], rows: &[Vec<String>]) -> String {
    let names: Vec<&str> = columns.iter().map(|(name, _)| name.as_str()).collect();
    let mut text = names.join(FIELD_SEP);
    text.push_str(ROW_SEP);
    text.push_str(
        &rows
            .iter()
            .map(|row| row.join(FIELD_SEP))
            .collect::<Vec<_>>()
            .join(ROW_SEP),
    );
    text
}

struct GridBuild {
    row_ids: BTreeSet<i64>,
    columns: Vec<(String, usize)>,
    rows: Vec<Vec<String>>,
    previous: Vec<Option<String>>,
    /// 每行最终写入的业务类型（请求未给时是页面原值），与 updates 顺序一致。
    business_types: Vec<String>,
    /// 请求里给了、但合同明细表格没有可保存的列：跳过并记录，不中断保存。
    skipped: Vec<String>,
    /// 物流公司列被跳过时本次表头的固定原因码；仅供成功后记录诊断日志。
    logistics_skip_reason: Option<logistics_skip::Reason>,
}

pub(crate) fn canonical_row_id(raw: &Value) -> Option<i64> {
    let id = match raw {
        Value::String(text) => {
            let id = text.parse::<i64>().ok()?;
            if id.to_string() != *text {
                return None;
            }
            id
        }
        _ => raw.as_i64()?,
    };
    (id > 0).then_some(id)
}

fn grid_rows(grid: GridView<'_>, updates: &[RowUpdate]) -> Result<GridBuild, SaveError> {
    validate_updates(updates)?;
    let columns = save_columns(grid);
    if columns.is_empty() {
        return Err(SaveError::Upstream("明细表格没有可保存的列".into()));
    }
    let id_pos = columns
        .iter()
        .position(|(name, _)| name == "id")
        .ok_or_else(|| SaveError::Upstream("明细表格缺少 id 列".into()))?;
    if grid
        .headers
        .iter()
        .filter(|header| {
            header["dbname"]
                .as_str()
                .is_some_and(|name| name.trim().eq_ignore_ascii_case("id"))
        })
        .count()
        != 1
    {
        return Err(SaveError::Upstream("明细行键列不唯一".into()));
    }
    let mut row_ids = BTreeSet::new();
    let business_pos = columns
        .iter()
        .position(|(name, _)| name == BUSINESS_TYPE_DBNAME);
    let requested_business_type = updates
        .iter()
        .any(|update| !update.business_type.trim().is_empty());
    // 升级后智邦保存接口不再校验下拉值（实测任意文本都会写入），这里按修改页的
    // source.options 做白名单，保持 /v1/contracts/{ord}/detail-fields 的文档约定。
    // 修改页没有可保存的 4102 列时，带非空 business_type 直接报错，不带也写 note 提示列缺失；
    // options 为空时按原文本透传，只在请求确实涉及 business_type 时留下 warn 与 note。
    let allowed_types = match business_pos {
        Some(position) => {
            // 用 columns 里的下标取同一个表头，避免同名列（可保存/不可保存）时校验错列。
            let header = &grid.headers[columns[position].1];
            match business_type_options(header) {
                Some(values) => Some(values),
                None => {
                    if requested_business_type {
                        tracing::warn!(
                            dbname = BUSINESS_TYPE_DBNAME,
                            reason = "empty_options",
                            "未找到 4102 options，已跳过业务类型校验"
                        );
                    }
                    None
                }
            }
        }
        None => {
            if requested_business_type {
                return Err(SaveError::BadRequest(format!(
                    "修改页没有业务类型列（{BUSINESS_TYPE_DBNAME}），无法写入 business_type"
                )));
            }
            None
        }
    };
    // 只有下拉列才做白名单校验；没有 source.options 的列（数值、文本）按原文本透传。
    let field_options = field_options(grid.headers, &columns);
    let mut rows = Vec::with_capacity(grid.rows.len());
    let mut previous: Vec<Option<String>> = vec![None; updates.len()];
    let mut business_types: Vec<String> = vec![String::new(); updates.len()];
    let mut skipped: Vec<String> = Vec::new();
    let mut logistics_skip_reason = None;
    if business_pos.is_none() {
        skipped.push("未找到 4102 options，已跳过校验（修改页没有业务类型列）".to_string());
    } else if allowed_types.is_none() && requested_business_type {
        skipped.push(
            "未找到 4102 options，已跳过校验（业务类型列没有可用的 source.options）".to_string(),
        );
    }
    for row in grid.rows {
        let cells = row
            .as_array()
            .ok_or_else(|| SaveError::Upstream("明细行不是数组".into()))?;
        let mut values = row_values(cells, &columns);
        let row_id = cells
            .get(columns[id_pos].1)
            .and_then(canonical_row_id)
            .ok_or_else(|| SaveError::Upstream("明细行键重复或格式异常".into()))?;
        if !row_ids.insert(row_id) {
            return Err(SaveError::Upstream("明细行键重复或格式异常".into()));
        }
        if let Some((update_index, update)) = updates
            .iter()
            .enumerate()
            .find(|(_, update)| update.row_id == row_id)
        {
            if let Some(business_pos) = business_pos {
                previous[update_index] = Some(values[business_pos].clone());
                let requested = update.business_type.trim();
                if !requested.is_empty() {
                    if let Some(allowed) = &allowed_types {
                        if !allowed.iter().any(|option| option == requested) {
                            return Err(SaveError::BadRequest(format!(
                                "合同明细行 {row_id} 的业务类型「{}」不在智邦下拉选项里（可选：{}）",
                                update.business_type,
                                allowed.join("、")
                            )));
                        }
                    }
                    values[business_pos] = requested.to_string();
                }
                business_types[update_index] = values[business_pos].clone();
            } else {
                previous[update_index] = Some(String::new());
            }
            // 先按 dbname 批量写其它列，业务类型最后写，保持原有优先级。
            for (dbname, text) in &update.fields {
                match columns.iter().position(|(name, _)| name == dbname) {
                    Some(position) => {
                        values[position] = match field_options.get(dbname) {
                            Some(allowed) => {
                                let trimmed = text.trim();
                                if !allowed.iter().any(|option| option == trimmed) {
                                    let choices: Vec<&str> = allowed
                                        .iter()
                                        .map(String::as_str)
                                        .filter(|choice| !choice.is_empty())
                                        .collect();
                                    return Err(SaveError::BadRequest(format!(
                                        "合同明细行 {row_id} 的列 {dbname} 的值「{text}」不在智邦下拉选项里（可选：{}）",
                                        choices.join("、")
                                    )));
                                }
                                trimmed.to_string()
                            }
                            None => text.clone(),
                        };
                    }
                    None => {
                        if dbname == logistics_skip::TARGET_DBNAME
                            && logistics_skip_reason.is_none()
                            && tracing::enabled!(target: logistics_skip::LOG_TARGET, tracing::Level::WARN)
                        {
                            logistics_skip_reason = Some(logistics_skip::classify(grid.headers));
                        }
                        skipped.push(format!(
                            "明细列 {dbname} 不在合同明细可保存列中，已跳过（行 Id={row_id}）"
                        ));
                    }
                }
            }
            if let Some(business_pos) = business_pos {
                values[business_pos] = business_types[update_index].clone();
            }
        }
        rows.push(values);
    }
    if let Some((_, update)) = updates
        .iter()
        .enumerate()
        .find(|(index, _)| previous[*index].is_none())
    {
        let existing_ids = rows
            .iter()
            .map(|row| row[id_pos].as_str())
            .collect::<Vec<_>>()
            .join("、");
        return Err(SaveError::BadRequest(format!(
            "合同明细里没有行 Id={}（现有行：{}）",
            update.row_id, existing_ids
        )));
    }
    Ok(GridBuild {
        row_ids,
        columns,
        rows,
        previous,
        business_types,
        skipped,
        logistics_skip_reason,
    })
}

pub(crate) fn save_columns(grid: GridView<'_>) -> Vec<(String, usize)> {
    let mut columns = Vec::new();
    for (index, header) in grid.headers.iter().enumerate() {
        if header.get("cansave") != Some(&Value::Bool(true)) {
            continue;
        }
        let dbname = header
            .get("dbname")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if dbname.is_empty() {
            continue;
        }
        columns.push((dbname.to_string(), index));
    }
    columns
}

/// 修改页业务类型下拉的可选文本；空选项不参与枚举校验（空 business_type 走「保留原值」）。
fn business_type_options(header: &Value) -> Option<Vec<String>> {
    let values: Vec<String> = header_options(header)?
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect();
    (!values.is_empty()).then_some(values)
}

/// 可保存列里带 source.options 的列 → 可选文本（保留空选项，空串是合法的清空值）。
fn field_options(headers: &[Value], columns: &[(String, usize)]) -> BTreeMap<String, Vec<String>> {
    columns
        .iter()
        .filter_map(|(dbname, index)| {
            let header = headers.get(*index)?;
            let values = header_options(header)?;
            Some((dbname.clone(), values))
        })
        .collect()
}

fn header_options(header: &Value) -> Option<Vec<String>> {
    let options = header.get("source")?.get("options")?.as_array()?;
    let values: Vec<String> = options
        .iter()
        .filter_map(|option| option.get("v").and_then(option_text))
        .map(|value| value.trim().to_string())
        .collect();
    (!values.is_empty()).then_some(values)
}

pub(crate) fn row_values(cells: &[Value], columns: &[(String, usize)]) -> Vec<String> {
    columns
        .iter()
        .map(|(_, index)| cell_text(cells.get(*index)))
        .collect()
}

pub(crate) fn plain_rows(grid: GridView<'_>, columns: &[(String, usize)]) -> Vec<Vec<String>> {
    grid.rows
        .iter()
        .filter_map(Value::as_array)
        .map(|cells| row_values(cells, columns))
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) struct GridView<'a> {
    pub(crate) headers: &'a [Value],
    pub(crate) rows: &'a [Value],
}

/// 按 listview 的 id 找表格：页面里 addresslist / ShipAddressList / contractlist 各有自己的网格。
pub(crate) fn find_grid_by_id<'a>(value: &'a Value, id: &str) -> Option<GridView<'a>> {
    if let Some(object) = value.as_object() {
        if object.get("id").and_then(Value::as_str) == Some(id) {
            if let (Some(headers), Some(rows)) = (
                object.get("headers").and_then(Value::as_array),
                object.get("rows").and_then(Value::as_array),
            ) {
                if !headers.is_empty() && rows.iter().all(|row| row.as_array().is_some()) {
                    return Some(GridView { headers, rows });
                }
            }
        }
        for child in object.values() {
            if let Some(grid) = find_grid_by_id(child, id) {
                return Some(grid);
            }
        }
    } else if let Some(items) = value.as_array() {
        for child in items {
            if let Some(grid) = find_grid_by_id(child, id) {
                return Some(grid);
            }
        }
    }
    None
}

/// 页面上的自定义表格字段（uitype=listview），含合同明细与地址列表。
pub(crate) fn listview_ids(root: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(groups) = root.get("groups").and_then(Value::as_array) {
        for group in groups {
            if let Some(fields) = group.get("fields").and_then(Value::as_array) {
                collect_listview_ids(fields, &mut ids);
            }
        }
    }
    ids
}

fn collect_listview_ids(fields: &[Value], out: &mut Vec<String>) {
    for field in fields {
        let Some(object) = field.as_object() else {
            continue;
        };
        if object.get("uitype").and_then(Value::as_str) == Some("listview") {
            if let Some(dbname) = object.get("dbname").and_then(Value::as_str) {
                if !dbname.is_empty() && !out.iter().any(|item| item == dbname) {
                    out.push(dbname.to_string());
                }
            }
            continue;
        }
        if let Some(children) = object.get("children").and_then(Value::as_array) {
            collect_listview_ids(children, out);
        }
    }
}

pub(crate) fn collect_header_fields(root: &Value) -> Result<Vec<(String, String)>> {
    let groups = root
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("合同修改页缺少 groups"))?;
    let mut fields = Vec::new();
    for group in groups {
        if let Some(list) = group.get("fields").and_then(Value::as_array) {
            collect_leaf_fields(list, &mut fields);
        }
    }
    if fields.is_empty() {
        bail!("合同修改页没有可提交的表头字段");
    }
    Ok(fields)
}

fn collect_leaf_fields(fields: &[Value], out: &mut Vec<(String, String)>) {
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
            collect_leaf_fields(children, out);
            continue;
        }
        let dbname = object
            .get("dbname")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if dbname.is_empty() || dbname.starts_with('@') {
            continue;
        }
        out.push((format!("b_f_sv_{dbname}"), cell_text(object.get("value"))));
    }
}

/// 页面单元格 → 表单文本：__json 包装取 fieldvalue，空则回落到选项首值。
pub(crate) fn cell_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => match text.strip_prefix("__json:") {
            Some(raw) => serde_json::from_str::<Value>(raw)
                .map(|value| json_field_value(&value))
                .unwrap_or_default(),
            None => text.clone(),
        },
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(other) => other.to_string(),
    }
}

pub(crate) fn json_field_value(value: &Value) -> String {
    if let Some(text) = value.get("fieldvalue").and_then(option_text) {
        if !text.is_empty() {
            return text;
        }
    }
    value
        .pointer("/source/options/0/v")
        .and_then(option_text)
        .unwrap_or_default()
}

pub(crate) fn option_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

pub(crate) enum SaveOutcome {
    Saved,
    Duplicate,
    /// 智邦页面抛出的临时错误（例如明细临时表关联异常），重取页面后可能成功。
    Transient(String),
    Rejected(String),
}

pub(crate) fn classify_save(body: &str) -> SaveOutcome {
    if ["newApprovers_", "选择审批人", "待审批", "保存失败"]
        .iter()
        .any(|marker| body.contains(marker))
    {
        return SaveOutcome::Rejected("智邦未完成直接保存，请核对合同详情".into());
    }
    if body.contains("重复提交") {
        return SaveOutcome::Duplicate;
    }
    if body.contains("SystemErrorSign") {
        if let Some(message) = extract_json_message(body) {
            return SaveOutcome::Transient(message);
        }
    }
    if !body.contains("SystemErrorSign")
        && (body.contains("保存成功")
            || (body.contains("ContractSimpleList.ashx") && !body.contains("PopMessage(")))
    {
        return SaveOutcome::Saved;
    }
    if let Some(message) = extract_pop_message(body) {
        return SaveOutcome::Rejected(format!("智邦拒绝保存：{message}"));
    }
    SaveOutcome::Rejected(format!(
        "无法识别智邦保存响应（{} 字节）：{}",
        body.len(),
        truncate(body, 300)
    ))
}

pub(crate) fn extract_pop_message(body: &str) -> Option<String> {
    let marker = "PopMessage(\"";
    let index = body.find(marker)?;
    let rest = &body[index + marker.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// 从智邦 SystemErrorSign 页面里取出 "Message" 文本。
pub(crate) fn extract_json_message(body: &str) -> Option<String> {
    let marker = "\"Message\":\"";
    let index = body.find(marker)?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in body[index + marker.len()..].chars() {
        if escaped {
            out.push(match ch {
                'n' => '\n',
                't' => '\t',
                other => other,
            });
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return (!out.is_empty()).then_some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

pub(crate) fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listview(dbname: &str) -> Value {
        json!({"dbname": dbname, "uitype": "listview", "value": ""})
    }

    fn row(cells: &[Value]) -> Value {
        Value::Array(cells.to_vec())
    }

    fn grid(id: &str, headers: Vec<Value>, rows: Vec<Value>) -> Value {
        json!({"id": id, "headers": headers, "rows": rows})
    }

    fn headers() -> Vec<Value> {
        let mut headers: Vec<Value> = (0..20)
            .map(|index| json!({"dbname": format!("filler{index}"), "cansave": false}))
            .collect();
        headers.extend([
            json!({"dbname": "id", "cansave": true}),
            json!({"dbname": "GoodsId", "cansave": true}),
            json!({"dbname": BUSINESS_TYPE_DBNAME, "cansave": true, "source": {"options": [
                {"n": "", "v": ""},
                {"n": "正常", "v": "正常"},
                {"n": "赠送", "v": "赠送"},
                {"n": "样品", "v": "样品"}
            ]}}),
            json!({"dbname": "num1", "cansave": true}),
            json!({"dbname": "money1", "cansave": true}),
            json!({
                "dbname": "sysIcusIInheritIdIidI4088",
                "cansave": true,
                "source": {"options": [
                    {"n": "", "v": ""},
                    {"n": "公司承担公司自付", "v": "公司承担公司自付"},
                    {"n": "公司承担客户代付", "v": "公司承担客户代付"},
                    {"n": "客户承担公司代付", "v": "客户承担公司代付"},
                    {"n": "客户承担客户自付", "v": "客户承担客户自付"}
                ]}
            }),
        ]);
        headers
    }

    fn full_row(id: i64, goods: i64, business: &str, num: &str, money: &str) -> Value {
        let mut cells = vec![Value::Null; 20];
        cells.extend([
            json!(id),
            json!(goods),
            json!(business),
            json!(num),
            json!(money),
            json!("公司承担公司自付"),
        ]);
        row(&cells)
    }

    fn sample_page(uistate: &str) -> String {
        let address_headers = vec![
            json!({"dbname": "addressId", "cansave": true}),
            json!({"dbname": "receiver", "cansave": true}),
        ];
        let address_rows = vec![row(&[json!(1), json!("张三")])];
        let page = json!({
            "uistate": uistate,
            "uistatetext": "修改",
            "savetimestamp": "ZB202601010000000000S0001",
            "groups": [
                {"fields": [
                    {"dbname": "company", "value": "123"},
                    {"dbname": "companydiv", "children": [
                        {"dbname": "bz", "value": ""},
                        {"dbname": "xxdj", "value": "1"}
                    ]},
                    {"dbname": "@field_i__1", "value": "忽略"},
                    listview("addresslist"),
                    listview("contractlist")
                ]},
                {"fields": [{"dbname": "title", "value": "测试合同"}]}
            ],
            "layers": [{"children": [
                grid("addresslist", address_headers, address_rows),
                grid("contractlist", headers(), vec![
                    full_row(64, 2528, "正常", "2", "12.5"),
                    full_row(65, 2529, "正常", "1", "0")
                ])
            ]}]
        });
        format!("<html><script>window.PageInitParams[0]={page};</script></html>")
    }

    fn updates() -> Vec<RowUpdate> {
        vec![RowUpdate {
            row_id: 64,
            business_type: "赠送".into(),
            fields: BTreeMap::new(),
        }]
    }

    fn prepared_with(updates: &[RowUpdate]) -> PreparedSave {
        let html = sample_page("modify");
        let page = parse_contract_page(&html).unwrap();
        build_save_form(&page, updates).unwrap()
    }

    fn contract_list_rows(save: &PreparedSave) -> Vec<Vec<String>> {
        let text = save
            .form
            .iter()
            .find(|(key, _)| key == "b_f_sv_contractlist")
            .map(|(_, value)| value.clone())
            .unwrap();
        let (_, rows) = text.split_once(ROW_SEP).unwrap();
        rows.split(ROW_SEP)
            .map(|row| row.split(FIELD_SEP).map(str::to_string).collect())
            .collect()
    }

    fn prepared(uistate: &str) -> PreparedSave {
        let html = sample_page(uistate);
        let page = parse_contract_page(&html).unwrap();
        build_save_form(&page, &updates()).unwrap()
    }

    #[test]
    fn rebuilds_header_and_grid_form() {
        let save = prepared("modify");
        let field = |name: &str| {
            save.form
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(field("b_f_sv_company").as_deref(), Some("123"));
        assert_eq!(field("b_f_sv_bz").as_deref(), Some(""));
        assert_eq!(field("b_f_sv_title").as_deref(), Some("测试合同"));
        assert!(field("b_f_sv_companydiv").is_none());
        assert!(field("b_f_sv_@field_i__1").is_none());
        assert_eq!(field("__cmdtag").as_deref(), Some("__cmd_change"));
        assert_eq!(
            field("__billsavetimestamp").as_deref(),
            Some("ZB202601010000000000S0001")
        );
        assert_eq!(
            save.form
                .iter()
                .filter(|(key, _)| key == "b_f_sv_contractlist")
                .count(),
            1,
            "合同明细参数只能出现一次"
        );
        assert_eq!(
            field("b_f_sv_addresslist").as_deref(),
            Some("addressId\u{1}\u{3}receiver\u{2}\u{4}1\u{1}\u{3}张三")
        );
        let list = field("b_f_sv_contractlist").unwrap();
        let (names, rows) = list.split_once(ROW_SEP).unwrap();
        let names: Vec<&str> = names.split(FIELD_SEP).collect();
        assert_eq!(
            names,
            [
                "id",
                "GoodsId",
                BUSINESS_TYPE_DBNAME,
                "num1",
                "money1",
                "sysIcusIInheritIdIidI4088"
            ]
        );
        let rows: Vec<Vec<&str>> = rows
            .split(ROW_SEP)
            .map(|row| row.split(FIELD_SEP).collect())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            ["64", "2528", "赠送", "2", "12.5", "公司承担公司自付"]
        );
        assert_eq!(
            rows[1],
            ["65", "2529", "正常", "1", "0", "公司承担公司自付"]
        );
        assert_eq!(save.rows[0].previous, "正常");
    }

    #[test]
    fn patches_additional_columns_by_dbname() {
        let mut fields = BTreeMap::new();
        fields.insert("num1".to_string(), "3".to_string());
        fields.insert("money1".to_string(), "9.99".to_string());
        let save = prepared_with(&[RowUpdate {
            row_id: 64,
            business_type: "赠送".into(),
            fields,
        }]);
        let rows = contract_list_rows(&save);
        assert_eq!(
            rows[0],
            ["64", "2528", "赠送", "3", "9.99", "公司承担公司自付"]
        );
        assert_eq!(
            rows[1],
            ["65", "2529", "正常", "1", "0", "公司承担公司自付"]
        );
        assert!(save.notes.is_empty());
    }

    #[test]
    fn skips_unknown_columns_with_note_and_keeps_business_type() {
        let mut fields = BTreeMap::new();
        fields.insert("nosuchcolumn".to_string(), "1".to_string());
        let save = prepared_with(&[RowUpdate {
            row_id: 65,
            business_type: "赠送".into(),
            fields,
        }]);
        let rows = contract_list_rows(&save);
        assert_eq!(
            rows[1],
            ["65", "2529", "赠送", "1", "0", "公司承担公司自付"]
        );
        assert_eq!(save.notes.len(), 1);
        assert!(save.notes[0].contains("nosuchcolumn"));
        assert!(save.notes[0].contains("65"));
    }

    #[test]
    fn empty_fields_keeps_legacy_payload_byte_for_byte() {
        let save = prepared_with(&updates());
        let text = save
            .form
            .iter()
            .find(|(key, _)| key == "b_f_sv_contractlist")
            .map(|(_, value)| value.clone())
            .unwrap();
        let expected = [
            "id",
            "GoodsId",
            BUSINESS_TYPE_DBNAME,
            "num1",
            "money1",
            "sysIcusIInheritIdIidI4088",
        ]
        .join(FIELD_SEP)
            + ROW_SEP
            + &["64", "2528", "赠送", "2", "12.5", "公司承担公司自付"].join(FIELD_SEP)
            + ROW_SEP
            + &["65", "2529", "正常", "1", "0", "公司承担公司自付"].join(FIELD_SEP);
        assert_eq!(text, expected);
        assert!(save.notes.is_empty(), "旧版请求不产生 notes");
    }

    #[test]
    fn rejects_page_without_modify_permission() {
        let html = sample_page("details");
        let page = parse_contract_page(&html).unwrap();
        let err = check_modify(&page).unwrap_err();
        assert!(matches!(err, SaveError::Config(_)));
    }

    #[test]
    fn rejects_unknown_row_id() {
        let html = sample_page("modify");
        let page = parse_contract_page(&html).unwrap();
        let err = build_save_form(
            &page,
            &[RowUpdate {
                row_id: 999,
                business_type: "赠送".into(),
                fields: BTreeMap::new(),
            }],
        )
        .unwrap_err();
        assert!(matches!(err, SaveError::BadRequest(message) if message.contains("999")));
    }

    #[test]
    fn rejects_business_type_outside_page_options() {
        let page = parse_contract_page(&sample_page("modify")).unwrap();
        let err = build_save_form(
            &page,
            &[RowUpdate {
                row_id: 64,
                business_type: "不存在".into(),
                fields: BTreeMap::new(),
            }],
        )
        .unwrap_err();
        assert!(
            matches!(err, SaveError::BadRequest(message) if message.contains("不存在") && message.contains("赠送"))
        );
    }

    #[test]
    fn rejects_business_type_inside_fields() {
        let page = parse_contract_page(&sample_page("modify")).unwrap();
        let mut fields = BTreeMap::new();
        fields.insert(BUSINESS_TYPE_DBNAME.to_string(), "赠送".to_string());
        let err = build_save_form(
            &page,
            &[RowUpdate {
                row_id: 64,
                business_type: String::new(),
                fields,
            }],
        )
        .unwrap_err();
        assert!(
            matches!(err, SaveError::BadRequest(message) if message.contains("business_type") && message.contains(BUSINESS_TYPE_DBNAME))
        );
    }

    #[test]
    fn rejects_fields_value_outside_page_options() {
        let page = parse_contract_page(&sample_page("modify")).unwrap();
        let mut fields = BTreeMap::new();
        fields.insert("sysIcusIInheritIdIidI4088".to_string(), "航空".to_string());
        let err = build_save_form(
            &page,
            &[RowUpdate {
                row_id: 64,
                business_type: String::new(),
                fields,
            }],
        )
        .unwrap_err();
        assert!(
            matches!(err, SaveError::BadRequest(message) if message.contains("4088") && message.contains("航空") && message.contains("公司承担公司自付"))
        );
    }

    #[test]
    fn validates_and_trims_fields_with_options() {
        let mut fields = BTreeMap::new();
        fields.insert(
            "sysIcusIInheritIdIidI4088".to_string(),
            "  客户承担客户自付  ".to_string(),
        );
        let save = prepared_with(&[RowUpdate {
            row_id: 64,
            business_type: String::new(),
            fields,
        }]);
        assert_eq!(
            contract_list_rows(&save)[0],
            ["64", "2528", "正常", "2", "12.5", "客户承担客户自付"]
        );
        assert!(save.notes.is_empty());
    }

    #[test]
    fn passes_through_fields_without_options_verbatim() {
        let mut fields = BTreeMap::new();
        fields.insert("num1".to_string(), " 3 ".to_string());
        let save = prepared_with(&[RowUpdate {
            row_id: 64,
            business_type: String::new(),
            fields,
        }]);
        assert_eq!(contract_list_rows(&save)[0][3], " 3 ");
    }

    #[test]
    fn skips_business_type_validation_when_header_missing() {
        let mut page = parse_contract_page(&sample_page("modify")).unwrap();
        remove_business_type_header(&mut page.root);
        let save = build_save_form(
            &page,
            &[RowUpdate {
                row_id: 64,
                business_type: String::new(),
                fields: BTreeMap::new(),
            }],
        )
        .unwrap();
        assert_eq!(save.rows[0].business_type, "");
        assert!(
            save.notes
                .iter()
                .any(|note| note.contains("未找到 4102 options")
                    && note.contains("没有业务类型列")),
            "notes: {:?}",
            save.notes
        );
    }

    #[test]
    fn rejects_business_type_when_header_missing() {
        let mut page = parse_contract_page(&sample_page("modify")).unwrap();
        remove_business_type_header(&mut page.root);
        let err = build_save_form(
            &page,
            &[RowUpdate {
                row_id: 64,
                business_type: "赠送".into(),
                fields: BTreeMap::new(),
            }],
        )
        .unwrap_err();
        assert!(
            matches!(err, SaveError::BadRequest(message) if message.contains("没有业务类型列"))
        );
    }

    // 3974 是合同头字段（!B__SysCusmf_0_11001_3974_0），不在 contractlist，不能经 fields 清空；
    // 这里用真实明细下拉 4088 覆盖「空串命中空选项」的路径。
    #[test]
    fn empty_field_value_clears_blank_option_column() {
        let mut fields = BTreeMap::new();
        fields.insert("sysIcusIInheritIdIidI4088".to_string(), String::new());
        let save = prepared_with(&[RowUpdate {
            row_id: 64,
            business_type: String::new(),
            fields,
        }]);
        assert_eq!(contract_list_rows(&save)[0][5], "");
        assert!(save.notes.is_empty(), "notes: {:?}", save.notes);
    }

    #[test]
    fn notes_empty_business_type_options_and_keeps_raw_value() {
        let mut page = parse_contract_page(&sample_page("modify")).unwrap();
        set_business_type_options(&mut page.root, Vec::new());
        let save = build_save_form(
            &page,
            &[RowUpdate {
                row_id: 64,
                business_type: "历史自定义值".into(),
                fields: BTreeMap::new(),
            }],
        )
        .unwrap();
        assert_eq!(contract_list_rows(&save)[0][2], "历史自定义值");
        assert!(
            save.notes
                .iter()
                .any(|note| note.contains("未找到 4102 options")
                    && note.contains("source.options")),
            "notes: {:?}",
            save.notes
        );
    }

    fn remove_business_type_header(value: &mut Value) {
        if let Some(object) = value.as_object_mut() {
            if object.get("dbname").and_then(Value::as_str) == Some(BUSINESS_TYPE_DBNAME) {
                object.remove("dbname");
            }
            for child in object.values_mut() {
                remove_business_type_header(child);
            }
        } else if let Some(items) = value.as_array_mut() {
            for child in items {
                remove_business_type_header(child);
            }
        }
    }

    fn set_business_type_options(value: &mut Value, options: Vec<Value>) {
        if let Some(object) = value.as_object_mut() {
            if object.get("dbname").and_then(Value::as_str) == Some(BUSINESS_TYPE_DBNAME) {
                object.insert("source".into(), json!({"options": options}));
            }
            for child in object.values_mut() {
                set_business_type_options(child, Vec::new());
            }
        } else if let Some(items) = value.as_array_mut() {
            for child in items {
                set_business_type_options(child, Vec::new());
            }
        }
    }

    #[test]
    fn preserves_business_type_when_omitted() {
        let mut fields = BTreeMap::new();
        fields.insert("num1".to_string(), "3".to_string());
        let save = prepared_with(&[RowUpdate {
            row_id: 64,
            business_type: String::new(),
            fields,
        }]);
        assert_eq!(save.rows[0].business_type, "正常");
        assert_eq!(
            contract_list_rows(&save)[0],
            ["64", "2528", "正常", "3", "12.5", "公司承担公司自付"]
        );
    }

    #[test]
    fn trims_business_type_before_saving() {
        let save = prepared_with(&[RowUpdate {
            row_id: 64,
            business_type: "  赠送  ".into(),
            fields: BTreeMap::new(),
        }]);
        assert_eq!(save.rows[0].business_type, "赠送");
        assert_eq!(contract_list_rows(&save)[0][2], "赠送");
    }

    #[test]
    fn skips_business_type_validation_when_page_has_no_options() {
        let mut page = parse_contract_page(&sample_page("modify")).unwrap();
        strip_business_type_options(&mut page.root);
        let save = build_save_form(
            &page,
            &[RowUpdate {
                row_id: 64,
                business_type: "历史自定义值".into(),
                fields: BTreeMap::new(),
            }],
        )
        .unwrap();
        assert_eq!(contract_list_rows(&save)[0][2], "历史自定义值");
    }

    fn strip_business_type_options(value: &mut Value) {
        if let Some(object) = value.as_object_mut() {
            if object.get("dbname").and_then(Value::as_str) == Some(BUSINESS_TYPE_DBNAME) {
                object.remove("source");
            }
            for child in object.values_mut() {
                strip_business_type_options(child);
            }
        } else if let Some(items) = value.as_array_mut() {
            for child in items {
                strip_business_type_options(child);
            }
        }
    }

    #[test]
    fn cell_text_unwraps_json_and_falls_back_to_options() {
        assert_eq!(cell_text(Some(&json!(null))), "");
        assert_eq!(cell_text(Some(&json!(358))), "358");
        assert_eq!(cell_text(Some(&json!("普通"))), "普通");
        let filled = json!({"fieldvalue": "358", "source": {}});
        assert_eq!(
            cell_text(Some(&Value::String(format!("__json:{filled}")))),
            "358"
        );
        let empty = json!({"fieldvalue": "", "source": {"options": [{"v": 204}]}});
        assert_eq!(
            cell_text(Some(&Value::String(format!("__json:{empty}")))),
            "204"
        );
    }

    #[test]
    fn classify_save_recognizes_success_duplicate_and_rejection() {
        for body in [
            "选择审批人 ContractSimpleList.ashx",
            "保存成功 newApprovers_0",
            "保存失败 ContractSimpleList.ashx",
        ] {
            assert!(matches!(classify_save(body), SaveOutcome::Rejected(_)));
        }
        assert!(matches!(
            classify_save("<ajaxscript>保存成功</ajaxscript>"),
            SaveOutcome::Saved
        ));
        assert!(matches!(
            classify_save("PopMessage(\"无法保存，系统检测到重复提交。\")"),
            SaveOutcome::Duplicate
        ));
        let outcome = classify_save(
            "<ajaxscript>(app||parent.app).PopMessage(\"请选择关联客户！\",1)</ajaxscript>",
        );
        assert!(
            matches!(outcome, SaveOutcome::Rejected(message) if message.contains("请选择关联客户"))
        );
        let transient = classify_save(
            "<script>window.PageInitParams[0]={\"SystemErrorSign\":true,\"Message\":\"GetValue失败(列名 'id' 无效。)\"}</script>",
        );
        assert!(
            matches!(transient, SaveOutcome::Transient(message) if message.contains("GetValue失败"))
        );
    }
}
