//! HTTP 接口层：健康检查、会话、价格方案、OpenAPI 转发、逆向页面透传。

use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::error::{ApiError, ApiResult};
use crate::schemes::{Lookup, Syncer};
use crate::upstream::Upstream;
use crate::Config;

pub struct AppState {
    pub cfg: Arc<Config>,
    pub upstream: Arc<Upstream>,
    pub syncer: Arc<Syncer>,
    pub started: Instant,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/v1/session", get(session_status))
        .route("/v1/session/login", post(session_login))
        .route("/v1/price-schemes", get(schemes))
        .route("/v1/price-schemes/refresh", post(refresh))
        .route("/v1/price-schemes/lookup", get(lookup))
        .route("/v1/price-schemes/{id}", get(scheme_detail))
        .route("/v1/openapi/{*path}", any(forward_openapi))
        .route("/v1/mobile/{*path}", any(forward_mobile))
        // 兼容别名：主系统把智邦地址直接指向网关时，原有路径无需改动。
        .route("/webapi/v3/{*path}", any(forward_openapi_compat))
        .route("/sysa/mobilephone/{*path}", any(forward_mobile_compat))
        .route("/v1/raw", get(raw_page))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// 可选的 Bearer 鉴权：配置了 ZB_ACCESS_TOKEN 才生效。
async fn guard(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Response {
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

async fn forward_openapi_compat(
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

async fn forward_mobile_compat(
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
        ("ANY", "/v1/openapi/{path}"),
        ("ANY", "/v1/mobile/{path}"),
        ("ANY", "/webapi/v3/{path}  (兼容别名)"),
        ("ANY", "/sysa/mobilephone/{path}  (兼容别名)"),
        ("GET", "/v1/raw?path=/SYSN/..."),
    ]
}
