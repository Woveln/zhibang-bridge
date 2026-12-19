//! 合同收货地址修改提交（真实 Modify 表单路线的隔离替换实现）。
//!
//! 与旧 `shipping-address`/`manual` 入口不同，本模块只接受客户地址选择与期望版本，
//! 不接收任意整单字段；但复用同一个 `shipping::journal::Slot` 合同锁、`.pending`
//! 待核记录、完成账本保护链以及地址读取/整单表单重建函数。旧入口保持不动，
//! `detail-fields` 仍通过相同锁与待核记录互斥。
//!
//! 真实 ego-browser E2E（测试合同 ord=132，仅一次）证明的路线：
//! `contract.ashx?view=Modify` 整单保存；地址行八列
//! `addressId/receiver/mobile/phone/AllAddress/zip/DeliveryRemark/Areaid` 中浏览器
//! 只提交可保存三列 `addressId/receiver(空串)/Areaid`，收件人显示名不进入表单。
//! 本模块严格收集每次 Modify 读取的根 `savetimestamp` 与唯一叶 `TimeStamp`
//! 动态令牌，提交最新值；除这两个已证实令牌身份外，任何表单差异都 fail
//! closed。写请求只发一次，回执/超时只做只读对账，绝不自动重发。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::HeaderMap;

use super::*;

pub(crate) const SCHEMA: &str = "contract-address-modify/v1";
const LEDGER_SCHEMA: &str = "contract-address-modify-ledger/v1";
const LEDGER_DIR: &str = "shipping-address-modify-v1";
const TARGET_TOKEN_FIELD: &str = "TimeStamp";
const TARGET_TOKEN_FORM_KEY: &str = "b_f_sv_TimeStamp";
const ROOT_TOKEN_FORM_KEY: &str = "__billsavetimestamp";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    pub(crate) address_id: String,
    pub(crate) expected_address_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) request_id: String,
    pub(crate) customer_id: u64,
    pub(crate) expected_contract_version: String,
    pub(crate) expected_address_revision: String,
    pub(crate) replace_existing: bool,
    pub(crate) selection: Selection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModifyTokens {
    root: String,
    leaf: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Sending,
    Unknown,
    Confirmed,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Unknown => "unknown",
            Self::Confirmed => "confirmed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    request_digest: String,
    target_digest: String,
    phase: Phase,
    attempted: Option<bool>,
    error_code: Option<String>,
    updated_at: String,
}

type History = BTreeMap<String, Record>;

struct Ledger {
    dir: PathBuf,
    path: PathBuf,
    origin: String,
    ord: u64,
}

fn invalid_request(message: impl Into<String>) -> ApiError {
    ApiError::unprocessable(message)
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError::bad(message)
}

fn ledger_unavailable() -> ApiError {
    conflict(
        "state_conflict",
        "合同地址修改账本不可用或损坏，禁止提交与重发",
    )
    .with_hint("检查共享 ZB_STATE_DIR 与提交账本文件；保留现场并人工核对，不要删除记录或自动重试")
}

fn token_error(detail: &str) -> ApiError {
    upstream_err(format!(
        "合同修改页动态令牌证据不完整（{detail}），拒绝重建整单表单与提交"
    ))
}

fn valid_uuid_v4(raw: &str) -> bool {
    raw.len() == 36
        && raw.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => byte == b'4',
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

fn valid_version_text(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 256
        && raw.trim() == raw
        && raw.bytes().all(|byte| byte.is_ascii_graphic())
}

fn validate_request(ord: u64, request: &Request) -> ApiResult<()> {
    validate_ord(ord)?;
    validate_customer_id(request.customer_id)?;
    if !valid_uuid_v4(&request.request_id) {
        return Err(invalid_request("request_id 必须为规范小写 UUIDv4"));
    }
    if !valid_version_text(&request.expected_contract_version) {
        return Err(invalid_request(
            "expected_contract_version 必须为非空、无首尾空白和控制符的版本标识",
        ));
    }
    if !valid_version_text(&request.expected_address_revision) {
        return Err(invalid_request(
            "expected_address_revision 必须为非空、无首尾空白和控制符的版本标识",
        ));
    }
    let address_id = request.selection.address_id.as_str();
    if address_id.trim() != address_id || !valid_opaque_id(address_id, "sa_") {
        return Err(invalid_request("address_id 不是有效的收货地址标识"));
    }
    let address_version = request.selection.expected_address_version.as_str();
    if address_version.trim() != address_version || !valid_opaque_id(address_version, "v1_") {
        return Err(invalid_request("expected_address_version 格式无效"));
    }
    Ok(())
}

fn validate_gate(cfg: &Config) -> ApiResult<()> {
    if !cfg.address_modify_available() {
        return Err(ApiError::config("合同收货地址修改提交未启用").with_hint(
            "需设置 ZB_SHIPPING_ADDRESS_MODIFY_ENABLED=1，并开启 ZB_SHIPPING_ADDRESSES_ENABLED、\
             ZB_SHIPPING_CONTRACT_ENABLED、ZB_SHIPPING_ADDRESS_WRITE_ENABLED、全局 ZB_ACCESS_TOKEN \
             和 ZB_SAVE_USER/ZB_SAVE_PASSWORD；--shipping-simulator 模式不启用本入口",
        ));
    }
    Ok(())
}

fn content_type_json(headers: &HeaderMap) -> bool {
    headers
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
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn request_digest(ord: u64, request: &Request) -> ApiResult<String> {
    let bytes = serde_json::to_vec(&(SCHEMA, ord, request))
        .map_err(|_| invalid_request("请求无法规范化"))?;
    Ok(sha256_hex(&bytes))
}

fn bytes_hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode_hex_32(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 64 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(raw.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn ensure_dir(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    ensure_dir(parent)?;
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => (),
        Err(err) => return Err(err),
    }
    File::open(parent)?.sync_all()
}

fn validated_origin(cfg: &Config) -> ApiResult<String> {
    let url = reqwest::Url::parse(&cfg.base_url).map_err(|_| ledger_unavailable())?;
    if cfg.state_dir.as_os_str().is_empty()
        || !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(ledger_unavailable());
    }
    Ok(url.origin().ascii_serialization())
}

fn ledger_path(cfg: &Config, ord: u64, origin: &str) -> ApiResult<(PathBuf, PathBuf)> {
    let key: [u8; 32] = Sha256::digest(format!("{origin}\ncontract-address-modify\n{ord}")).into();
    let dir = std::path::absolute(&cfg.state_dir)
        .map_err(|_| ledger_unavailable())?
        .join(LEDGER_DIR);
    let stem = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key);
    Ok((dir.clone(), dir.join(format!("{stem}.json"))))
}

impl Ledger {
    fn open(cfg: &Config, ord: u64, origin: Option<&str>) -> ApiResult<Self> {
        let origin = match origin {
            Some(origin) => origin.to_string(),
            None => validated_origin(cfg)?,
        };
        let (dir, path) = ledger_path(cfg, ord, &origin)?;
        ensure_dir(&dir).map_err(|_| ledger_unavailable())?;
        let meta = fs::symlink_metadata(&dir).map_err(|_| ledger_unavailable())?;
        if !meta.is_dir() {
            return Err(ledger_unavailable());
        }
        Ok(Self {
            dir,
            path,
            origin,
            ord,
        })
    }

    fn checksum(&self, history: &History) -> ApiResult<String> {
        let bytes = serde_json::to_vec(&(LEDGER_SCHEMA, &self.origin, self.ord, history))
            .map_err(|_| ledger_unavailable())?;
        Ok(sha256_hex(&bytes))
    }

    fn load(&self) -> ApiResult<History> {
        match fs::symlink_metadata(&self.path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(History::new()),
            Ok(meta) if meta.is_file() && meta.len() <= 8 * 1024 * 1024 => (),
            _ => return Err(ledger_unavailable()),
        }
        let bytes = fs::read(&self.path).map_err(|_| ledger_unavailable())?;
        let parse = || -> Result<(String, History), serde_json::Error> {
            observation::UniqueKeys::deserialize(&mut serde_json::Deserializer::from_slice(
                &bytes,
            ))?;
            serde_json::from_slice::<(String, History)>(&bytes)
        };
        let (checksum, history) = parse().map_err(|_| ledger_unavailable())?;
        if checksum != self.checksum(&history)? {
            return Err(ledger_unavailable());
        }
        Ok(history)
    }

    fn write(&self, history: &History) -> ApiResult<()> {
        let checksum = self.checksum(history)?;
        let temp = self
            .path
            .with_extension(format!("tmp-{:032x}", rand::random::<u128>()));
        let result = (|| -> std::io::Result<()> {
            let mut file = File::create_new(&temp)?;
            serde_json::to_writer(&mut file, &(checksum, history))
                .map_err(std::io::Error::other)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)?;
            File::open(&self.dir)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
            return Err(ledger_unavailable());
        }
        Ok(())
    }
}

fn validate_token_text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.trim() == value
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

/// 只接受真实 Modify 页已证实的根/叶动态令牌身份：根 `savetimestamp` 字符串；
/// 叶控件精确 `dbname=TimeStamp` + 已实测 `textbox`/`hiddenbox` uitype 的唯一非空字符串。缺失、重复、
/// 大小写/空白变体或错误形状都会拒绝，不按字段名模糊忽略。
fn collect_tokens(page: &ContractPage) -> ApiResult<ModifyTokens> {
    let root = page
        .root
        .get("savetimestamp")
        .and_then(Value::as_str)
        .ok_or_else(|| token_error("根 savetimestamp 缺失或不是字符串"))?;
    if !validate_token_text(root) || root != page.savetimestamp {
        return Err(token_error("根 savetimestamp 形状异常"));
    }
    let mut leaves = Vec::new();
    for field in header_leaf_fields(&page.root) {
        let dbname = field
            .get("dbname")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !dbname.eq_ignore_ascii_case("timestamp") {
            continue;
        }
        if dbname != TARGET_TOKEN_FIELD {
            return Err(token_error("叶令牌字段名不是精确 TimeStamp"));
        }
        if !matches!(
            field.get("uitype").and_then(Value::as_str),
            Some("hiddenbox" | "textbox")
        ) {
            return Err(token_error("叶 TimeStamp 控件类型未经验证"));
        }
        let value = field
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| token_error("叶 TimeStamp 值不是字符串"))?;
        if !validate_token_text(value) {
            return Err(token_error("叶 TimeStamp 值形状异常"));
        }
        leaves.push(value.to_string());
    }
    if leaves.len() != 1 {
        return Err(token_error("叶 TimeStamp 不唯一或缺失"));
    }
    Ok(ModifyTokens {
        root: root.to_string(),
        leaf: leaves.remove(0),
    })
}

/// 校验重建表单中的令牌条目恰为已收集的两条并匹配该次页面值，返回移除令牌后的
/// 其余表单条目供跨次严格比较。
fn strip_tokens(
    form: &[(String, String)],
    tokens: &ModifyTokens,
) -> ApiResult<Vec<(String, String)>> {
    let mut root_seen = 0usize;
    let mut leaf_seen = 0usize;
    let mut rest = Vec::with_capacity(form.len());
    for (key, value) in form {
        if key == ROOT_TOKEN_FORM_KEY {
            root_seen += 1;
            if value != &tokens.root {
                return Err(token_error("表单根令牌与页面采集值不一致"));
            }
        } else if key == TARGET_TOKEN_FORM_KEY {
            leaf_seen += 1;
            if value != &tokens.leaf {
                return Err(token_error("表单叶令牌与页面采集值不一致"));
            }
        } else {
            rest.push((key.clone(), value.clone()));
        }
    }
    if root_seen != 1 || leaf_seen != 1 {
        return Err(token_error("重建表单中的根/叶令牌条目不唯一"));
    }
    Ok(rest)
}

fn validate_address_columns(
    context: &ContractContext,
    require_save_columns: bool,
) -> ApiResult<()> {
    let columns = &context.address.columns;
    if columns.address_id.is_none() || columns.area_id.is_none() || columns.remark.is_none() {
        return Err(upstream_err(
            "合同收货地址表缺少 addressId/DeliveryRemark/Areaid 列，与已实证八列结构不符",
        ));
    }
    let grid = contracts::find_grid_by_id(&context.page.root, ADDRESS_LIST_ID)
        .ok_or_else(|| upstream_err("合同修改页缺少唯一可解析的收货地址表格，拒绝整单覆盖"))?;
    const EXPECTED: [&str; 8] = [
        "addressId",
        "receiver",
        "mobile",
        "phone",
        "AllAddress",
        "zip",
        "DeliveryRemark",
        "Areaid",
    ];
    if grid.headers.len() != EXPECTED.len() {
        return Err(upstream_err(
            "合同收货地址表列数变化，拒绝按未实证结构序列化",
        ));
    }
    let mut names = BTreeSet::new();
    for header in grid.headers {
        let name = header
            .get("dbname")
            .and_then(Value::as_str)
            .and_then(|value| (!value.is_empty() && value.trim() == value).then_some(value))
            .ok_or_else(|| upstream_err("合同收货地址表存在无效列名"))?;
        if !EXPECTED.contains(&name) || !names.insert(name) {
            return Err(upstream_err("合同收货地址表出现未知或重复列，拒绝整单覆盖"));
        }
    }
    let saves: BTreeSet<String> = contracts::save_columns(grid)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    if require_save_columns {
        let expected_saves: BTreeSet<String> = ["addressId", "receiver", "Areaid"]
            .into_iter()
            .map(str::to_string)
            .collect();
        if names.len() != EXPECTED.len() || saves != expected_saves {
            return Err(upstream_err(
                "合同收货地址可保存列不是已实证的 addressId/receiver/Areaid，拒绝写入",
            ));
        }
    }
    Ok(())
}

fn validate_source_formal(source: &ShippingSource) -> ApiResult<()> {
    if source.snapshot.is_empty() {
        return Err(invalid_request("来源收货地址为空，拒绝写入"));
    }
    if source.snapshot.recipient.is_none() {
        return Err(conflict(
            "state_conflict",
            "正式地址来源缺少收件人姓名，未提交",
        ));
    }
    let area = source
        .area_id
        .as_deref()
        .ok_or_else(|| conflict("state_conflict", "正式地址来源缺少地区主键，未提交"))?;
    if area.is_empty()
        || !area.bytes().all(|byte| byte.is_ascii_digit())
        || (area.len() > 1 && area.starts_with('0'))
        || area == "0"
    {
        return Err(upstream_err(
            "来源地址地区主键不是规范正整数，无法生成可核验合同地址引用",
        ));
    }
    Ok(())
}

fn build_strict_form(
    context: &ContractContext,
    source: &ShippingSource,
) -> ApiResult<(Vec<(String, String)>, ModifyTokens)> {
    let tokens = collect_tokens(&context.page)?;
    validate_address_columns(context, true)?;
    let form = build_shipping_form(
        &context.page,
        &context.address,
        &source.snapshot,
        Some(source),
    )?;
    strip_tokens(&form, &tokens)?;
    Ok((form, tokens))
}

fn check_context(
    context: &ContractContext,
    ord: u64,
    request: &Request,
    stage: &'static str,
) -> ApiResult<()> {
    if context.page.uistate != "modify" {
        return Err(logged_conflict(
            "state_conflict",
            format!(
                "合同页不是可编辑状态（uistate={}），拒绝写入",
                context.page.uistate
            ),
            stage,
            "contract_state",
        ));
    }
    if context.customer_id != request.customer_id {
        return Err(conflict(
            "customer_mismatch",
            "合同归属客户与请求 customer_id 不一致，拒绝写入",
        ));
    }
    if contract_revision(context)? != request.expected_contract_version {
        return Err(logged_conflict(
            "state_conflict",
            "合同版本已变化，拒绝写入",
            stage,
            "contract_version",
        ));
    }
    if address_revision(ord, context)? != request.expected_address_revision {
        return Err(logged_conflict(
            "state_conflict",
            "原地址修订已变化，请重新读取合同地址后确认",
            stage,
            "address_revision",
        ));
    }
    Ok(())
}

fn logged_conflict(
    code: &'static str,
    message: impl Into<String>,
    stage: &'static str,
    field: &'static str,
) -> ApiError {
    tracing::warn!(
        target: "shipping_address_modify",
        error_code = code,
        validation_stage = stage,
        field_name = field,
        "合同收货地址修改校验冲突"
    );
    conflict(code, message)
}

fn reconcile_hint(ord: u64, request_id: &str) -> String {
    format!(
        "禁止重复提交；请先 GET /v1/contracts/{ord}/shipping-address 对账，并可 GET \
         /v1/contracts/{ord}/shipping-address-submissions/{request_id} 查询提交记录"
    )
}

fn success_json(
    reply: ContractShippingReply,
    request_id: &str,
    attempted: bool,
    replayed: bool,
) -> Value {
    json!({
        "ok": true,
        "schema": SCHEMA,
        "ord": reply.ord,
        "request_id": request_id,
        "customer_id": reply.customer_id,
        "contract_version": reply.contract_version,
        "address_revision": reply.address_revision,
        "shipping_address": reply.shipping_address,
        "state": "confirmed",
        "attempted": attempted,
        "replayed": replayed,
    })
}

fn lookup_json(ord: u64, request_id: &str, record: &Record) -> ApiResult<Value> {
    decode_hex_32(&record.request_digest).ok_or_else(ledger_unavailable)?;
    decode_hex_32(&record.target_digest).ok_or_else(ledger_unavailable)?;
    Ok(json!({
        "ok": true,
        "schema": SCHEMA,
        "ord": ord,
        "request_id": request_id,
        "state": record.phase.as_str(),
        "attempted": record.attempted,
        "confirmed": record.phase == Phase::Confirmed,
        "retry_allowed": false,
        "error_code": record.error_code,
        "request_digest": record.request_digest,
        "target_digest": record.target_digest,
        "updated_at": record.updated_at,
    }))
}

fn update_history(
    ledger: &Ledger,
    history: &mut History,
    request_id: &str,
    record: Record,
) -> ApiResult<()> {
    let mut next = history.clone();
    next.insert(request_id.to_string(), record);
    ledger.write(&next)?;
    *history = next;
    Ok(())
}

fn record_unknown(
    ledger: &Ledger,
    history: &mut History,
    request_id: &str,
    record: &Record,
    attempted: bool,
    error_code: &str,
) {
    let next = Record {
        phase: Phase::Unknown,
        attempted: Some(attempted),
        error_code: Some(error_code.to_string()),
        updated_at: now_rfc3339(),
        ..record.clone()
    };
    if update_history(ledger, history, request_id, next).is_err() {
        tracing::warn!(
            target: "shipping_address_modify",
            request_id,
            error_code,
            "更新提交账本为 unknown 失败，保留原有阶段供人工对账"
        );
    }
}

struct ReplayContext<'a> {
    upstream: &'a Upstream,
    session: &'a Arc<SessionManager>,
    ord: u64,
    request: &'a Request,
    slot: &'a journal::Slot,
    ledger: &'a Ledger,
}

async fn replay_existing(
    context: ReplayContext<'_>,
    mut history: History,
    existing: Record,
) -> ApiResult<Value> {
    let ReplayContext {
        upstream,
        session,
        ord,
        request,
        slot,
        ledger,
    } = context;
    let pending = slot.pending_present()?;
    if existing.phase == Phase::Confirmed {
        if pending {
            return Err(conflict(
                "state_conflict",
                "该请求标识已确认，但仍有待核记录；禁止重发，请仅 GET 对账",
            )
            .with_hint(reconcile_hint(ord, &request.request_id)));
        }
        let target = decode_hex_32(&existing.target_digest).ok_or_else(ledger_unavailable)?;
        let context = fetch_contract_context(upstream, session, ord).await?;
        if context.customer_id != request.customer_id
            || formal_pending_digest_from_context(ord, &context) != Some(target)
        {
            return Err(conflict(
                "state_conflict",
                "该请求标识已确认，但当前合同地址已变化；拒绝重放旧请求",
            )
            .with_hint(format!(
                "禁止重发；请先 GET /v1/contracts/{ord}/shipping-address 核对当前地址"
            )));
        }
        validate_address_columns(&context, false)?;
        let reply = reply_from_context(ord, &context)?;
        tracing::info!(
            target: "shipping_address_modify",
            ord,
            customer_id = request.customer_id,
            request_id = %request.request_id,
            state = "confirmed",
            replayed = true,
            "地址修改幂等重放（零提交）"
        );
        return Ok(success_json(
            reply,
            &request.request_id,
            existing.attempted.unwrap_or(false),
            true,
        ));
    }
    if pending {
        tracing::warn!(
            target: "shipping_address_modify",
            ord,
            customer_id = request.customer_id,
            request_id = %request.request_id,
            state = existing.phase.as_str(),
            "重复请求标识仍有待核记录，拒绝重发"
        );
        return Err(conflict(
            "state_conflict",
            "该请求标识已有未确认提交或待对账记录，禁止重发；请仅 GET 对账",
        )
        .with_hint(reconcile_hint(ord, &request.request_id)));
    }
    // `.pending` 已不存在（可能被只读 GET 核销）。若当前地址命中记录中的目标摘要，
    // 只读收敛为 confirmed；否则保持不确定，绝不重发。
    let target = decode_hex_32(&existing.target_digest).ok_or_else(ledger_unavailable)?;
    let context = fetch_contract_context(upstream, session, ord).await?;
    if context.customer_id != request.customer_id
        || formal_pending_digest_from_context(ord, &context) != Some(target)
    {
        return Err(conflict(
            "state_conflict",
            "该请求标识结果未确认且当前地址不匹配，禁止重发；请仅 GET 对账",
        )
        .with_hint(reconcile_hint(ord, &request.request_id)));
    }
    validate_address_columns(&context, false)?;
    let updated = Record {
        phase: Phase::Confirmed,
        attempted: Some(existing.attempted.unwrap_or(true)),
        error_code: None,
        updated_at: now_rfc3339(),
        ..existing.clone()
    };
    update_history(ledger, &mut history, &request.request_id, updated).map_err(|_| {
        ApiError::upstream_uncertain("已只读确认目标地址，但提交账本更新失败；禁止重发")
            .with_hint(reconcile_hint(ord, &request.request_id))
    })?;
    let reply = reply_from_context(ord, &context)?;
    tracing::info!(
        target: "shipping_address_modify",
        ord,
        customer_id = request.customer_id,
        request_id = %request.request_id,
        state = "confirmed",
        replayed = true,
        "未确认请求经只读对账收敛为已确认（零提交）"
    );
    Ok(success_json(reply, &request.request_id, true, true))
}

/// `POST /v1/contracts/{ord}/shipping-address-submissions`
pub(crate) async fn submit(
    cfg: &Config,
    upstream: &Upstream,
    session: Option<&Arc<SessionManager>>,
    ord: u64,
    headers: &HeaderMap,
    bytes: &Bytes,
) -> ApiResult<Value> {
    if !content_type_json(headers) {
        return Err(bad_request("Content-Type 必须为 application/json"));
    }
    // 拒绝重复 JSON 键，再按严格结构解析。
    observation::UniqueKeys::deserialize(&mut serde_json::Deserializer::from_slice(bytes))
        .map_err(|_| bad_request("请求体必须是合法且无重复键的 JSON"))?;
    let request: Request = serde_json::from_slice(bytes)
        .map_err(|_| bad_request("请求参数无效（未知键、缺失键或类型不符）"))?;
    validate_request(ord, &request)?;
    validate_gate(cfg)?;
    let session = session.ok_or_else(|| ApiError::config("网关未配置合同写入账号，未提交"))?;

    let request_id = request.request_id.clone();
    let digest = request_digest(ord, &request)?;
    let slot = journal::Slot::begin_address_modify(cfg, ord)?;
    let ledger = Ledger::open(cfg, ord, Some(&slot.origin))?;
    let history = ledger.load()?;
    if let Some(existing) = history.get(&request_id).cloned() {
        if existing.request_digest != digest {
            tracing::warn!(
                target: "shipping_address_modify",
                ord,
                customer_id = request.customer_id,
                request_id = %request_id,
                "相同请求标识但请求内容摘要不符，拒绝"
            );
            return Err(conflict(
                "state_conflict",
                "请求标识与原提交内容不符，拒绝重发",
            ));
        }
        return replay_existing(
            ReplayContext {
                upstream,
                session,
                ord,
                request: &request,
                slot: &slot,
                ledger: &ledger,
            },
            history,
            existing,
        )
        .await;
    }
    if slot.pending_present()? {
        return Err(conflict(
            "state_conflict",
            "同一合同已有收货地址写入正在执行或待对账，拒绝重复写入",
        )
        .with_hint(reconcile_hint(ord, &request_id)));
    }

    // 写前重读来源地址并冻结全部快照字段/地区/备注。
    let source = resolve_source_address(
        upstream,
        request.customer_id,
        &request.selection.address_id,
        &request.selection.expected_address_version,
    )
    .await?;
    validate_source_formal(&source)?;

    // 第一张 Modify 页：校验可编辑、客户、合同稳定投影与地址修订，并严格重建表单。
    let first_page = fetch_contract_modify_context(upstream, session, ord).await?;
    check_context(&first_page, ord, &request, "pre_submit_contract_version")?;
    validate_address_columns(&first_page, true)?;
    let first_matches = target_matches_source(&first_page.address, &source);
    if first_matches {
        let mut next = history.clone();
        let record = Record {
            request_digest: digest.clone(),
            target_digest: bytes_hex(&formal_pending_digest(
                ord,
                request.customer_id,
                Some(source.raw_id.as_str()),
                source.area_id.as_deref(),
                &source.snapshot,
                source.remark.as_deref(),
            )),
            phase: Phase::Confirmed,
            attempted: Some(false),
            error_code: None,
            updated_at: now_rfc3339(),
        };
        next.insert(request_id.clone(), record);
        ledger
            .write(&next)
            .map_err(|_| conflict("state_conflict", "提交账本不可用，未写入；请仅 GET 对账"))?;
        let reply = reply_from_context(ord, &first_page)?;
        tracing::info!(
            target: "shipping_address_modify",
            ord,
            customer_id = request.customer_id,
            request_id = %request_id,
            state = "confirmed",
            attempted = false,
            replayed = false,
            "目标地址已与合同当前地址一致，零提交幂等返回"
        );
        return Ok(success_json(reply, &request_id, false, false));
    }
    match &first_page.address.state {
        TargetAddressState::Occupied {
            unknown_extra: false,
            ..
        } if request.replace_existing => {}
        TargetAddressState::Occupied { .. } => {
            return Err(conflict(
                "address_conflict",
                "目标合同已有不同或部分人工收货信息（或备注），拒绝覆盖；未提交写入",
            )
            .with_hint(format!(
                "先 GET /v1/contracts/{ord}/shipping-address 核对；需换址时用户确认后传 replace_existing=true"
            )));
        }
        TargetAddressState::UnknownContent | TargetAddressState::Ambiguous => {
            return Err(upstream_err(
                "合同收货地址表存在无法识别或多行内容，不能当作空地址，拒绝写入",
            ));
        }
        TargetAddressState::Empty => {}
    }
    if first_page.address.rows.len() > 1 {
        return Err(logged_conflict(
            "state_conflict",
            "合同收货地址表有多行空白行，无法安全定位写入行；未提交写入",
            "pre_submit_address_rows",
            "address_rows",
        ));
    }
    let (initial_form, initial_tokens) = build_strict_form(&first_page, &source)?;

    // 第二张 Modify 页复读：捕获读后人工修改/并发变化。
    let second_page = fetch_contract_modify_context(upstream, session, ord).await?;
    check_context(
        &second_page,
        ord,
        &request,
        "pre_write_second_contract_version",
    )?;
    validate_address_columns(&second_page, true)?;
    if second_page.address.rows.len() != first_page.address.rows.len() {
        return Err(logged_conflict(
            "state_conflict",
            "读后合同发生其他变更（地址表格行数变化），拒绝整单覆盖；未提交",
            "reconcile_address_rows",
            "address_rows",
        ));
    }
    if target_matches_source(&second_page.address, &source) {
        return Err(logged_conflict(
            "state_conflict",
            "复读期间目标地址已与来源一致，拒绝把并发写入当作本次提交；未提交",
            "reconcile_target_appeared",
            "address_revision",
        ));
    }
    match &second_page.address.state {
        TargetAddressState::Occupied {
            unknown_extra: false,
            ..
        } if request.replace_existing => {}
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

    // 最终来源版本复查，防止合同读取期间来源地址被修改。
    let final_source = resolve_source_address(
        upstream,
        request.customer_id,
        &request.selection.address_id,
        &request.selection.expected_address_version,
    )
    .await?;
    if final_source != source {
        return Err(conflict(
            "address_changed",
            "提交前复查发现来源收货地址已变化，拒绝写入旧快照；未提交",
        ));
    }
    let (final_form, final_tokens) = build_strict_form(&second_page, &source)?;
    let initial_rest = strip_tokens(&initial_form, &initial_tokens)?;
    let final_rest = strip_tokens(&final_form, &final_tokens)?;
    if initial_rest != final_rest {
        let form_field = final_rest
            .iter()
            .find(|(key, value)| {
                initial_rest
                    .iter()
                    .find(|(other, _)| other == key)
                    .is_none_or(|(_, other_value)| other_value != value)
            })
            .or_else(|| {
                initial_rest
                    .iter()
                    .find(|(key, _)| !final_rest.iter().any(|(other, _)| other == key))
            })
            .map(|(key, _)| key.as_str())
            .unwrap_or("<shape>");
        tracing::warn!(
            target: "shipping_address_modify",
            ord,
            customer_id = request.customer_id,
            request_id = %request_id,
            form_field,
            "两次 Modify 读取的非令牌表单不一致，拒绝提交"
        );
        return Err(logged_conflict(
            "state_conflict",
            "合同表单在复读期间出现未知变化，未提交",
            "reconcile_form_snapshot",
            "contract_form",
        ));
    }
    // 复核两份页面的合同稳定投影相等（各自已对过 expected_contract_version）。
    if contract_revision(&first_page)? != contract_revision(&second_page)? {
        return Err(logged_conflict(
            "state_conflict",
            "合同稳定业务投影在复读期间变化，未提交",
            "reconcile_contract_revision",
            "contract_version",
        ));
    }

    // 提交前确认会话可用；登录失败属于提交前错误。
    session
        .cookie(false)
        .await
        .map_err(|err| ApiError::upstream(format!("获取合同写入会话失败，未提交：{err:#}")))?;

    let target_digest_bytes = formal_pending_digest(
        ord,
        request.customer_id,
        Some(source.raw_id.as_str()),
        source.area_id.as_deref(),
        &source.snapshot,
        source.remark.as_deref(),
    );
    let target_digest = bytes_hex(&target_digest_bytes);
    let sending_record = Record {
        request_digest: digest.clone(),
        target_digest: target_digest.clone(),
        phase: Phase::Sending,
        attempted: None,
        error_code: None,
        updated_at: now_rfc3339(),
    };
    let mut history = history;
    update_history(&ledger, &mut history, &request_id, sending_record.clone())
        .map_err(|_| conflict("state_conflict", "提交账本不可用，未提交保存请求"))?;
    let pending_record = match slot.prepare(target_digest_bytes) {
        Ok(record) => record,
        Err(err) => {
            let mut next = history.clone();
            next.remove(&request_id);
            let _ = ledger.write(&next);
            return Err(err);
        }
    };
    tracing::info!(
        target: "shipping_address_modify",
        ord,
        customer_id = request.customer_id,
        request_id = %request_id,
        state = "sending",
        "地址修改提交意图已落盘，准备单次保存"
    );

    let path = contract_modify_path(ord);
    // 写请求只发送一次；绝不自动重发保存 POST。
    let response = upstream
        .web_post_form_once_with(session, &path, &final_form)
        .await;

    match response {
        Ok(response) => {
            let readback = if response.status == 200 {
                readback_after_submit(
                    upstream,
                    session,
                    ord,
                    &second_page,
                    Some(&source),
                    &source.snapshot,
                    "",
                )
                .await
            } else {
                None
            };
            if let Some(context) = readback {
                if validate_address_columns(&context, false).is_ok() {
                    if slot.confirm(&pending_record).is_err() {
                        record_unknown(
                            &ledger,
                            &mut history,
                            &request_id,
                            &sending_record,
                            true,
                            "confirm_failed",
                        );
                        tracing::warn!(
                            target: "shipping_address_modify",
                            ord,
                            customer_id = request.customer_id,
                            request_id = %request_id,
                            submitted = true,
                            readback_confirmed = true,
                            "合同地址修改回读匹配但核销待核记录失败"
                        );
                        return Err(ApiError::upstream_uncertain(
                            "已提交并回读匹配，但核销持久化待核记录失败",
                        )
                        .with_hint(reconcile_hint(ord, &request_id)));
                    }
                    let confirmed = Record {
                        phase: Phase::Confirmed,
                        attempted: Some(true),
                        error_code: None,
                        updated_at: now_rfc3339(),
                        ..sending_record.clone()
                    };
                    if update_history(&ledger, &mut history, &request_id, confirmed).is_err() {
                        tracing::warn!(
                            target: "shipping_address_modify",
                            ord,
                            customer_id = request.customer_id,
                            request_id = %request_id,
                            submitted = true,
                            readback_confirmed = true,
                            "合同地址修改已回读确认但更新提交账本失败"
                        );
                        return Err(ApiError::upstream_uncertain(
                            "已提交并回读匹配，但更新提交账本失败；禁止重发",
                        )
                        .with_hint(reconcile_hint(ord, &request_id)));
                    }
                    let reply = reply_from_context(ord, &context)?;
                    tracing::info!(
                        target: "shipping_address_modify",
                        ord,
                        customer_id = request.customer_id,
                        request_id = %request_id,
                        submitted = true,
                        readback_confirmed = true,
                        state = "confirmed",
                        "合同收货地址修改提交后回读确认"
                    );
                    return Ok(success_json(reply, &request_id, true, false));
                }
            }
            let (error, code) = if response.status == 200 {
                match classify_shipping_save(&response.body) {
                    ShippingSaveOutcome::Saved => (
                        ApiError::readback_mismatch(
                            "智邦保存响应成功，但回读未能确认目标地址、合同稳定投影与结构均符合预期",
                        )
                        .with_hint(reconcile_hint(ord, &request_id)),
                        "readback_mismatch",
                    ),
                    ShippingSaveOutcome::Rejected(message) => (
                        conflict(
                            "upstream_rejected",
                            format!("智邦拒绝保存收货地址：{message}"),
                        )
                        .with_hint(reconcile_hint(ord, &request_id)),
                        "upstream_rejected",
                    ),
                    ShippingSaveOutcome::Duplicate => (
                        conflict(
                            "upstream_duplicate",
                            "智邦判定重复提交（已提交保存请求，目标快照未确认）",
                        )
                        .with_hint(reconcile_hint(ord, &request_id)),
                        "upstream_duplicate",
                    ),
                    ShippingSaveOutcome::Transient(message) => (
                        ApiError::upstream_uncertain(format!(
                            "智邦保存收货地址返回临时错误（已提交，结果未确认）：{message}"
                        ))
                        .with_hint(reconcile_hint(ord, &request_id)),
                        "upstream_uncertain",
                    ),
                    ShippingSaveOutcome::Unrecognized => (
                        ApiError::upstream_uncertain(
                            "无法识别智邦保存响应（已提交，结果未确认）",
                        )
                        .with_hint(reconcile_hint(ord, &request_id)),
                        "upstream_uncertain",
                    ),
                }
            } else {
                (
                    ApiError::upstream_uncertain(format!(
                        "智邦保存收货地址返回 HTTP {}，结果未知（已提交）",
                        response.status
                    ))
                    .with_hint(reconcile_hint(ord, &request_id)),
                    "upstream_uncertain",
                )
            };
            record_unknown(
                &ledger,
                &mut history,
                &request_id,
                &sending_record,
                true,
                code,
            );
            tracing::warn!(
                target: "shipping_address_modify",
                ord,
                customer_id = request.customer_id,
                request_id = %request_id,
                submitted = true,
                upstream_status = response.status,
                readback_confirmed = false,
                error_code = code,
                "合同收货地址修改提交后未确认"
            );
            Err(error)
        }
        Err(err) => {
            let timeout = error_is_timeout(&err);
            let (error, code) = if timeout {
                (
                    ApiError::upstream_timeout("提交合同收货地址超时，结果未知；已保留待核记录")
                        .with_hint(reconcile_hint(ord, &request_id)),
                    "upstream_timeout",
                )
            } else {
                (
                    ApiError::upstream_uncertain(
                        "提交合同收货地址时连接异常，结果未知；已保留待核记录",
                    )
                    .with_hint(reconcile_hint(ord, &request_id)),
                    "upstream_uncertain",
                )
            };
            record_unknown(
                &ledger,
                &mut history,
                &request_id,
                &sending_record,
                true,
                code,
            );
            tracing::warn!(
                target: "shipping_address_modify",
                ord,
                customer_id = request.customer_id,
                request_id = %request_id,
                submitted = true,
                timeout,
                readback_confirmed = false,
                error_code = code,
                "合同收货地址修改提交异常，结果未知"
            );
            Err(error)
        }
    }
}

/// `GET /v1/contracts/{ord}/shipping-address-submissions/{request_id}`
pub(crate) fn lookup(cfg: &Config, ord: u64, request_id: &str) -> ApiResult<Value> {
    validate_ord(ord)?;
    if !valid_uuid_v4(request_id) {
        return Err(bad_request("request_id 必须为规范小写 UUIDv4"));
    }
    validate_gate(cfg)?;
    let ledger = Ledger::open(cfg, ord, None)?;
    let history = ledger.load()?;
    let record = history.get(request_id).ok_or_else(|| {
        ApiError::not_found("无此合同地址修改提交记录").with_hint(
            "查询不存在不能推断保存未发送；请只读 GET /v1/contracts/{ord}/shipping-address 对账",
        )
    })?;
    lookup_json(ord, request_id, record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tokens_page(root: &mut Value, root_token: &str, leaf_token: &str) {
        root["savetimestamp"] = json!(root_token);
        root["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "dbname": "TimeStamp",
                "uitype": "hiddenbox",
                "value": leaf_token
            }));
    }

    fn synthetic_tokens_root() -> Value {
        json!({
            "uistate": "modify",
            "savetimestamp": "ROOT-1",
            "ord": 48,
            "groups": [{"fields": [{"dbname": "company", "uitype": "textbox", "value": "7"}]}],
            "layers": []
        })
    }

    #[test]
    fn token_whitelist_requires_exact_unique_shapes() {
        let mut root = synthetic_tokens_root();
        tokens_page(&mut root, "ROOT-1", "LEAF-1");
        let page = contracts::ContractPage {
            savetimestamp: "ROOT-1".into(),
            uistate: "modify".into(),
            uistate_text: "修改".into(),
            root,
        };
        let tokens = collect_tokens(&page).unwrap();
        assert_eq!(tokens.root, "ROOT-1");
        assert_eq!(tokens.leaf, "LEAF-1");

        let mut textbox_root = synthetic_tokens_root();
        tokens_page(&mut textbox_root, "ROOT-1", "LEAF-2");
        textbox_root["groups"][0]["fields"][1]["uitype"] = json!("textbox");
        let textbox_page = contracts::ContractPage {
            savetimestamp: "ROOT-1".into(),
            uistate: "modify".into(),
            uistate_text: "修改".into(),
            root: textbox_root,
        };
        assert_eq!(collect_tokens(&textbox_page).unwrap().leaf, "LEAF-2");

        // 缺失叶令牌、重复、大小写/空白变体、错误 uitype、非字符串值均 fail closed。
        for mutate in [
            |root: &mut Value| {
                root["groups"][0]["fields"].as_array_mut().unwrap().pop();
            },
            |root: &mut Value| {
                root["groups"][0]["fields"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"dbname":"TimeStamp","uitype":"hiddenbox","value":"LEAF-2"}));
            },
            |root: &mut Value| {
                root["groups"][0]["fields"][1]["dbname"] = json!("timestamp");
            },
            |root: &mut Value| {
                root["groups"][0]["fields"][1]["dbname"] = json!(" TimeStamp ");
            },
            |root: &mut Value| {
                root["groups"][0]["fields"][1]["uitype"] = json!("textarea");
            },
            |root: &mut Value| {
                root["groups"][0]["fields"][1]["value"] = json!(123);
            },
            |root: &mut Value| {
                root["groups"][0]["fields"][1]["value"] = json!("LEAF 1");
            },
        ] {
            let mut bad = synthetic_tokens_root();
            tokens_page(&mut bad, "ROOT-1", "LEAF-1");
            mutate(&mut bad);
            let page = contracts::ContractPage {
                savetimestamp: "ROOT-1".into(),
                uistate: "modify".into(),
                uistate_text: "修改".into(),
                root: bad,
            };
            assert!(collect_tokens(&page).is_err());
        }
    }

    #[test]
    fn strip_tokens_only_exempts_exact_known_entries_and_checks_values() {
        let tokens = ModifyTokens {
            root: "ROOT-1".into(),
            leaf: "LEAF-1".into(),
        };
        let form = vec![
            (ROOT_TOKEN_FORM_KEY.into(), "ROOT-1".into()),
            (TARGET_TOKEN_FORM_KEY.into(), "LEAF-1".into()),
            ("b_f_sv_remark".into(), "keep".into()),
        ];
        assert_eq!(
            strip_tokens(&form, &tokens).unwrap(),
            vec![("b_f_sv_remark".into(), "keep".into())]
        );
        let mut wrong_leaf = form.clone();
        wrong_leaf[1].1 = "LEAF-OLD".into();
        assert!(strip_tokens(&wrong_leaf, &tokens).is_err());
        let mut missing_leaf: Vec<_> = form
            .iter()
            .filter(|(k, _)| k != TARGET_TOKEN_FORM_KEY)
            .cloned()
            .collect();
        assert!(strip_tokens(&missing_leaf, &tokens).is_err());
        missing_leaf.push(("b_f_sv_timestamp".into(), "LEAF-1".into()));
        assert!(strip_tokens(&missing_leaf, &tokens).is_err());
        let mut duplicate = form.clone();
        duplicate.push((TARGET_TOKEN_FORM_KEY.into(), "LEAF-1".into()));
        assert!(strip_tokens(&duplicate, &tokens).is_err());
    }

    #[test]
    fn request_validation_is_strict() {
        let request_id = "9f1c7d1e-6a4c-4c1e-9e0e-6d6b2a1f0c11".to_string();
        let address_id = make_address_id(7, "101");
        let snapshot = ShippingSnapshot {
            recipient: Some("张三".into()),
            mobile: Some("13800000000".into()),
            phone: None,
            address: Some("示例路 1 号".into()),
            postal_code: Some("310000".into()),
        };
        let version = make_address_version(7, &address_id, &snapshot, None);
        let valid = Request {
            request_id,
            customer_id: 7,
            expected_contract_version: "r1".into(),
            expected_address_revision: "rev".into(),
            replace_existing: false,
            selection: Selection {
                address_id,
                expected_address_version: version,
            },
        };
        validate_request(48, &valid).unwrap();
        for bad in [
            Request {
                request_id: "bad".into(),
                ..valid.clone()
            },
            Request {
                customer_id: 0,
                ..valid.clone()
            },
            Request {
                expected_contract_version: " r1".into(),
                ..valid.clone()
            },
            Request {
                expected_address_revision: "".into(),
                ..valid.clone()
            },
            Request {
                selection: Selection {
                    address_id: "sa_bad".into(),
                    ..valid.selection.clone()
                },
                ..valid.clone()
            },
            Request {
                selection: Selection {
                    expected_address_version: "v1_bad".into(),
                    ..valid.selection.clone()
                },
                ..valid.clone()
            },
        ] {
            assert!(validate_request(48, &bad).is_err());
        }
        assert!(validate_request(0, &valid).is_err());
    }

    #[test]
    fn schema_and_digest_are_stable_and_hex_round_trip() {
        let bytes = [7u8; 32];
        let text = bytes_hex(&bytes);
        assert_eq!(decode_hex_32(&text), Some(bytes));
        assert_eq!(decode_hex_32("bad"), None);
        let request = Request {
            request_id: "9f1c7d1e-6a4c-4c1e-9e0e-6d6b2a1f0c11".into(),
            customer_id: 7,
            expected_contract_version: "r1".into(),
            expected_address_revision: "rev".into(),
            replace_existing: false,
            selection: Selection {
                address_id: make_address_id(7, "101"),
                expected_address_version: make_address_version(
                    7,
                    &make_address_id(7, "101"),
                    &ShippingSnapshot {
                        recipient: Some("张三".into()),
                        mobile: None,
                        phone: None,
                        address: Some("示例路".into()),
                        postal_code: None,
                    },
                    None,
                ),
            },
        };
        let a = request_digest(48, &request).unwrap();
        let b = request_digest(48, &request).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, request_digest(49, &request).unwrap());
    }

    #[test]
    fn address_column_contract_rejects_shape_and_save_flag_changes() {
        // Exercise the real page parser's addresslist shape through a synthetic form fixture.
        let mut root = synthetic_tokens_root();
        root["layers"] = json!([{"children":[{"id":"addresslist","headers":[
            {"dbname":"addressId","cansave":true},
            {"dbname":"receiver","cansave":true,"uitype":"linkbox"},
            {"dbname":"mobile","cansave":false},
            {"dbname":"phone","cansave":false},
            {"dbname":"AllAddress","cansave":false},
            {"dbname":"zip","cansave":false},
            {"dbname":"DeliveryRemark","cansave":false},
            {"dbname":"Areaid","cansave":true}
        ],"rows":[["0",{"fieldvalue":"","links":[]},"",""," ","","","0"]]}]}]);
        root["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"addresslist","uitype":"listview","value":""}));
        root["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"contractlist","uitype":"listview","value":""}));
        // This test uses parser/context internals in sibling tests, so test the grid
        // metadata directly here: exact names and true-save set are the invariant.
        let grid = contracts::find_grid_by_id(&root, ADDRESS_LIST_ID).unwrap();
        assert_eq!(grid.headers.len(), 8);
        assert_eq!(
            contracts::save_columns(grid)
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<BTreeSet<_>>(),
            ["addressId", "receiver", "Areaid"].into_iter().collect()
        );
        root["layers"][0]["children"][0]["headers"][7]["dbname"] = json!("AreaID");
        let page = contracts::ContractPage {
            savetimestamp: "ROOT-1".into(),
            uistate: "modify".into(),
            uistate_text: "修改".into(),
            root,
        };
        let context = build_contract_context(page).unwrap();
        assert!(validate_address_columns(&context, true).is_err());
    }
}
