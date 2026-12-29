//! HTTP 接口层：健康检查、会话、价格方案、OpenAPI 转发、逆向页面透传。

use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::contracts::{self, RowUpdate};
use crate::error::{ApiError, ApiResult};
use crate::fields::FieldOptions;
use crate::logistics::Logistics;
use crate::schemes::{Lookup, Syncer};
use crate::session::SessionManager;
use crate::shipping::{self, SetShippingRequest};
use crate::upstream::Upstream;
use crate::Config;

pub struct AppState {
    pub cfg: Arc<Config>,
    pub upstream: Arc<Upstream>,
    pub syncer: Arc<Syncer>,
    /// 合同明细写入会话（ZB_SAVE_USER）；未配置时 /v1/contracts 路由返回配置错误。
    pub save_session: Option<Arc<SessionManager>>,
    /// 自定义字段下拉选项（只读合同添加页，整页缓存 + 单飞）。
    pub fields: Arc<FieldOptions>,
    /// 物流公司实时列表（只读设置物流公司页 + ?jax=zb 回调，整列表缓存 + 单飞）。
    pub logistics: Arc<Logistics>,
    pub started: Instant,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route(
            "/v1/contracts/{ord}/shipping-address/manual",
            axum::routing::put(manual_shipping),
        )
        .route("/v1/contracts/capabilities", get(contract_capabilities))
        .route("/v1/session", get(session_status))
        .route("/v1/session/login", post(session_login))
        .route("/v1/price-schemes", get(schemes))
        .route("/v1/price-schemes/refresh", post(refresh))
        .route("/v1/price-schemes/lookup", get(lookup))
        .route("/v1/price-schemes/{id}", get(scheme_detail))
        // 合同明细自定义字段：OpenAPI 写不进，走老版 WebForms 保存。
        .route(
            "/v1/contracts/{ord}/detail-fields",
            post(contract_detail_fields),
        )
        .route(
            "/v1/contracts/{ord}/completion-submissions",
            post(contracts::submissions::submit),
        )
        .route(
            "/v1/contracts/{ord}/completion-submissions/{request_id}",
            get(contracts::submissions::lookup),
        )
        .route(
            "/v1/contracts/{ord}/detail-submissions",
            post(contracts::submissions::submit),
        )
        .route(
            "/v1/contracts/{ord}/detail-submissions/{request_id}",
            get(contracts::submissions::lookup),
        )
        .route(
            "/v1/customers/{customer_id}/shipping-addresses",
            get(customer_shipping_addresses),
        )
        .route(
            "/v1/contracts/{ord}/shipping-address",
            get(get_contract_shipping_address).put(set_contract_shipping_address),
        )
        .route(
            "/v1/contracts/{ord}/shipping-address-submissions",
            post(address_modify_submit),
        )
        .route(
            "/v1/contracts/{ord}/shipping-address-submissions/{request_id}",
            get(address_modify_lookup),
        )
        .route(
            "/v1/contracts/{ord}/shipping-observation",
            post(shipping_observation),
        )
        // 自定义字段下拉选项：读只读的合同添加页，绝不用合同修改页。
        .route("/v1/fields/{dbname}/options", get(field_options))
        // 物流公司实时列表：只读「设置物流公司」页。
        .route("/v1/logistics-companies", get(logistics_companies))
        .route(
            "/v1/products/{product_id}/invoice-types",
            get(product_invoice_types),
        )
        .route("/v1/openapi/{*path}", any(forward_openapi))
        .route("/v1/mobile/{*path}", any(forward_mobile))
        // 兼容别名：主系统把智邦地址直接指向网关时，原有路径无需改动。
        .route("/webapi/v3/{*path}", any(forward_openapi))
        .route("/sysa/mobilephone/{*path}", any(forward_mobile))
        .route("/v1/raw", get(raw_page))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .layer(middleware::from_fn(observation_cache_policy))
        .with_state(state)
}

async fn observation_cache_policy(request: axum::extract::Request, next: Next) -> Response {
    let observation = request.uri().path().ends_with("/shipping-address/manual")
        || request.uri().path().ends_with("/shipping-observation")
        || request.uri().path().ends_with("/shipping-address")
        || request.uri().path().ends_with("/shipping-addresses")
        || request
            .uri()
            .path()
            .contains("/shipping-address-submissions")
        || request.uri().path().contains("/detail-submissions")
        || request.uri().path().contains("/completion-submissions");
    let mut response = next.run(request).await;
    if observation {
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
    }
    response
}

/// 免鉴权路径白名单：只有健康检查。使用精确匹配，避免 /healthzfoo 被误豁免。
const AUTH_EXEMPT_PATHS: &[&str] = &["/healthz"];

fn auth_exempt(path: &str) -> bool {
    AUTH_EXEMPT_PATHS.contains(&path)
}

/// 可选的 Bearer 鉴权：配置了 ZB_ACCESS_TOKEN 才生效；白名单路径不校验。
async fn guard(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if auth_exempt(request.uri().path()) {
        return next.run(request).await;
    }
    let is_list = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .is_some_and(|path| path.as_str() == "/v1/customers/{customer_id}/shipping-addresses");
    let bearer = |value: &HeaderValue, token: &str| {
        value
            .to_str()
            .ok()
            .and_then(|raw| raw.strip_prefix("Bearer "))
            == Some(token)
    };
    if is_list {
        if let Some(token) = state
            .cfg
            .access_token
            .as_deref()
            .or(state.cfg.shipping_list_token.as_deref())
        {
            if request.method() != Method::GET
                || headers.get_all("authorization").iter().count() != 1
                || !headers
                    .get("authorization")
                    .is_some_and(|value| bearer(value, token))
            {
                return ApiError::unauthorized("客户地址列表需要唯一 Bearer 鉴权").into_response();
            }
            return next.run(request).await;
        }
    } else if state.cfg.access_token.is_none()
        && state
            .cfg
            .shipping_list_token
            .as_deref()
            .is_some_and(|token| {
                headers
                    .get_all("authorization")
                    .iter()
                    .any(|value| bearer(value, token))
            })
    {
        return ApiError::unauthorized("列表令牌仅限客户地址 GET").into_response();
    }
    if (request.uri().path().contains("/detail-submissions")
        || request.uri().path().contains("/completion-submissions"))
        && (state
            .cfg
            .access_token
            .as_deref()
            .is_none_or(|token| token.trim().is_empty())
            || headers.get_all("authorization").iter().count() != 1)
    {
        return ApiError::unauthorized("明细提交需要唯一 Bearer 鉴权").into_response();
    }
    let Some(expected) = &state.cfg.access_token else {
        return next.run(request).await;
    };
    let provided = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    if provided == Some(expected.as_str()) {
        next.run(request).await
    } else {
        ApiError::unauthorized("缺少或错误的 Bearer Token").into_response()
    }
}

// 每次启动独立标识。只有单独构建并显式启动的回环实例可以声明合成回执。
async fn contract_capabilities(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    if state
        .cfg
        .access_token
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        return Err(ApiError::unauthorized("能力查询需要配置 Bearer 鉴权"));
    }
    static INSTANCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let instance = INSTANCE.get_or_init(|| {
        let mut b = rand::random::<[u8; 16]>();
        b[6] = (b[6] & 15) | 0x40;
        b[8] = (b[8] & 63) | 0x80;
        let s = format!("{:032x}", u128::from_be_bytes(b));
        format!(
            "{}-{}-{}-{}-{}",
            &s[..8],
            &s[8..12],
            &s[12..16],
            &s[16..20],
            &s[20..]
        )
    });
    let simulator = cfg!(feature = "shipping-simulator") && state.cfg.shipping_simulator();
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(300))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let data = json!({
        "schema":"contract-capabilities/v1", "instance":instance,
        "environment": if simulator {"simulator"} else {"production"},
        "tenant": if simulator {"loopback"} else {""},
        "issuer": if simulator {"shipping-loopback"} else {"zhibang-bridge"},
        "revision":"1", "expires_at":expires,
        "proof_ref":if simulator {"loopback/receipt/v1"} else {""},
        "create":{"mode":if simulator {"receipt_ord"} else {"none"}},
        "customer":if simulator {json!({"namespace":"mobile.customer.ord","selector":"CompanyId","receipt_id":"Data.CompanyId","detail_id":"Data.CompanyId"})} else {json!({"namespace":"","selector":"","receipt_id":"","detail_id":""})},
        "approval":{"required":false,"source":"Data.SpStatus","status_map_version":if simulator {"approval/v1"} else {""}},
        "completion":{"submission_schema":if contracts::submissions::completion_enabled(&state) {contracts::submissions::COMPLETION} else {""},"write_guard":"none"},
        "detail":{"read_schema":if simulator {"contract-detail/v1"} else {""},"write_guard":"none","proof_ref":"",
            "submission_schema":if contracts::submissions::enabled(&state) {contracts::submissions::SCHEMA} else {""}},
        "shipping":{"manual_write":state.cfg.manual_shipping_available(),"modify_write":state.cfg.address_modify_available(),"version":shipping::CONTRACT_VERSION,"list":state.cfg.shipping_customer_list_read_enabled(),"read":state.cfg.shipping_contract_read_enabled(),"write_guard":if simulator && state.cfg.shipping_write_available() {"atomic_version"} else {"none"},"proof_ref":if simulator && state.cfg.shipping_write_available() {"loopback/shipping/atomic/v1"} else {""}}
    });
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(data),
    )
        .into_response())
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mirror = state.syncer.mirror().snapshot().await;
    let session = state.upstream.session().status().await;
    let (hits, misses, entries) = state.upstream.cache_stats();
    Json(json!({
        "ok": true,
        "service": "zhibang-bridge",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_s": state.started.elapsed().as_secs(),
        "base_url": state.cfg.base_url,
        "session": session,
        "price_schemes": {
            "count": mirror.schemes.len(),
            "refreshed_at": mirror.refreshed_at,
            "last_error": state.syncer.mirror().last_error().await,
        },
        "forward_cache": {
            "enabled": state.cfg.forward_cache_ttl.as_secs() > 0,
            "ttl_s": state.cfg.forward_cache_ttl.as_secs(),
            "hits": hits,
            "misses": misses,
            "entries": entries,
        },
        "contract_save": {
            "configured": state.save_session.is_some(),
        },
        "features": {
            "shipping_addresses": {
                "contract_version": crate::shipping::CONTRACT_VERSION,
                "simulator": state.cfg.shipping_simulator(),
                "read_enabled": state.cfg.shipping_customer_list_read_enabled(),
                "manual_write_enabled": state.cfg.manual_shipping_available(),
                "address_modify_enabled": state.cfg.address_modify_available(),
                "contract_read_enabled": state.cfg.shipping_contract_read_enabled(),
                "write_enabled": state.cfg.shipping_write_available(),
                "observation_enabled": state.cfg.shipping_observation_enabled,
                "trusted_creation_enabled": false,
                "approval_submission_enabled": false,
            }
        }
    }))
}

async fn session_status(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "ok": true, "session": state.upstream.session().status().await }))
}

async fn session_login(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    state.upstream.session().cookie(true).await?;
    Ok(Json(
        json!({ "ok": true, "session": state.upstream.session().status().await }),
    ))
}

async fn schemes(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mirror = state.syncer.mirror().snapshot().await;
    let items: Vec<Value> = mirror
        .schemes
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "title": s.title,
                "is_tax": s.is_tax,
                "customers": s.customers.iter().map(|c| json!({
                    "customer_id": c.customer_id,
                    "customer_name": c.customer_name,
                    "customer_code": c.customer_code,
                })).collect::<Vec<_>>(),
                "items_count": s.items.len(),
                "effect_from": s.effect_from,
                "effect_to": s.effect_to,
                "order_index": s.order_index,
                "refreshed_at": s.fetched_at,
            })
        })
        .collect();
    Json(json!({
        "ok": true,
        "refreshed_at": mirror.refreshed_at,
        "count": mirror.schemes.len(),
        "schemes": items,
    }))
}

async fn scheme_detail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<u64>,
) -> ApiResult<Json<Value>> {
    match state.syncer.mirror().scheme(id).await {
        Some(scheme) => Ok(Json(json!({ "ok": true, "scheme": scheme }))),
        None => Err(ApiError::not_found(format!("镜像里没有价格方案 {id}"))),
    }
}

#[derive(serde::Deserialize)]
struct LookupQuery {
    customer_id: Option<String>,
    product_id: Option<String>,
    unit_id: Option<String>,
}

fn query_id(name: &str, raw: &Option<String>) -> ApiResult<u64> {
    let Some(raw) = raw.as_deref().map(str::trim).filter(|v| !v.is_empty()) else {
        return Err(ApiError::bad(format!("缺少查询参数 {name}")));
    };
    raw.parse::<u64>()
        .map_err(|_| ApiError::bad(format!("{name} 必须是数字：{raw}")))
}

async fn lookup(
    State(state): State<Arc<AppState>>,
    Query(query): Query<LookupQuery>,
) -> ApiResult<Json<Value>> {
    let customer_id = query_id("customer_id", &query.customer_id)?;
    let product_id = query_id("product_id", &query.product_id)?;
    let unit_id = match query
        .unit_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| ApiError::bad(format!("unit_id 必须是数字：{raw}")))?,
        None => 0,
    };
    let result: Lookup = state
        .syncer
        .mirror()
        .lookup(customer_id, product_id, unit_id)
        .await;
    Ok(Json(json!({ "ok": true, "lookup": result })))
}

async fn refresh(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let summary = state.syncer.refresh("manual").await?;
    Ok(Json(json!({ "ok": true, "sync": summary })))
}

/// OpenAPI 透传：/v1/openapi/sales/contract/detail → {base}/webapi/v3/sales/contract/detail
async fn forward_openapi(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    method: Method,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> ApiResult<Response> {
    forward_to(
        state,
        method,
        headers,
        query,
        body,
        format!("/webapi/v3/{path}"),
        false,
    )
    .await
}

/// 移动端接口透传：/v1/mobile/salesmanage/product/billlist.asp → {base}/sysa/mobilephone/...
async fn forward_mobile(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    method: Method,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> ApiResult<Response> {
    forward_to(
        state,
        method,
        headers,
        query,
        body,
        format!("/sysa/mobilephone/{path}"),
        true,
    )
    .await
}

/// 需要网关身份、但网关没配 OpenAPI 账号时，直接 500 config_error，不发上游请求。
///
/// 调用方自带身份（OpenAPI 的 ZBAPI-Token 或移动端 body.session）时照常转发，网关不替他换身份。
fn gateway_identity_precheck(
    cfg: &Config,
    mobile: bool,
    caller_token: Option<&str>,
    body: Option<&Bytes>,
) -> ApiResult<()> {
    let caller_has_identity = if mobile {
        crate::upstream::body_session(body).is_some()
    } else {
        caller_token.is_some_and(|token| !token.is_empty())
    };
    if caller_has_identity || cfg.has_api_credentials() {
        return Ok(());
    }
    Err(ApiError::config(
        "网关未配置智邦 OpenAPI 账号，无法以网关身份转发；调用方也未提供 ZBAPI-Token 或移动端 session",
    )
    .with_hint(
        "在 .env 设置 ZB_API_USER / ZB_API_PASSWORD（或 *_FILE 变体）后重启网关；或让调用方自带 ZBAPI-Token（OpenAPI） / body.session（移动端）",
    ))
}

async fn forward_to(
    state: Arc<AppState>,
    method: Method,
    headers: HeaderMap,
    query: Option<String>,
    body: Bytes,
    mut target: String,
    mobile: bool,
) -> ApiResult<Response> {
    let started = Instant::now();
    if let Some(query) = query.filter(|q| !q.is_empty()) {
        target.push('?');
        target.push_str(&query);
    }
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let payload = if body.is_empty() { None } else { Some(body) };
    // 调用方自带智邦 token 时按调用方身份转发，保留智邦侧的审计归属。
    let caller_token = headers
        .get("zbapi-token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // 需要网关身份、但网关没配 OpenAPI 账号时直接 500 config_error，不发上游请求。
    gateway_identity_precheck(
        &state.cfg,
        mobile,
        caller_token.as_deref(),
        payload.as_ref(),
    )?;

    let result = if mobile {
        state
            .upstream
            .mobile(method.clone(), &target, payload, content_type)
            .await
    } else {
        state
            .upstream
            .openapi(method.clone(), &target, payload, content_type, caller_token)
            .await
    };
    match result {
        Ok(response) => {
            tracing::info!(
                target: "http",
                method = %method,
                path = %target,
                status = response.status,
                upstream_ms = response.upstream_ms,
                total_ms = started.elapsed().as_millis() as u64,
                cached = response.cached,
                identity = response.identity,
                bytes = response.body.len(),
                "转发完成"
            );
            let mut out = Response::new(axum::body::Body::from(response.body));
            *out.status_mut() =
                StatusCode::from_u16(response.status).unwrap_or(StatusCode::BAD_GATEWAY);
            if let Some(ct) = response.content_type {
                if let Ok(value) = HeaderValue::from_str(&ct) {
                    out.headers_mut()
                        .insert(axum::http::header::CONTENT_TYPE, value);
                }
            }
            out.headers_mut().insert(
                "x-bridge-cache",
                HeaderValue::from_static(if response.cached { "hit" } else { "miss" }),
            );
            out.headers_mut().insert(
                "x-bridge-identity",
                HeaderValue::from_static(response.identity),
            );
            Ok(out)
        }
        Err(err) => {
            tracing::warn!(
                target: "http",
                method = %method,
                path = %target,
                total_ms = started.elapsed().as_millis() as u64,
                error = %format!("{err:#}"),
                "转发失败"
            );
            Err(ApiError::from(err))
        }
    }
}

#[derive(serde::Deserialize)]
struct RawQueryParams {
    path: String,
}

/// 逆向排障入口：原样返回某个 Web 页面文本。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DetailFieldsRequest {
    /// 默认业务类型，可被行级 business_type 覆盖。
    #[serde(default)]
    business_type: Option<String>,
    rows: Vec<DetailRowRequest>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DetailRowRequest {
    /// 智邦合同明细行 Id（合同详情 contractlist[].Id）。
    pub(crate) row_id: i64,
    #[serde(default)]
    pub(crate) business_type: Option<String>,
    /// 其它明细列：页面 dbname → 文本值；数值列也按字符串原样提交。
    #[serde(default)]
    pub(crate) fields: std::collections::BTreeMap<String, String>,
}

/// 合同明细自定义字段写入（业务类型 / 销售行为）。
///
/// OpenAPI 的 contract/add 会静默忽略这些字段，只有老版单据保存能写进去，
/// 因此这里用独立的写入账号会话复现浏览器保存。
async fn contract_detail_fields(
    State(state): State<Arc<AppState>>,
    Path(ord): Path<u64>,
    payload: Result<Json<DetailFieldsRequest>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    // 统一映射成 400 bad_request：拼错键名、缺 Content-Type、JSON 语法错误都不该落成 422。
    let Json(request) = payload.map_err(|rejection| ApiError::bad(rejection.body_text()))?;
    let Some(session) = state.save_session.as_ref() else {
        return Err(ApiError::config("网关未配置合同明细写入账号").with_hint(
            "设置 ZB_SAVE_USER / ZB_SAVE_PASSWORD（账号需具备智邦「合同修改」权限）后重启网关",
        ));
    };
    let default_type = request.business_type.unwrap_or_default();
    let updates: Vec<RowUpdate> = request
        .rows
        .into_iter()
        .map(|row| RowUpdate {
            row_id: row.row_id,
            business_type: row.business_type.unwrap_or_else(|| default_type.clone()),
            fields: row.fields,
        })
        .collect();
    // 明细和地址均提交整单。关闭改址开关后仍需检查历史待核记录。
    let _slot = shipping::journal::Slot::begin(&state.cfg, ord)?;
    let report = contracts::save_business_types(&state.upstream, session, ord, &updates)
        .await
        .map_err(ApiError::from)?;
    tracing::info!(
        target: "contracts",
        ord,
        rows = report.rows.len(),
        attempts = report.attempts,
        notes = report.notes.len(),
        "合同明细字段写入完成"
    );
    Ok(Json(json!({ "ok": true, "report": report })))
}

/// 路径里的客户/合同 ID：只接受规范的十进制正整数（不含前导零）。
pub(crate) fn path_positive_id(name: &str, raw: &str) -> ApiResult<u64> {
    if raw.is_empty()
        || (raw.len() > 1 && raw.starts_with('0'))
        || !raw.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ApiError::bad(format!(
            "{name} 必须是规范的十进制正整数（不含前导零）：{raw}"
        )));
    }
    let value = raw
        .parse::<u64>()
        .map_err(|_| ApiError::bad(format!("{name} 超出 u64 范围：{raw}")))?;
    if value == 0 {
        return Err(ApiError::unprocessable(format!("{name} 必须是正整数")));
    }
    Ok(value)
}

async fn product_invoice_types(
    State(state): State<Arc<AppState>>,
    Path(raw): Path<String>,
) -> ApiResult<Json<Value>> {
    let product_id = path_positive_id("product_id", &raw)?;
    let page = state
        .upstream
        .web_get(&format!("/SYSA/product/content.asp?ord={product_id}"))
        .await?;
    if page.status != 200 {
        return Err(ApiError::upstream(format!(
            "商品档案返回 HTTP {}",
            page.status
        )));
    }
    let types = crate::invoice_types::parse(&page.body)
        .ok_or_else(|| ApiError::upstream("商品档案的可开具票据类型字段缺失或格式异常"))?;
    Ok(Json(
        json!({"ok":true,"product_id":product_id,"invoice_types":types}),
    ))
}

/// 客户收货地址列表：GET /v1/customers/{customer_id}/shipping-addresses
async fn customer_shipping_addresses(
    State(state): State<Arc<AppState>>,
    Path(customer_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let customer_id = path_positive_id("customer_id", &customer_id)?;
    let reply = shipping::list_customer_addresses(&state.cfg, &state.upstream, customer_id).await?;
    Ok(Json(json!({
        "ok": true,
        "customer_id": reply.customer_id,
        "addresses": reply.addresses,
    })))
}

/// 独立核对 OpenAPI 详情，无 Web 会话、修改锁或日志核销。
async fn shipping_observation(
    State(state): State<Arc<AppState>>,
    Path(ord): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<shipping::observation::Request>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    if !state.cfg.shipping_observation_enabled {
        return Err(ApiError::config("未启用 OpenAPI 收货地址只读核对"));
    }
    if state
        .cfg
        .access_token
        .as_deref()
        .is_none_or(|token| token.trim().is_empty())
    {
        return Err(ApiError::unauthorized("核对需要配置 Bearer 鉴权"));
    }
    let ord = path_positive_id("ord", &ord)?;
    let Json(request) = payload.map_err(|_| ApiError::bad("核对请求格式无效"))?;
    request.validate()?;
    let token = headers
        .get("zbapi-token")
        .map(|v| {
            v.to_str()
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| ApiError::bad("调用方身份无效"))
        })
        .transpose()?;
    gateway_identity_precheck(&state.cfg, false, token.as_deref(), None)?;
    let result = state
        .upstream
        .openapi(
            Method::POST,
            "/webapi/v3/sales/contract/detail",
            Some(Bytes::from(json!({"ord":ord}).to_string())),
            None,
            token,
        )
        .await
        .map_err(|_| ApiError::upstream("读取 OpenAPI 合同详情失败"))?;
    if result.status != 200 {
        return Err(ApiError::upstream("OpenAPI 详情 HTTP 状态异常"));
    }
    let observation =
        shipping::observation::parse(&result.body, ord, &request, state.cfg.shipping_simulator())
            .map_err(|_| ApiError::upstream("无法确认合同编号、地址或详情结构"))?;
    Ok(Json(observation))
}

async fn address_modify_submit(
    State(state): State<Arc<AppState>>,
    Path(ord): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Json<Value>> {
    let started = Instant::now();
    let request_id = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|value| {
            value
                .get("request_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let ord = match path_positive_id("ord", &ord) {
        Ok(ord) => ord,
        Err(error) => {
            tracing::warn!(
                target: "shipping_address_modify", request_id = %request_id,
                stage = "path_validation", submitted = false, status = error.status.as_u16(),
                error_code = error.code, total_ms = started.elapsed().as_millis() as u64,
                "合同地址修改 POST 路径校验拒绝"
            );
            return Err(error);
        }
    };
    let result = shipping::address_modify::submit(
        &state.cfg,
        &state.upstream,
        state.save_session.as_ref(),
        ord,
        &headers,
        &bytes,
    )
    .await;
    match &result {
        Ok(reply) => tracing::info!(
            target: "shipping_address_modify", ord, request_id = %request_id,
            state = reply["state"].as_str().unwrap_or("unknown"),
            submitted = reply["attempted"].as_bool().unwrap_or(false),
            total_ms = started.elapsed().as_millis() as u64,
            "合同地址修改 HTTP POST 响应"
        ),
        Err(error) => tracing::warn!(
            target: "shipping_address_modify", ord, request_id = %request_id,
            submitted = false, status = error.status.as_u16(), error_code = error.code,
            total_ms = started.elapsed().as_millis() as u64,
            "合同地址修改 HTTP POST 拒绝"
        ),
    }
    result.map(Json)
}

async fn address_modify_lookup(
    State(state): State<Arc<AppState>>,
    Path((ord, request_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let ord = path_positive_id("ord", &ord)?;
    let reply = shipping::address_modify::lookup(&state.cfg, ord, &request_id)?;
    Ok(Json(reply))
}

async fn manual_shipping(
    State(state): State<Arc<AppState>>,
    Path(ord): Path<String>,
    payload: Result<Json<shipping::ManualAddress>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(request) = payload.map_err(|_| ApiError::bad("手动改址参数无效"))?;
    let reply = shipping::manual_address(
        &state.cfg,
        &state.upstream,
        state.save_session.as_ref(),
        path_positive_id("ord", &ord)?,
        request,
    )
    .await?;
    Ok(Json(
        json!({"ok":true,"ord":reply.ord,"customer_id":reply.customer_id,"contract_version":reply.contract_version,"address_revision":reply.address_revision,"shipping_address":reply.shipping_address}),
    ))
}

/// 合同当前收货地址：GET /v1/contracts/{ord}/shipping-address
async fn get_contract_shipping_address(
    State(state): State<Arc<AppState>>,
    Path(ord): Path<String>,
) -> ApiResult<Json<Value>> {
    let ord = path_positive_id("ord", &ord)?;
    let reply = shipping::get_contract_shipping_address(
        &state.cfg,
        &state.upstream,
        state.save_session.as_ref(),
        ord,
    )
    .await?;
    Ok(Json(json!({
        "ok": true,
        "ord": reply.ord,
        "contract_version": reply.contract_version,
        "customer_id": reply.customer_id,
        "shipping_address": reply.shipping_address,
        "address_revision": reply.address_revision,
    })))
}

/// 设置合同收货地址：PUT /v1/contracts/{ord}/shipping-address
async fn set_contract_shipping_address(
    State(state): State<Arc<AppState>>,
    Path(ord): Path<String>,
    payload: Result<Json<SetShippingRequest>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(request) = payload.map_err(|rejection| ApiError::bad(rejection.body_text()))?;
    let ord = path_positive_id("ord", &ord)?;
    let reply = shipping::set_contract_shipping_address(
        &state.cfg,
        &state.upstream,
        state.save_session.as_ref(),
        ord,
        request,
    )
    .await?;
    Ok(Json(json!({
        "ok": true,
        "ord": reply.ord,
        "contract_version": reply.contract_version,
        "customer_id": reply.customer_id,
        "shipping_address": reply.shipping_address,
        "address_revision": reply.address_revision,
    })))
}

#[derive(serde::Deserialize)]
struct FieldOptionsQuery {
    /// `refresh=1` 绕过 TTL 强制抓取一次；其它值按 false 处理。
    refresh: Option<String>,
}

fn refresh_requested(raw: &Option<String>) -> bool {
    raw.as_deref()
        .map(str::trim)
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

/// 自定义字段下拉选项：一次抓取整份合同添加页，按 dbname 返回。
async fn field_options(
    State(state): State<Arc<AppState>>,
    Path(dbname): Path<String>,
    Query(query): Query<FieldOptionsQuery>,
) -> ApiResult<Json<Value>> {
    let started = Instant::now();
    let dbname = dbname.trim();
    if dbname.is_empty() {
        return Err(ApiError::bad("dbname 不能为空"));
    }
    let refresh = refresh_requested(&query.refresh);
    let reply = state.fields.options(dbname, refresh).await?;
    tracing::info!(
        target: "http",
        dbname = %dbname,
        options = reply.options.len(),
        stale = reply.stale,
        fetched_at = %reply.fetched_at,
        total_ms = started.elapsed().as_millis() as u64,
        "读取字段下拉选项"
    );
    Ok(Json(json!({
        "ok": true,
        "dbname": reply.dbname,
        "label": reply.label,
        "options": reply.options,
        "fetched_at": reply.fetched_at,
        "stale": reply.stale,
    })))
}

#[derive(Debug, serde::Deserialize)]
struct LogisticsQuery {
    /// `refresh=1` 绕过 TTL 强制抓取一次；其它值按 false 处理。
    refresh: Option<String>,
    /// `enabled_only=1` 只返回启用（isStop=0）的物流公司。
    enabled_only: Option<String>,
}

/// 物流公司实时列表：一次抓取整份列表（分页取完）并缓存，供开单页「送货」下拉。
async fn logistics_companies(
    State(state): State<Arc<AppState>>,
    Query(query): Query<LogisticsQuery>,
) -> ApiResult<Json<Value>> {
    let started = Instant::now();
    let refresh = refresh_requested(&query.refresh);
    let enabled_only = refresh_requested(&query.enabled_only);
    let reply = state.logistics.companies(refresh).await?;
    // 只有 enabled_only=1 才复制一份过滤结果；默认直接序列化缓存里的 Arc。
    let filtered = enabled_only.then(|| {
        reply
            .companies
            .iter()
            .filter(|company| company.enabled)
            .cloned()
            .collect::<Vec<_>>()
    });
    let companies: &[crate::logistics::LogisticsCompany] =
        filtered.as_deref().unwrap_or(reply.companies.as_slice());
    let count = filtered.as_ref().map_or(reply.count, Vec::len);
    tracing::info!(
        target: "http",
        count,
        enabled_count = reply.enabled_count,
        enabled_only,
        stale = reply.stale,
        fetched_at = %reply.fetched_at,
        total_ms = started.elapsed().as_millis() as u64,
        "读取物流公司列表"
    );
    Ok(Json(json!({
        "ok": true,
        "count": count,
        "enabled_count": reply.enabled_count,
        "fetched_at": reply.fetched_at,
        "stale": reply.stale,
        "companies": companies,
    })))
}

async fn raw_page(
    State(state): State<Arc<AppState>>,
    Query(params): Query<RawQueryParams>,
) -> ApiResult<Response> {
    let started = Instant::now();
    if !params.path.starts_with('/') || params.path.contains("://") {
        return Err(ApiError::bad(
            "path 必须是站内绝对路径，例如 /SYSN/view/...",
        ));
    }
    let page = state.upstream.web_get_lenient(&params.path).await?;
    tracing::info!(
        target: "http",
        path = %params.path,
        status = page.status,
        bytes = page.body.len(),
        upstream_ms = page.elapsed_ms,
        total_ms = started.elapsed().as_millis() as u64,
        "读取逆向页面"
    );
    let mut response = Response::new(axum::body::Body::from(page.body));
    *response.status_mut() = StatusCode::from_u16(page.status).unwrap_or(StatusCode::OK);
    if let Some(ct) = page.content_type {
        if let Ok(value) = HeaderValue::from_str(&ct) {
            response
                .headers_mut()
                .insert(axum::http::header::CONTENT_TYPE, value);
        }
    }
    Ok(response)
}

/// 供 main 打印路由表
pub fn route_list() -> Vec<(&'static str, &'static str)> {
    vec![
        ("GET", "/healthz"),
        ("GET", "/v1/session"),
        ("POST", "/v1/session/login"),
        ("GET", "/v1/price-schemes"),
        (
            "GET",
            "/v1/price-schemes/lookup?customer_id=&product_id=&unit_id=",
        ),
        ("GET", "/v1/price-schemes/{id}"),
        ("POST", "/v1/price-schemes/refresh"),
        ("POST", "/v1/contracts/{ord}/detail-fields"),
        ("POST", "/v1/contracts/{ord}/detail-submissions"),
        ("POST", "/v1/contracts/{ord}/completion-submissions"),
        (
            "GET",
            "/v1/contracts/{ord}/completion-submissions/{request_id}",
        ),
        ("GET", "/v1/contracts/{ord}/detail-submissions/{request_id}"),
        ("GET", "/v1/customers/{customer_id}/shipping-addresses"),
        ("GET", "/v1/contracts/{ord}/shipping-address"),
        ("PUT", "/v1/contracts/{ord}/shipping-address"),
        ("GET", "/v1/fields/{dbname}/options?refresh=1"),
        ("GET", "/v1/logistics-companies?refresh=1&enabled_only=1"),
        ("GET", "/v1/products/{product_id}/invoice-types"),
        ("ANY", "/v1/openapi/{path}"),
        ("ANY", "/v1/mobile/{path}"),
        ("ANY", "/webapi/v3/{path}  (兼容别名)"),
        ("ANY", "/sysa/mobilephone/{path}  (兼容别名)"),
        ("GET", "/v1/raw?path=/SYSN/..."),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    mod skip_probe;

    #[test]
    fn auth_exempt_only_covers_healthz() {
        assert!(auth_exempt("/healthz"));
        assert!(!auth_exempt("/healthz/"));
        assert!(!auth_exempt("/healthzfoo"));
        assert!(!auth_exempt("/v1/session"));
        assert!(!auth_exempt("/"));
    }

    #[test]
    fn guard_uses_exempt_allowlist() {
        assert_eq!(AUTH_EXEMPT_PATHS.len(), 1);
        assert_eq!(AUTH_EXEMPT_PATHS[0], "/healthz");
    }

    fn cfg_without_api_account() -> Config {
        Config::for_test("http://127.0.0.1:9")
    }

    #[test]
    fn precheck_rejects_gateway_identity_without_account() {
        let cfg = cfg_without_api_account();
        let err = gateway_identity_precheck(&cfg, false, None, None).unwrap_err();
        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.code, "config_error");
        assert!(err.hint.is_some(), "config_error 必须带可操作 hint");
    }

    #[test]
    fn refresh_flag_only_accepts_one_or_true() {
        assert!(refresh_requested(&Some("1".into())));
        assert!(refresh_requested(&Some("true".into())));
        assert!(refresh_requested(&Some(" TRUE ".into())));
        assert!(!refresh_requested(&Some("0".into())));
        assert!(!refresh_requested(&Some("yes".into())));
        assert!(!refresh_requested(&None));
    }

    #[test]
    fn precheck_allows_caller_token_without_account() {
        let cfg = cfg_without_api_account();
        assert!(gateway_identity_precheck(&cfg, false, Some("caller-token"), None).is_ok());
    }

    #[test]
    fn precheck_allows_mobile_session_without_account() {
        let cfg = cfg_without_api_account();
        let body = Bytes::from_static(br#"{"session":"caller-session"}"#);
        assert!(gateway_identity_precheck(&cfg, true, None, Some(&body)).is_ok());
    }

    #[test]
    fn precheck_rejects_non_json_mobile_body_without_account() {
        let cfg = cfg_without_api_account();
        let body = Bytes::from_static(b"hello");
        assert!(gateway_identity_precheck(&cfg, true, None, Some(&body)).is_err());
        let blank_session = Bytes::from_static(br#"{"session":"  "}"#);
        assert!(gateway_identity_precheck(&cfg, true, None, Some(&blank_session)).is_err());
    }

    // ---- 合同明细写入的路由层测试：真实 HTTP + 假 ERP 修改页 ----

    async fn fake_upstream() -> String {
        use axum::response::IntoResponse;
        use axum::routing::{get, post};

        async fn login() -> impl IntoResponse {
            r#"{"result":0,"message":"0123456789abcdef"}"#
        }
        async fn checkin() -> impl IntoResponse {
            (
                [(axum::http::header::SET_COOKIE, "ZBCCSN=test-cookie; Path=/")],
                "登录成功",
            )
        }
        async fn page() -> impl IntoResponse {
            let page = serde_json::json!({
                "uistate": "modify",
                "uistatetext": "合同修改",
                "savetimestamp": "ZB202601010000000000S0001",
                "groups": [{"fields": [
                    {"dbname": "company", "value": "123"},
                    {"dbname": "contractlist", "uitype": "listview"}
                ]}],
                "layers": [{"children": [{
                    "id": "contractlist",
                    "headers": [
                        {"dbname": "id", "cansave": true},
                        {"dbname": "sysIcusIInheritIdIidI4102", "cansave": true,
                         "source": {"options": [
                             {"n": "正常", "v": "正常"},
                             {"n": "赠送", "v": "赠送"},
                             {"n": "样品", "v": "样品"}
                         ]}},
                        {"dbname": "num1", "cansave": true}
                    ],
                    "rows": [[64, "赠送", "2"]]
                }]}]
            });
            format!("<html><script>window.PageInitParams[0]={page};</script></html>")
        }
        async fn save() -> impl IntoResponse {
            "保存成功"
        }

        let app = Router::new()
            .route("/sysn/view/init/login.ashx", post(login))
            .route("/SYSA/checkin2.asp", post(checkin))
            .route(
                "/SYSN/view/sales/contract/contract.ashx",
                get(page).post(save),
            );
        serve(app).await
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{address}")
    }

    async fn gateway_url(base_url: &str) -> String {
        gateway_url_with_cfg(Config::for_test(base_url)).await
    }

    async fn gateway_url_with_cfg(cfg: Config) -> String {
        let cfg = Arc::new(cfg);
        let http = reqwest::Client::new();
        let save_session = Arc::new(crate::session::SessionManager::with_credentials(
            cfg.clone(),
            http.clone(),
            "save-user",
            "save-password",
        ));
        let upstream = Arc::new(Upstream::new(
            cfg.clone(),
            http.clone(),
            save_session.clone(),
        ));
        let mirror = crate::schemes::Mirror::new(&cfg.state_dir);
        let syncer = Arc::new(crate::schemes::Syncer::new(
            cfg.clone(),
            upstream.clone(),
            mirror,
        ));
        let fields = Arc::new(crate::fields::FieldOptions::new(
            cfg.clone(),
            upstream.clone(),
        ));
        let logistics = Arc::new(crate::logistics::Logistics::new(
            cfg.clone(),
            upstream.clone(),
        ));
        let state = Arc::new(AppState {
            cfg,
            upstream,
            syncer,
            save_session: Some(save_session),
            fields,
            logistics,
            started: std::time::Instant::now(),
        });
        serve(router(state)).await
    }

    async fn post_detail_fields(
        client: &reqwest::Client,
        gateway: &str,
        body: serde_json::Value,
    ) -> (reqwest::StatusCode, serde_json::Value) {
        let response = client
            .post(format!("{gateway}/v1/contracts/48/detail-fields"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let value = response.json().await.unwrap();
        (status, value)
    }

    #[tokio::test]
    async fn route_omitted_business_type_preserves_page_value() {
        let upstream = fake_upstream().await;
        let gateway = gateway_url(&upstream).await;
        let client = reqwest::Client::new();
        let (status, body) = post_detail_fields(
            &client,
            &gateway,
            serde_json::json!({"rows": [{"row_id": 64}]}),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        let row = &body["report"]["rows"][0];
        assert_eq!(row["business_type"], "赠送");
        assert_eq!(row["previous"], "赠送");
    }

    #[tokio::test]
    async fn route_row_business_type_wins() {
        let upstream = fake_upstream().await;
        let gateway = gateway_url(&upstream).await;
        let client = reqwest::Client::new();
        let (status, body) = post_detail_fields(
            &client,
            &gateway,
            serde_json::json!({"rows": [{"row_id": 64, "business_type": "样品"}]}),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        assert_eq!(body["report"]["rows"][0]["business_type"], "样品");
        assert_eq!(body["report"]["rows"][0]["previous"], "赠送");
    }

    #[tokio::test]
    async fn route_top_level_business_type_applies_to_omitted_rows() {
        let upstream = fake_upstream().await;
        let gateway = gateway_url(&upstream).await;
        let client = reqwest::Client::new();
        let (status, body) = post_detail_fields(
            &client,
            &gateway,
            serde_json::json!({"business_type": "正常", "rows": [{"row_id": 64}]}),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        assert_eq!(body["report"]["rows"][0]["business_type"], "正常");
        assert_eq!(body["report"]["rows"][0]["previous"], "赠送");
    }

    #[tokio::test]
    async fn route_explicit_blank_preserves_instead_of_falling_back() {
        let upstream = fake_upstream().await;
        let gateway = gateway_url(&upstream).await;
        let client = reqwest::Client::new();
        for blank in ["", "   "] {
            let (status, body) = post_detail_fields(
                &client,
                &gateway,
                serde_json::json!({
                    "business_type": "正常",
                    "rows": [{"row_id": 64, "business_type": blank}]
                }),
            )
            .await;
            assert_eq!(status, reqwest::StatusCode::OK, "{body}");
            assert_eq!(body["report"]["rows"][0]["business_type"], "赠送");
            assert_eq!(body["report"]["rows"][0]["previous"], "赠送");
        }
    }

    #[tokio::test]
    async fn route_rejects_unknown_keys() {
        let upstream = fake_upstream().await;
        let gateway = gateway_url(&upstream).await;
        let client = reqwest::Client::new();
        let (status, body) = post_detail_fields(
            &client,
            &gateway,
            serde_json::json!({"rows": [{"rowId": 64}]}),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"]["code"], "bad_request");
        assert!(
            body["error"]["message"].as_str().unwrap().contains("rowId"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn route_rejects_unknown_top_level_keys() {
        let upstream = fake_upstream().await;
        let gateway = gateway_url(&upstream).await;
        let client = reqwest::Client::new();
        let (status, body) = post_detail_fields(
            &client,
            &gateway,
            serde_json::json!({"foo": 1, "rows": [{"row_id": 64}]}),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"]["code"], "bad_request");
        assert!(
            body["error"]["message"].as_str().unwrap().contains("foo"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn route_rejects_business_type_inside_fields() {
        let upstream = fake_upstream().await;
        let gateway = gateway_url(&upstream).await;
        let client = reqwest::Client::new();
        let (status, body) = post_detail_fields(
            &client,
            &gateway,
            serde_json::json!({
                "rows": [{"row_id": 64, "fields": {"sysIcusIInheritIdIidI4102": "赠送"}}]
            }),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("business_type"),
            "{body}"
        );
    }

    // ---- 物流公司列表的路由层测试：真实 HTTP + 假 ERP 列表页与 ?jax=zb 回调 ----

    struct FakeLogistics {
        base_url: String,
        posts: Arc<std::sync::atomic::AtomicUsize>,
        fail: Arc<std::sync::atomic::AtomicBool>,
        /// 记录 `?jax=zb` 回调的 (uri, form body)，用于断言协议参数没漏。
        requests: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    /// 从 `application/x-www-form-urlencoded` 请求体里取字段（百分号解码）。
    fn form_field(body: &str, name: &str) -> Option<String> {
        body.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            let key = percent_encoding::percent_decode_str(key)
                .decode_utf8()
                .ok()?;
            if key != name {
                return None;
            }
            Some(
                percent_encoding::percent_decode_str(value)
                    .decode_utf8()
                    .ok()?
                    .into_owned(),
            )
        })
    }

    async fn fake_logistics_upstream() -> FakeLogistics {
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        use axum::extract::State as AxumState;
        use axum::response::{IntoResponse, Response};
        use axum::routing::{get, post};

        type Shared = (
            Arc<AtomicUsize>,
            Arc<AtomicBool>,
            Arc<std::sync::Mutex<Vec<(String, String)>>>,
        );

        async fn login() -> impl IntoResponse {
            r#"{"result":0,"message":"0123456789abcdef"}"#
        }
        async fn checkin() -> impl IntoResponse {
            (
                [(axum::http::header::SET_COOKIE, "ZBCCSN=test-cookie; Path=/")],
                "登录成功",
            )
        }
        async fn page() -> impl IntoResponse {
            let page = serde_json::json!({
                "title": "设置物流公司",
                "listview": {
                    "id": "MainList",
                    "viewstate": "GZ$test",
                    "loadstate": "noload",
                    "headers": [],
                    "rows": []
                }
            });
            format!("<html><script>window.PageInitParams[0]={page};</script></html>")
        }
        async fn list(
            AxumState((posts, fail, requests)): AxumState<Shared>,
            uri: axum::http::Uri,
            body: String,
        ) -> Response {
            use std::sync::atomic::Ordering;
            posts.fetch_add(1, Ordering::SeqCst);
            requests
                .lock()
                .expect("测试锁未中毒")
                .push((uri.to_string(), body));
            if fail.load(Ordering::SeqCst) {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response();
            }
            // 刻意打乱列顺序：网关必须按 dbname 取列，不能依赖下标。
            axum::Json(serde_json::json!({
                "headers": [
                    {"dbname": "isStop"}, {"dbname": "creditCode"}, {"dbname": "gate1"},
                    {"dbname": "sort1"}, {"dbname": "id"}, {"dbname": "Stoptxt"}
                ],
                "rows": [
                    [0, "", 389, "示例物流<font color=red>（手动）</font>", 974, "启用"],
                    [1, "", 3, "示例快递（未对接）", 12, "停用"],
                    [0, "91320500MA1EXAMPLE", 7, "示例快运", 15, "启用"]
                ],
                "page": {"recordcount": 3, "pagesize": 500, "pageindex": 1, "pagecount": 1}
            }))
            .into_response()
        }

        let posts = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/sysn/view/init/login.ashx", post(login))
            .route("/SYSA/checkin2.asp", post(checkin))
            .route("/SYSA/product/content.asp", get(|uri: axum::http::Uri| async move {
                match uri.query() {
                    Some("ord=7") => r#"<td><div align="right">可开具票据类型：</div></td> <td class="gray" > &nbsp;专票&nbsp;普票 </td>"#,
                    Some("ord=8") => r#"<td><div align="right">可开具票据类型：</div></td> <td class="gray" > </td>"#,
                    _ => "商品不存在",
                }
            }))
            .route(
                "/SYSN/view/store/sent/ExpressCompany.ashx",
                get(page).post(list),
            )
            .with_state((posts.clone(), fail.clone(), requests.clone()));
        FakeLogistics {
            base_url: serve(app).await,
            posts,
            fail,
            requests,
        }
    }

    async fn get_logistics(
        client: &reqwest::Client,
        gateway: &str,
        query: &str,
    ) -> (reqwest::StatusCode, serde_json::Value) {
        let response = client
            .get(format!("{gateway}/v1/logistics-companies{query}"))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let value = response.json().await.unwrap();
        (status, value)
    }

    #[tokio::test]
    async fn route_product_invoice_types_reads_only_the_requested_product() {
        let upstream = fake_logistics_upstream().await;
        let gateway = gateway_url(&upstream.base_url).await;
        for (id, status, types) in [
            ("7", 200, json!(["专票", "普票"])),
            ("8", 200, json!([])),
            ("9", 502, Value::Null),
            ("07", 400, Value::Null),
        ] {
            let response = reqwest::get(format!("{gateway}/v1/products/{id}/invoice-types"))
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status);
            let body: Value = response.json().await.unwrap();
            if status == 200 {
                assert_eq!(
                    body,
                    json!({"ok":true,"product_id":id.parse::<u64>().unwrap(),"invoice_types":types})
                );
            } else {
                assert!(body.get("invoice_types").is_none());
            }
        }
    }

    #[tokio::test]
    async fn route_logistics_companies_lists_filters_and_caches() {
        use std::sync::atomic::Ordering;

        let upstream = fake_logistics_upstream().await;
        let gateway = gateway_url(&upstream.base_url).await;
        let client = reqwest::Client::new();

        let (status, body) = get_logistics(&client, &gateway, "").await;
        assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["count"], 3);
        assert_eq!(body["enabled_count"], 2);
        assert_eq!(body["stale"], false);
        assert_eq!(body["companies"][0]["id"], 974);
        assert_eq!(body["companies"][0]["name"], "示例物流");
        assert_eq!(body["companies"][0]["manual"], true);
        // 手工维护的同样没有运单接口：只有无后缀的记录才算已对接。
        assert_eq!(body["companies"][0]["connected"], false);
        assert_eq!(body["companies"][0]["importance"], 389);
        assert_eq!(body["companies"][0]["code"], "");
        assert_eq!(body["companies"][1]["connected"], false);
        assert_eq!(body["companies"][1]["enabled"], false);
        assert_eq!(body["companies"][2]["code"], "91320500MA1EXAMPLE");
        assert_eq!(upstream.posts.load(Ordering::SeqCst), 1);

        // 协议参数不能漏：uri 带 jax=zb，表单带 viewstate 与列表 id。
        {
            let requests = upstream.requests.lock().expect("测试锁未中毒");
            assert_eq!(requests.len(), 1);
            let (uri, form) = &requests[0];
            assert!(uri.contains("jax=zb"), "{uri}");
            assert_eq!(form_field(form, "__ViewState").as_deref(), Some("GZ$test"));
            assert_eq!(
                form_field(form, "__ListViewID").as_deref(),
                Some("MainList")
            );
            let info: serde_json::Value =
                serde_json::from_str(&form_field(form, "__ListViewPageInfo").unwrap()).unwrap();
            assert_eq!(info["pageindex"], 1);
            assert_eq!(info["endpos"], 499);
        }

        // TTL 内第二次请求命中缓存：不再回调上游，fetched_at 不变。
        let (status, cached) = get_logistics(&client, &gateway, "").await;
        assert_eq!(status, reqwest::StatusCode::OK, "{cached}");
        assert_eq!(cached["fetched_at"], body["fetched_at"]);
        assert_eq!(upstream.posts.load(Ordering::SeqCst), 1);

        // enabled_only=1 只返回启用项，enabled_count 仍是全量启用数。
        let (status, enabled) = get_logistics(&client, &gateway, "?enabled_only=1").await;
        assert_eq!(status, reqwest::StatusCode::OK, "{enabled}");
        assert_eq!(enabled["count"], 2);
        assert_eq!(enabled["enabled_count"], 2);
        assert_eq!(enabled["companies"].as_array().unwrap().len(), 2);
        assert_eq!(upstream.posts.load(Ordering::SeqCst), 1);

        // refresh=1 绕过 TTL 重新抓取。
        let (status, refreshed) = get_logistics(&client, &gateway, "?refresh=1").await;
        assert_eq!(status, reqwest::StatusCode::OK, "{refreshed}");
        assert_eq!(refreshed["count"], 3);
        assert_eq!(upstream.posts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn route_logistics_companies_returns_stale_then_502() {
        use std::sync::atomic::Ordering;

        let upstream = fake_logistics_upstream().await;
        let gateway = gateway_url(&upstream.base_url).await;
        let client = reqwest::Client::new();

        let (status, first) = get_logistics(&client, &gateway, "").await;
        assert_eq!(status, reqwest::StatusCode::OK, "{first}");

        upstream.fail.store(true, Ordering::SeqCst);
        let (status, stale) = get_logistics(&client, &gateway, "?refresh=1").await;
        assert_eq!(status, reqwest::StatusCode::OK, "{stale}");
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["fetched_at"], first["fetched_at"]);
        assert_eq!(stale["count"], 3);

        // 全新的网关没有历史成功值：必须显式 502，不能拿空列表冒充成功。
        let cold = gateway_url(&upstream.base_url).await;
        let (status, err) = get_logistics(&client, &cold, "").await;
        assert_eq!(status, reqwest::StatusCode::BAD_GATEWAY, "{err}");
        assert_eq!(err["ok"], false);
        assert_eq!(err["error"]["code"], "upstream_error");
        assert!(
            err["error"]["hint"]
                .as_str()
                .is_some_and(|hint| !hint.is_empty()),
            "{err}"
        );
    }

    // ---- 分页与完整性：假上游按请求的 pageindex 返回 500 行/页 ----

    #[derive(Clone)]
    struct PagedFixture {
        rows: Arc<Vec<Vec<serde_json::Value>>>,
        recordcount: u64,
        pagecount: u64,
        /// true = 每页都返回第一页内容，模拟重复行。
        duplicate: bool,
        requests: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    async fn fake_paged_logistics(
        rows: Vec<Vec<serde_json::Value>>,
        recordcount: u64,
        pagecount: u64,
        duplicate: bool,
    ) -> (String, Arc<std::sync::Mutex<Vec<(String, String)>>>) {
        use axum::extract::State as AxumState;
        use axum::response::{IntoResponse, Response};
        use axum::routing::{get, post};

        async fn login() -> impl IntoResponse {
            r#"{"result":0,"message":"0123456789abcdef"}"#
        }
        async fn checkin() -> impl IntoResponse {
            (
                [(axum::http::header::SET_COOKIE, "ZBCCSN=test-cookie; Path=/")],
                "登录成功",
            )
        }
        async fn page() -> impl IntoResponse {
            let page = serde_json::json!({
                "title": "设置物流公司",
                "listview": {"id": "MainList", "viewstate": "GZ$test", "headers": [], "rows": []}
            });
            format!("<html><script>window.PageInitParams[0]={page};</script></html>")
        }
        async fn list(
            AxumState(fixture): AxumState<PagedFixture>,
            uri: axum::http::Uri,
            body: String,
        ) -> Response {
            fixture
                .requests
                .lock()
                .expect("测试锁未中毒")
                .push((uri.to_string(), body.clone()));
            let info: serde_json::Value = form_field(&body, "__ListViewPageInfo")
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or(serde_json::Value::Null);
            let pageindex = info["pageindex"].as_u64().unwrap_or(1);
            let start = if fixture.duplicate {
                0
            } else {
                ((pageindex.saturating_sub(1)) * 500) as usize
            };
            let end = start.saturating_add(500).min(fixture.rows.len());
            let rows = fixture.rows.get(start..end).unwrap_or(&[]).to_vec();
            axum::Json(serde_json::json!({
                "headers": [
                    {"dbname": "id"}, {"dbname": "sort1"}, {"dbname": "creditCode"},
                    {"dbname": "gate1"}, {"dbname": "isStop"}, {"dbname": "Stoptxt"}
                ],
                "rows": rows,
                "page": {
                    "recordcount": fixture.recordcount,
                    "pagesize": 500,
                    "pageindex": pageindex,
                    "pagecount": fixture.pagecount
                }
            }))
            .into_response()
        }

        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let fixture = PagedFixture {
            rows: Arc::new(rows),
            recordcount,
            pagecount,
            duplicate,
            requests: requests.clone(),
        };
        let app = Router::new()
            .route("/sysn/view/init/login.ashx", post(login))
            .route("/SYSA/checkin2.asp", post(checkin))
            .route(
                "/SYSN/view/store/sent/ExpressCompany.ashx",
                get(page).post(list),
            )
            .with_state(fixture);
        (serve(app).await, requests)
    }

    fn sample_rows(count: u64) -> Vec<Vec<serde_json::Value>> {
        (1..=count)
            .map(|id| {
                vec![
                    serde_json::json!(id),
                    serde_json::json!(format!("示例物流{id}")),
                    serde_json::json!(""),
                    serde_json::json!(0),
                    serde_json::json!(0),
                    serde_json::json!("启用"),
                ]
            })
            .collect()
    }

    fn page_info(form: &str) -> serde_json::Value {
        serde_json::from_str(&form_field(form, "__ListViewPageInfo").expect("表单必须带分页信息"))
            .expect("分页信息必须是 JSON")
    }

    #[tokio::test]
    async fn route_logistics_companies_paginates_all_rows() {
        let (base, requests) = fake_paged_logistics(sample_rows(501), 501, 2, false).await;
        let gateway = gateway_url(&base).await;
        let client = reqwest::Client::new();
        let (status, body) = get_logistics(&client, &gateway, "?refresh=1").await;
        assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        assert_eq!(body["count"], 501);
        let companies = body["companies"].as_array().unwrap();
        assert_eq!(companies.len(), 501);
        assert_eq!(companies[0]["id"], 1);
        assert_eq!(companies[500]["id"], 501, "两页必须按序拼接");

        let requests = requests.lock().expect("测试锁未中毒");
        assert_eq!(requests.len(), 2, "501 行应按 500/页分两次回调");
        for (uri, _) in requests.iter() {
            assert!(uri.contains("jax=zb"), "{uri}");
        }
        let first = page_info(&requests[0].1);
        assert_eq!(first["pageindex"], 1);
        assert_eq!(first["endpos"], 499);
        assert_eq!(first["recordcount"], 0);
        let second = page_info(&requests[1].1);
        assert_eq!(second["pageindex"], 2, "第二页必须请求 pageindex=2");
        assert_eq!(second["endpos"], 999);
        assert_eq!(second["recordcount"], 501);
        assert_eq!(second["pagecount"], 2);
    }

    #[tokio::test]
    async fn route_logistics_companies_rejects_duplicate_pages() {
        // 两页返回同样的 500 行、recordcount=501：去重后凑不齐，必须 502。
        let (base, _) = fake_paged_logistics(sample_rows(500), 501, 2, true).await;
        let gateway = gateway_url(&base).await;
        let client = reqwest::Client::new();
        let (status, body) = get_logistics(&client, &gateway, "?refresh=1").await;
        assert_eq!(status, reqwest::StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["error"]["code"], "upstream_error");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("recordcount"),
            "{body}"
        );
    }
    // ---- 收货地址路由层测试：本地 HTTP + 假上游，验证 JSON 类型/001/healthz/脱敏样例 ----

    async fn fake_shipping_upstream() -> (
        String,
        Arc<std::sync::Mutex<Option<Vec<String>>>>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        use axum::extract::State as AxumState;
        use axum::http::header::SET_COOKIE;
        use axum::response::IntoResponse;
        use axum::routing::{get, post};

        type Shared = (
            Arc<Mutex<Option<Vec<String>>>>,
            Arc<AtomicUsize>,
            Arc<AtomicUsize>,
        );

        fn count_request(requests: &Arc<AtomicUsize>) {
            requests.fetch_add(1, Ordering::SeqCst);
        }
        async fn login(AxumState((_, _, requests)): AxumState<Shared>) -> impl IntoResponse {
            count_request(&requests);
            r#"{"result":0,"message":"0123456789abcdef"}"#
        }
        async fn checkin(AxumState((_, _, requests)): AxumState<Shared>) -> impl IntoResponse {
            count_request(&requests);
            ([(SET_COOKIE, "ZBCCSN=test-cookie; Path=/")], "登录成功")
        }
        async fn address_page(AxumState((_, _, requests)): AxumState<Shared>) -> impl IntoResponse {
            count_request(&requests);
            let page = serde_json::json!({
                "listview": {
                    "id": "MainList",
                    "keyfield": "id",
                    "viewstate": "GZ$test-address-list",
                    "headers": [],
                    "rows": []
                }
            });
            format!("<html><script>window.PageInitParams[0]={page};</script></html>")
        }
        async fn address_list(AxumState((_, _, requests)): AxumState<Shared>) -> impl IntoResponse {
            count_request(&requests);
            axum::Json(serde_json::json!({
                "headers": [
                    {"dbname": "id", "title": "id", "display": "hidden"},
                    {"dbname": "receiver", "title": "收货人"},
                    {"dbname": "mobile", "title": "手机"},
                    {"dbname": "phone", "title": "固定电话"},
                    {"dbname": "AllAddress", "title": "收货地址"},
                    {"dbname": "zip", "title": "邮编"},
                    {"dbname": "DeliveryRemark", "title": "备注"}
                ],
                "rows": [
                    ["101", "张三", "13800000000", "", "示例路 1 号", "310000", "样例备注"]
                ],
                "page": {"recordcount": 1, "pagesize": 500, "pageindex": 1, "pagecount": 1}
            }))
        }
        async fn contract_page(
            AxumState((state, _, requests)): AxumState<Shared>,
        ) -> impl IntoResponse {
            count_request(&requests);
            let mut cells = state
                .lock()
                .expect("测试锁未中毒")
                .clone()
                .unwrap_or_else(|| {
                    ["0", "", "", "", "", "", "", "0"]
                        .into_iter()
                        .map(str::to_string)
                        .collect()
                });
            let revision = if cells.len() == 9 {
                cells.pop().unwrap()
            } else {
                "TS1".into()
            };
            let page = serde_json::json!({
                "uistate": "modify",
                "uistatetext": "修改",
            "savetimestamp": revision,
            "ord": 48,
                "groups": [{"fields": [
                    {"dbname": "Company", "title": "关联主客户", "value": "7"},
                    {"dbname": "Htid", "title": "合同编号", "value": "HT-ROUTE-48"},
                    {"dbname": "Title", "title": "合同名称", "value": "路由测试合同"},
                    {"dbname": "Money1", "title": "合同金额", "value": "12500"},
                    {"dbname": "Intro2", "title": "备注", "value": "保留的表头备注"},
                    {"dbname": "SpStatus", "title": "审批状态", "value": "未审核"},
                    {"dbname": "remark", "title": "备注", "value": "保留的表头备注"},
                    {"dbname": "addresslist", "uitype": "listview"},
                    {"dbname": "contractlist", "uitype": "listview"}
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
                        "rows": [cells]
                    },
                    {
                        "id": "contractlist",
                        "headers": [{"dbname": "id", "cansave": true}, {"dbname": "num1", "cansave": true}],
                        "rows": [["64", "2"]]
                    }
                ]}]
            });
            format!("<html><script>window.PageInitParams[0]={page};</script></html>")
        }
        async fn save_contract(
            AxumState((state, saves, requests)): AxumState<Shared>,
            body: String,
        ) -> impl IntoResponse {
            count_request(&requests);
            saves.fetch_add(1, Ordering::SeqCst);
            let table = form_field(&body, "b_f_sv_addresslist").unwrap_or_default();
            let (names, rows) = table
                .split_once("\u{2}\u{4}")
                .unwrap_or((table.as_str(), ""));
            let names: Vec<&str> = names.split("\u{1}\u{3}").collect();
            let values: Vec<&str> = rows.split("\u{1}\u{3}").collect();
            let mut cells = vec![String::new(); names.len()];
            for (index, _name) in names.iter().enumerate() {
                if let Some(value) = values.get(index) {
                    cells[index] = value.to_string();
                }
            }
            let _ = name_index(&names, "receiver");
            cells.push(form_field(&body, "__commit_version").unwrap());
            *state.lock().expect("测试锁未中毒") = Some(cells);
            "保存成功"
        }
        fn name_index(names: &[&str], needle: &str) -> Option<usize> {
            names.iter().position(|name| *name == needle)
        }

        let address_state = Arc::new(Mutex::new(None));
        let saves = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/sysn/view/init/login.ashx", post(login))
            .route("/SYSA/checkin2.asp", post(checkin))
            .route(
                shipping::CUSTOMER_ADDRESSES_PATH,
                get(address_page).post(address_list),
            )
            .route(
                "/SYSN/view/sales/contract/contract.ashx",
                get(contract_page).post(save_contract),
            )
            .route(shipping::CONTRACT_DETAILS_PATH, get(contract_page))
            .with_state((address_state.clone(), saves.clone(), requests.clone()));
        let base = serve(app).await;
        (base, address_state, saves, requests)
    }

    async fn shipping_gateway(base_url: &str, simulator: bool, write: bool) -> String {
        let mut cfg = Config::for_test(base_url);
        if simulator {
            cfg.enable_shipping_simulator();
        } else {
            cfg.shipping_addresses_enabled = true;
        }
        cfg.shipping_write_enabled = write;
        gateway_url_with_cfg(cfg).await
    }

    #[tokio::test]
    async fn route_shipping_healthz_and_json_types_and_001() {
        let (upstream, _state, saves, _requests) = fake_shipping_upstream().await;
        let gateway = shipping_gateway(&upstream, true, true).await;
        let client = reqwest::Client::new();

        // healthz 必须实际输出 features.shipping_addresses.read_enabled/write_enabled。
        let health: Value = client
            .get(format!("{gateway}/healthz"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            health["features"]["shipping_addresses"]["contract_version"],
            crate::shipping::CONTRACT_VERSION
        );
        assert_eq!(health["features"]["shipping_addresses"]["simulator"], true);
        assert_eq!(
            health["features"]["shipping_addresses"]["read_enabled"],
            true
        );
        assert_eq!(
            health["features"]["shipping_addresses"]["write_enabled"],
            true
        );

        // 默认关闭：healthz 两项均 false，新接口 fail-closed（不访问上游）。
        let default_gateway = gateway_url(&upstream).await;
        let health: Value = client
            .get(format!("{default_gateway}/healthz"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            health["features"]["shipping_addresses"]["read_enabled"],
            false
        );
        assert_eq!(
            health["features"]["shipping_addresses"]["write_enabled"],
            false
        );
        for path in [
            "/v1/customers/7/shipping-addresses",
            "/v1/contracts/48/shipping-address",
        ] {
            let response = client
                .get(format!("{default_gateway}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                reqwest::StatusCode::INTERNAL_SERVER_ERROR
            );
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "config_error", "{path}: {body}");
        }

        let real_like = shipping_gateway(&upstream, false, true).await;
        let health: Value = client
            .get(format!("{real_like}/healthz"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            health["features"]["shipping_addresses"]["read_enabled"],
            false
        );
        assert_eq!(
            health["features"]["shipping_addresses"]["write_enabled"],
            false
        );
        for path in [
            "/v1/customers/7/shipping-addresses",
            "/v1/contracts/48/shipping-address",
        ] {
            let response = client
                .get(format!("{real_like}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                "{path}"
            );
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "config_error", "{path}: {body}");
            assert!(
                body["error"]["hint"]
                    .as_str()
                    .is_some_and(
                        |hint| hint.contains(if path.ends_with("shipping-addresses") {
                            "ZB_SHIPPING_LIST_TOKEN_FILE"
                        } else {
                            "ZB_SHIPPING_CONTRACT_ENABLED"
                        })
                    ),
                "{path}: {body}"
            );
        }

        // 列表 GET：customer_id 是 JSON 数字；addresses 含脱敏样例字段；来源按 company 查询。
        let (status, list) = {
            let response = client
                .get(format!("{gateway}/v1/customers/7/shipping-addresses"))
                .send()
                .await
                .unwrap();
            let status = response.status();
            (status, response.json::<Value>().await.unwrap())
        };
        assert_eq!(status, reqwest::StatusCode::OK, "{list}");
        assert!(list["ok"].as_bool().unwrap());
        assert!(list["customer_id"].is_u64(), "{list}");
        assert_eq!(list["customer_id"], 7);
        assert_eq!(list["addresses"].as_array().unwrap().len(), 1);
        let address = &list["addresses"][0];
        assert!(address["address_id"].as_str().unwrap().starts_with("sa_"));
        assert!(address["address_version"]
            .as_str()
            .unwrap()
            .starts_with("v1_"));
        assert!(address["is_default"].is_null());
        assert_eq!(address["recipient"], "张三");
        assert_eq!(address["mobile"], "13800000000");
        assert_eq!(address["postal_code"], "310000");

        // GET 合同地址：ord/customer_id 是 JSON 数字，空地址为 null。
        let (status, contract) = {
            let response = client
                .get(format!("{gateway}/v1/contracts/48/shipping-address"))
                .send()
                .await
                .unwrap();
            let status = response.status();
            (status, response.json::<Value>().await.unwrap())
        };
        assert_eq!(status, reqwest::StatusCode::OK, "{contract}");
        assert!(contract["ord"].is_u64(), "{contract}");
        assert!(contract["customer_id"].is_u64(), "{contract}");
        assert_eq!(contract["ord"], 48);
        assert!(contract["shipping_address"].is_null());

        // 路径 001：拒绝（非规范数字），不当作 1。
        for path in [
            "/v1/customers/001/shipping-addresses",
            "/v1/contracts/001/shipping-address",
        ] {
            let response = client.get(format!("{gateway}{path}")).send().await.unwrap();
            assert_eq!(
                response.status(),
                reqwest::StatusCode::BAD_REQUEST,
                "{path}"
            );
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "bad_request");
        }
        // 路径 0 -> 422 invalid。
        let response = client
            .get(format!("{gateway}/v1/customers/0/shipping-addresses"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "invalid");

        // PUT body：customer_id 必须是 JSON 数字；字符串 "7"/"001" 被 serde 拒绝 400；
        // 数字 0 是 422 invalid；未知字段 400。
        let address_id = address["address_id"].as_str().unwrap().to_string();
        let version = address["address_version"].as_str().unwrap().to_string();
        for bad in [
            serde_json::json!({"customer_id": "001", "address_id": address_id, "expected_address_version": version}),
            serde_json::json!({"customer_id": "7", "address_id": address_id, "expected_address_version": version}),
            serde_json::json!({"customer_id": 7, "address_id": address_id, "expected_address_version": version, "extra": 1}),
        ] {
            let response = client
                .put(format!("{gateway}/v1/contracts/48/shipping-address"))
                .json(&bad)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST, "{bad}");
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "bad_request");
        }
        let response = client
            .put(format!("{gateway}/v1/contracts/48/shipping-address"))
            .json(&serde_json::json!({"customer_id": 0, "address_id": address_id, "expected_address_version": version}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "invalid");
        // 以上非法请求都不得触发上游保存。
        assert_eq!(saves.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 路径 001 的 PUT 同样 400。
        let response = client
            .put(format!("{gateway}/v1/contracts/001/shipping-address"))
            .json(&serde_json::json!({"customer_id": 7, "address_id": address_id, "expected_address_version": version}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

        // 成功 PUT：回读确认后返回数字 ord/customer_id 与非空快照。
        let contract_response = client
            .get(format!("{gateway}/v1/contracts/48/shipping-address"))
            .send()
            .await
            .unwrap();
        let contract_body: Value = contract_response.json().await.unwrap();
        let contract_version = contract_body["contract_version"].as_str().unwrap();
        let response = client
            .put(format!("{gateway}/v1/contracts/48/shipping-address"))
            .json(&serde_json::json!({"customer_id": 7, "address_id": address_id, "expected_address_version": version,"expected_contract_version":contract_version}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        assert!(body["ord"].is_u64(), "{body}");
        assert!(body["customer_id"].is_u64(), "{body}");
        assert_eq!(body["shipping_address"]["recipient"], "张三");
        assert!(body["shipping_address"].get("address_id").is_none());
        assert_eq!(saves.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn list_only_token_preserves_legacy_access() {
        let (upstream, _, saves, requests) = fake_shipping_upstream().await;
        let mut cfg = Config::for_test(&upstream);
        cfg.shipping_addresses_enabled = true;
        cfg.shipping_list_token = Some("list-only".into());
        let gateway = gateway_url_with_cfg(cfg).await;
        let client = reqwest::Client::new();
        let url = format!("{gateway}/v1/customers/7/shipping-addresses");
        for request in [
            client.get(&url),
            client.head(&url).bearer_auth("list-only"),
            client.get(&url).bearer_auth("wrong"),
            client
                .get(&url)
                .bearer_auth("list-only")
                .header("authorization", "Bearer list-only"),
            client
                .get(format!("{gateway}/v1/price-schemes"))
                .bearer_auth("list-only"),
        ] {
            assert_eq!(request.send().await.unwrap().status(), 401);
        }
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            client
                .get(format!("{gateway}/v1/price-schemes"))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            client
                .get(&url)
                .bearer_auth("list-only")
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(saves.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn production_list_requires_auth_and_keeps_contract_disabled() {
        let (upstream, _, saves, requests) = fake_shipping_upstream().await;
        let mut cfg = Config::for_test(&upstream);
        cfg.shipping_addresses_enabled = true;
        cfg.access_token = Some("test-token".into());
        cfg.shipping_list_token = Some("list-only".into());
        let gateway = gateway_url_with_cfg(cfg).await;
        let client = reqwest::Client::new();
        let url = format!("{gateway}/v1/customers/7/shipping-addresses");
        for request in [
            client.get(&url),
            client.get(&url).bearer_auth("wrong"),
            client.get(&url).bearer_auth("list-only"),
            client
                .get(&url)
                .bearer_auth("test-token")
                .header("authorization", "Bearer test-token"),
        ] {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), 401);
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
        let response = client
            .get(&url)
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        let data: Value = response.json().await.unwrap();
        assert_eq!(data["customer_id"], 7, "{data}");
        assert_eq!(data["addresses"].as_array().unwrap().len(), 1);
        let caps: Value = client
            .get(format!("{gateway}/v1/contracts/capabilities"))
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(caps["shipping"]["list"], true);
        assert_eq!(caps["shipping"]["read"], false);
        assert_eq!(caps["shipping"]["write_guard"], "none");
        assert_eq!(saves.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn route_shipping_real_process_is_hard_refused_without_upstream_calls() {
        let (upstream, _state, saves, requests) = fake_shipping_upstream().await;
        let gateway = shipping_gateway(&upstream, false, true).await;
        let client = reqwest::Client::new();
        let health: Value = client
            .get(format!("{gateway}/healthz"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            health["features"]["shipping_addresses"]["contract_version"],
            crate::shipping::CONTRACT_VERSION
        );
        assert_eq!(health["features"]["shipping_addresses"]["simulator"], false);
        assert_eq!(
            health["features"]["shipping_addresses"]["read_enabled"],
            false
        );
        assert_eq!(
            health["features"]["shipping_addresses"]["write_enabled"],
            false
        );
        for capability in [
            "observation_enabled",
            "trusted_creation_enabled",
            "approval_submission_enabled",
        ] {
            assert_eq!(health["features"]["shipping_addresses"][capability], false);
        }
        let response = client
            .post(format!("{gateway}/v1/contracts/48/shipping-observation"))
            .json(&json!({"expected_number":"SAMPLE-A"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "config_error"
        );
        for path in [
            "/v1/customers/7/shipping-addresses",
            "/v1/contracts/48/shipping-address",
        ] {
            let response = client.get(format!("{gateway}{path}")).send().await.unwrap();
            let status = response.status();
            let body: Value = response.json().await.unwrap();
            assert_eq!(
                status,
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                "{path}: {body}"
            );
            assert_eq!(body["error"]["code"], "config_error", "{path}: {body}");
            assert!(
                body["error"]["hint"]
                    .as_str()
                    .is_some_and(
                        |hint| hint.contains(if path.ends_with("shipping-addresses") {
                            "ZB_SHIPPING_LIST_TOKEN_FILE"
                        } else {
                            "ZB_SHIPPING_CONTRACT_ENABLED"
                        })
                    ),
                "{path}: {body}"
            );
        }
        // 写入同样在访问上游前硬拒绝，且没有触发任何保存。
        let response = client
            .put(format!("{gateway}/v1/contracts/48/shipping-address"))
            .json(&serde_json::json!({
                "customer_id": 7,
                "address_id": format!("sa_{}", "A".repeat(43)),
                "expected_address_version": format!("v1_{}", "B".repeat(43))
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["error"]["code"], "config_error");
        assert_eq!(saves.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "真实模式硬禁用必须在任何上游 HTTP 请求（含认证）之前返回"
        );
    }
}
