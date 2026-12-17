use super::{
    build_save_form, check_modify, parse_contract_page, validate_updates, RowUpdate,
    BUSINESS_TYPE_DBNAME,
};
use crate::error::{ApiError, ApiResult};
use crate::routes::{path_positive_id, AppState, DetailRowRequest};
use crate::shipping::{journal::Slot, observation};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::sync::Arc;

pub(crate) const SCHEMA: &str = "detail-submission/v1";
type Reply = (StatusCode, Json<Value>);
type History = BTreeMap<String, Record>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    request_id: String,
    business_type: Option<String>,
    rows: Vec<DetailRowRequest>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
enum Phase {
    Sending,
    Unknown,
    Reported,
    Confirmed,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    digest: String,
    phase: Phase,
    matched: Option<bool>,
}

impl Record {
    fn reply(&self, ord: u64, request_id: &str) -> Reply {
        let confirmed = self.phase == Phase::Confirmed;
        let reported = matches!(self.phase, Phase::Reported | Phase::Confirmed);
        let attempted = (self.phase != Phase::Sending).then_some(true);
        (
            if confirmed {
                StatusCode::OK
            } else {
                StatusCode::ACCEPTED
            },
            Json(json!({
                "schema":SCHEMA, "ok":confirmed, "ord":ord, "request_id":request_id,
                "tenant":"loopback", "request_digest":self.digest,
                "state":if confirmed {"confirmed"} else {"pending"},
                "attempted":attempted, "upstream_report":if reported {"saved"} else {"unknown"},
                "independently_verified":self.matched == Some(true),
                "readback_matches":self.matched, "actual_save_count":null, "retry_allowed":false
            })),
        )
    }
}

fn unavailable() -> ApiError {
    ApiError::conflict("state_conflict", "提交账本不可用或存在未决记录，禁止重发")
}

fn digest(value: impl Serialize) -> ApiResult<String> {
    let bytes = serde_json::to_vec(&value).map_err(|_| unavailable())?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

impl Slot {
    fn history(&self) -> ApiResult<History> {
        let path = self.detail_path();
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if path
                    .with_extension("detail-bound")
                    .try_exists()
                    .map_err(|_| unavailable())?
                {
                    return Err(unavailable());
                }
                return Ok(History::new());
            }
            Ok(meta) if meta.is_file() => (),
            _ => return Err(unavailable()),
        }
        let bytes = fs::read(&path).map_err(|_| unavailable())?;
        serde_json::from_slice::<observation::UniqueKeys>(&bytes).map_err(|_| unavailable())?;
        let (checksum, history): (String, History) =
            serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        if history.is_empty()
            || checksum != digest((SCHEMA, path.file_name(), &history))?
            || fs::read(path.with_extension("detail-bound")).map_err(|_| unavailable())?
                != SCHEMA.as_bytes()
        {
            return Err(unavailable());
        }
        Ok(history)
    }

    pub(crate) fn check_detail_idle(&self) -> ApiResult<()> {
        if self
            .history()?
            .values()
            .any(|entry| entry.phase != Phase::Confirmed)
        {
            return Err(unavailable());
        }
        Ok(())
    }

    fn commit_history(&self, history: &History) -> ApiResult<()> {
        let path = self.detail_path();
        let checksum = digest((SCHEMA, path.file_name(), history))?;
        let temp = path.with_extension(format!("tmp-{:032x}", rand::random::<u128>()));
        let mut file = File::create_new(&temp).map_err(|_| unavailable())?;
        serde_json::to_writer(&mut file, &(checksum, history)).map_err(|_| unavailable())?;
        file.sync_all()
            .and_then(|_| fs::rename(temp, path))
            .map_err(|_| unavailable())?;
        self.sync_directory()
    }

    fn bind(&self, request_id: &str, hash: &str) -> ApiResult<()> {
        let scope = digest((SCHEMA, &self.origin, "loopback", request_id))?;
        let path = self.detail_path().with_file_name(format!("{scope}.claim"));
        if path.try_exists().map_err(|_| unavailable())? {
            return Err(unavailable());
        }
        for entry in
            fs::read_dir(path.parent().ok_or_else(unavailable)?).map_err(|_| unavailable())?
        {
            let prior = entry.map_err(|_| unavailable())?.path();
            if prior.extension().is_some_and(|ext| ext == "detail-v1") {
                let bytes = fs::read(&prior).map_err(|_| unavailable())?;
                let (checksum, history): (String, History) =
                    serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
                if checksum != digest((SCHEMA, prior.file_name(), &history))?
                    || history.contains_key(request_id)
                {
                    return Err(unavailable());
                }
            }
        }
        let mut file = File::create_new(path).map_err(|_| unavailable())?;
        file.write_all(hash.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| unavailable())?;
        self.sync_directory()
    }

    fn mark_bound(&self) -> ApiResult<()> {
        let mut marker = File::create_new(self.detail_path().with_extension("detail-bound"))
            .map_err(|_| unavailable())?;
        marker
            .write_all(SCHEMA.as_bytes())
            .and_then(|_| marker.sync_all())
            .map_err(|_| unavailable())?;
        self.sync_directory()
    }
}

pub(crate) fn enabled(state: &AppState) -> bool {
    cfg!(feature = "shipping-simulator")
        && state.cfg.shipping_simulator()
        && state.cfg.detail_submissions_enabled
        && crate::is_loopback_base_url(&state.cfg.base_url)
        && state.save_session.is_some()
        && state.cfg.api_user.is_some()
        && state.cfg.api_password.is_some()
}

fn validate(state: &AppState, raw: &str, request_id: &str) -> ApiResult<u64> {
    if !enabled(state) {
        return Err(ApiError::config("未启用隔离明细提交"));
    }
    if !uuid(request_id) {
        return Err(ApiError::bad("request_id 必须为规范小写 UUIDv4"));
    }
    path_positive_id("ord", raw)
}

fn uuid(raw: &str) -> bool {
    raw.len() == 36
        && raw.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => byte == b'4',
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

fn invalid() -> ApiError {
    ApiError::bad("明细提交请求无效")
}

fn updates(request: Submission) -> ApiResult<Vec<RowUpdate>> {
    let default = request.business_type.unwrap_or_default();
    let mut rows: Vec<_> = request
        .rows
        .into_iter()
        .map(|row| RowUpdate {
            row_id: row.row_id,
            business_type: row.business_type.unwrap_or_else(|| default.clone()),
            fields: row.fields,
        })
        .collect();
    rows.sort_by_key(|row| row.row_id);
    validate_updates(&rows).map_err(|_| invalid())?;
    if rows.windows(2).any(|pair| pair[0].row_id == pair[1].row_id) {
        return Err(invalid());
    }
    for row in &rows {
        if row.row_id <= 0
            || (row.fields.is_empty() && row.business_type.is_empty())
            || row.business_type.trim() != row.business_type
            || row.business_type.chars().any(char::is_control)
            || row.fields.iter().any(|(name, value)| {
                !name
                    .strip_prefix("sysIcusIInheritIdIidI")
                    .is_some_and(|suffix| {
                        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
                    })
                    || value.chars().any(char::is_control)
            })
        {
            return Err(invalid());
        }
    }
    Ok(rows)
}

pub(crate) async fn lookup(
    State(state): State<Arc<AppState>>,
    Path((raw, request_id)): Path<(String, String)>,
) -> ApiResult<Reply> {
    let ord = validate(&state, &raw, &request_id)?;
    let slot = Slot::for_detail(&state.cfg, ord)?;
    slot.history()?
        .get(&request_id)
        .map(|record| record.reply(ord, &request_id))
        .ok_or_else(|| ApiError::not_found("无此提交记录，不能据此推断未发送"))
}

pub(crate) async fn submit(
    State(state): State<Arc<AppState>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Reply> {
    if !headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
    {
        return Err(invalid());
    }
    serde_json::from_slice::<observation::UniqueKeys>(&bytes).map_err(|_| invalid())?;
    let request: Submission = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let request_id = request.request_id.clone();
    let ord = validate(&state, &raw, &request_id)?;
    let hash = format!(
        "{:x}",
        Sha256::new()
            .chain_update(format!("{SCHEMA}\n{ord}\n"))
            .chain_update(&bytes)
            .finalize()
    );
    let slot = Slot::for_detail(&state.cfg, ord)?;
    let mut history = slot.history()?;
    if let Some(existing) = history.get(&request_id) {
        if existing.digest != hash {
            return Err(ApiError::conflict(
                "state_conflict",
                "请求标识与原提交内容不符",
            ));
        }
        return Ok(existing.reply(ord, &request_id));
    }
    slot.check_detail_idle()?;
    let rows = updates(request)?;
    slot.bind(&request_id, &hash)?;
    let session = state.save_session.as_ref().ok_or_else(unavailable)?;
    let path = format!("/SYSN/view/sales/contract/contract.ashx?view=Modify&ord={ord}");
    let page = state
        .upstream
        .web_get_with(session, &path)
        .await
        .map_err(|_| ApiError::upstream("无法读取明细修改页"))?;
    let parsed = parse_contract_page(&page.body).map_err(|_| ApiError::upstream("修改页无效"))?;
    if page.status != 200
        || parsed.root["ord"].as_u64() != Some(ord)
        || check_modify(&parsed).is_err()
    {
        return Err(ApiError::upstream("修改页合同或状态不符"));
    }
    let customer = crate::shipping::parse_contract_customer_id(&parsed.root)
        .map_err(|_| ApiError::upstream("修改页客户不唯一"))?;
    let prepared = build_save_form(&parsed, &rows).map_err(|_| invalid())?;
    if !prepared.notes.is_empty() {
        return Err(ApiError::unprocessable("明细存在未校验或跳过字段"));
    }
    if history.is_empty() {
        slot.mark_bound()?;
    }
    history.insert(
        request_id.clone(),
        Record {
            digest: hash,
            phase: Phase::Sending,
            matched: None,
        },
    );
    slot.commit_history(&history)?;
    let response = state
        .upstream
        .web_post_form_once_with(session, &path, &prepared.form)
        .await;
    let reported = response.is_ok_and(|page| page.status == 200 && page.body == "保存成功");
    history.get_mut(&request_id).ok_or_else(unavailable)?.phase = if reported {
        Phase::Reported
    } else {
        Phase::Unknown
    };
    slot.commit_history(&history)?;
    let matched = readback(&state, ord, &rows, customer, &prepared.row_ids).await;
    let record = history.get_mut(&request_id).ok_or_else(unavailable)?;
    record.matched = matched;
    if reported && matched == Some(true) {
        record.phase = Phase::Confirmed;
    }
    slot.commit_history(&history)?;
    Ok(history[&request_id].reply(ord, &request_id))
}

async fn readback(
    state: &AppState,
    ord: u64,
    updates: &[RowUpdate],
    customer: u64,
    expected_ids: &std::collections::BTreeSet<i64>,
) -> Option<bool> {
    let response = state
        .upstream
        .openapi(
            Method::POST,
            "/webapi/v3/sales/contract/detail",
            Some(Bytes::from(json!({"ord":ord}).to_string())),
            None,
            None,
        )
        .await
        .ok()?;
    if response.status != 200 {
        return None;
    }
    let data = observation::detail_data(&response.body).ok()?;
    if data["ord"].as_u64() != Some(ord) || data["CompanyId"].as_u64() != Some(customer) {
        return None;
    }
    let mut lines = BTreeMap::new();
    for line in data["contractlist"].as_array()? {
        if line
            .as_object()?
            .keys()
            .any(|key| key != "Id" && key.trim().eq_ignore_ascii_case("id"))
        {
            return None;
        }
        let id = line["Id"].as_i64()?;
        if id <= 0 || lines.insert(id, line).is_some() {
            return None;
        }
    }
    if !lines.keys().eq(expected_ids.iter()) {
        return Some(false);
    }
    Some(updates.iter().all(|row| {
        lines.get(&row.row_id).is_some_and(|line| {
            (row.business_type.is_empty() || line[BUSINESS_TYPE_DBNAME] == row.business_type)
                && row
                    .fields
                    .iter()
                    .all(|(key, value)| line[key].as_str() == Some(value))
        })
    }))
}
