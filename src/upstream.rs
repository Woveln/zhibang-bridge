//! 与智邦实例通信：Web 页面（逆向接口）与 OpenAPI（转发）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use axum::body::Bytes;
use axum::http::Method;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::cache::TtlCache;
use crate::config::Config;
use crate::session::SessionManager;

#[derive(Clone, Debug)]
pub struct WebPage {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: String,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug)]
pub struct ForwardResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Bytes,
    pub cached: bool,
    pub upstream_ms: u64,
    /// 本次请求用的是调用方身份（caller）还是网关自己的账号（gateway）。
    pub identity: &'static str,
}

struct Token {
    value: String,
    fetched_at: Instant,
}

/// 登录失败冷却：锁内记录失败时间与错误，短窗口内的等待者直接复用同一个错误，
/// 避免一次故障把 N 个请求串成 N 次登录（每次可能卡满 30s 超时）。
struct LoginFailure {
    at: Instant,
    message: String,
}

const LOGIN_FAILURE_COOLDOWN: Duration = Duration::from_secs(3);

pub struct Upstream {
    cfg: Arc<Config>,
    http: reqwest::Client,
    session: Arc<SessionManager>,
    token: Mutex<Option<Token>>,
    /// 串行化 OpenAPI token 登录，避免并发失效时同时打智邦登录接口（可能触发登录风暴）；
    /// 锁内还保存最近一次失败，冷却期内让等待者共享同一个错误。
    token_login: Mutex<Option<LoginFailure>>,
    cache: Mutex<TtlCache<ForwardResponse>>,
}

impl Upstream {
    pub fn new(cfg: Arc<Config>, http: reqwest::Client, session: Arc<SessionManager>) -> Self {
        Self {
            cfg,
            http,
            session,
            token: Mutex::new(None),
            token_login: Mutex::new(None),
            cache: Mutex::new(TtlCache::new(256)),
        }
    }

    pub fn session(&self) -> &Arc<SessionManager> {
        &self.session
    }

    pub fn cache_stats(&self) -> (u64, u64, usize) {
        // 仅用于观测，锁冲突可忽略
        match self.cache.try_lock() {
            Ok(cache) => cache.stats(),
            Err(_) => (0, 0, 0),
        }
    }

    /// 取一个 Web 页面；遇到登录页自动重登并重试一次。
    pub async fn web_get(&self, path: &str) -> Result<WebPage> {
        self.web_get_session(&self.session, path, true).await
    }

    /// 取原始页面，不把登录页当作会话失效（/v1/raw 排障用，可以专门抓登录页本身）。
    pub async fn web_get_lenient(&self, path: &str) -> Result<WebPage> {
        self.web_get_session(&self.session, path, false).await
    }

    /// 用指定会话取页面：合同明细写入走独立的写入账号，避免扩大只读账号权限。
    pub async fn web_get_with(&self, session: &SessionManager, path: &str) -> Result<WebPage> {
        self.web_get_session(session, path, true).await
    }

    /// 用指定会话提交 WebForms 表单（application/x-www-form-urlencoded）。
    ///
    /// 智邦老版单据保存只认表单 POST + 页面 Cookie；响应可能是 ajaxscript 片段。
    /// 此方法会在提交后遇到登录页时重登并再提交一次，只供既有明细补写路径使用；
    /// 收货地址写单必须用 `web_post_form_once_with`，绝不盲重发写请求。
    pub async fn web_post_form_with(
        &self,
        session: &SessionManager,
        path: &str,
        form: &[(String, String)],
    ) -> Result<WebPage> {
        self.web_post_form_impl(session, path, form, true).await
    }

    /// 只提交一次 WebForms 表单：响应是登录页也只标记会话失效并报错，绝不重发写请求。
    pub async fn web_post_form_once_with(
        &self,
        session: &SessionManager,
        path: &str,
        form: &[(String, String)],
    ) -> Result<WebPage> {
        self.web_post_form_impl(session, path, form, false).await
    }

    async fn web_post_form_impl(
        &self,
        session: &SessionManager,
        path: &str,
        form: &[(String, String)],
        retry_on_login: bool,
    ) -> Result<WebPage> {
        let url = self.web_url(path)?;
        let payload = encode_form(form);
        let attempts = if retry_on_login { 2 } else { 1 };
        let mut last_error = None;
        for attempt in 0..attempts {
            let cookie = session.cookie(attempt > 0).await?;
            let started = Instant::now();
            let response = self
                .http
                .post(&url)
                .header(reqwest::header::COOKIE, cookie)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .header(reqwest::header::USER_AGENT, "zhibang-bridge/0.1")
                .body(payload.clone())
                .send()
                .await
                .with_context(|| format!("请求 {url} 失败"))?;
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let body = response.text().await.context("读取响应失败")?;
            let page = WebPage {
                status,
                content_type,
                body,
                elapsed_ms: started.elapsed().as_millis() as u64,
            };
            if looks_like_login(&page) {
                session.invalidate("提交表单后被重定向到登录页").await;
                last_error = Some(anyhow!("智邦返回登录页（HTTP {}）", page.status));
                continue;
            }
            return Ok(page);
        }
        Err(last_error.unwrap_or_else(|| anyhow!("请求 {url} 失败")))
    }

    async fn web_get_session(
        &self,
        session: &SessionManager,
        path: &str,
        detect_login: bool,
    ) -> Result<WebPage> {
        let url = self.web_url(path)?;
        let mut last_error = None;
        for attempt in 0..2 {
            let cookie = session.cookie(attempt > 0).await?;
            let started = Instant::now();
            let response = self
                .http
                .get(&url)
                .header(reqwest::header::COOKIE, cookie)
                .header(reqwest::header::USER_AGENT, "zhibang-bridge/0.1")
                .send()
                .await
                .with_context(|| format!("请求 {url} 失败"))?;
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let body = response.text().await.context("读取响应失败")?;
            let page = WebPage {
                status,
                content_type,
                body,
                elapsed_ms: started.elapsed().as_millis() as u64,
            };

            if detect_login && looks_like_login(&page) {
                session.invalidate("响应被重定向到登录页").await;
                last_error = Some(anyhow!("智邦返回登录页（HTTP {}）", page.status));
                continue;
            }
            return Ok(page);
        }
        Err(last_error.unwrap_or_else(|| anyhow!("请求 {url} 失败")))
    }

    fn web_url(&self, path: &str) -> Result<String> {
        if !path.starts_with('/') {
            bail!("路径必须以 / 开头");
        }
        if path.contains("://") {
            bail!("只允许站内相对路径");
        }
        Ok(format!("{}{}", self.cfg.base_url, path))
    }

    /// OpenAPI 转发：优先沿用调用方自带 token，没有才注入本进程的 token。
    ///
    /// 自带 token 时只发一次、失败原样返回：换用网关身份会造成审计日志里"单据是别人开的"。
    pub async fn openapi(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<Bytes>,
        content_type: Option<String>,
        caller_token: Option<String>,
    ) -> Result<ForwardResponse> {
        let caller_token = caller_token.filter(|t| !t.trim().is_empty());
        let cache_key = format!("{method} {path_and_query}");
        let cacheable =
            caller_token.is_none() && method == Method::GET && self.cfg.caches_path(path_and_query);

        if cacheable {
            if let Some(hit) = self.cache.lock().await.get(&cache_key) {
                return Ok(ForwardResponse {
                    cached: true,
                    ..hit
                });
            }
        }

        let mut last_error = None;
        let read = method == Method::GET
            || method == Method::HEAD
            || (method == Method::POST
                && path_and_query.split('?').next() == Some("/webapi/v3/sales/contract/detail"));
        let attempts = if read && caller_token.is_none() { 2 } else { 1 };
        let single_send;
        let client = if method == Method::GET || method == Method::HEAD {
            &self.http
        } else {
            let builder = reqwest::Client::builder()
                .timeout(self.cfg.http_timeout)
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never());
            single_send = if self.cfg.shipping_simulator() {
                builder.no_proxy()
            } else {
                builder
            }
            .build()?;
            &single_send
        };
        for _ in 0..attempts {
            let token = match &caller_token {
                Some(token) => token.clone(),
                None => self.api_token().await?,
            };
            let url = format!("{}{}", self.cfg.base_url, path_and_query);
            let started = Instant::now();
            let mut request = client
                .request(method.clone(), &url)
                .header("ZBAPI-Token", &token)
                .header(reqwest::header::USER_AGENT, "zhibang-bridge/0.1");
            if let Some(ct) = &content_type {
                request = request.header(reqwest::header::CONTENT_TYPE, ct);
            } else {
                request = request.header(reqwest::header::CONTENT_TYPE, "application/json");
            }
            if let Some(body) = &body {
                request = request.body(body.clone());
            }
            let response = request
                .send()
                .await
                .with_context(|| format!("请求 {url} 失败"))?;
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let bytes = response.bytes().await.context("读取智邦响应失败")?;
            let upstream_ms = started.elapsed().as_millis() as u64;

            if caller_token.is_none() && explicit_token_rejection(&bytes) {
                self.invalidate_token(&token).await;
                if read {
                    last_error = Some(anyhow!("智邦拒绝 OpenAPI token，已尝试重新登录"));
                    continue;
                }
            }

            let result = ForwardResponse {
                status,
                content_type,
                body: bytes,
                cached: false,
                upstream_ms,
                identity: if caller_token.is_some() {
                    "caller"
                } else {
                    "gateway"
                },
            };
            if cacheable {
                let ttl = self.cfg.forward_cache_ttl;
                self.cache
                    .lock()
                    .await
                    .put(cache_key.clone(), ttl, result.clone());
            }
            return Ok(result);
        }
        Err(last_error.unwrap_or_else(|| anyhow!("OpenAPI 请求失败")))
    }

    /// 移动端接口转发：/sysa/mobilephone/...，把请求体里的 `session` 换成本进程维护的会话。
    ///
    /// 智邦移动端接口用请求体里的 `session` 鉴权（不是 ZBAPI-Token 头），
    /// 会话过期时返回 token 无效/需要登录，这里自动重新登录并重试一次。
    pub async fn mobile(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<Bytes>,
        content_type: Option<String>,
    ) -> Result<ForwardResponse> {
        // 调用方已经在 body 里带了非空 session，就沿用它，不要改成网关账号。
        let caller_session = body_session(body.as_ref());
        let mut last_error = None;
        let attempts = if caller_session.is_some() { 1 } else { 2 };
        for _ in 0..attempts {
            let mut used_token = None;
            let payload = match &caller_session {
                Some(_) => body.clone(),
                None => {
                    let token = self.api_token().await?;
                    let payload = inject_session(body.as_ref(), &token);
                    used_token = Some(token);
                    payload
                }
            };
            let url = format!("{}{}", self.cfg.base_url, path_and_query);
            let started = Instant::now();
            let mut request = self
                .http
                .request(method.clone(), &url)
                .header(reqwest::header::USER_AGENT, "zhibang-bridge/0.1");
            request = request.header(
                reqwest::header::CONTENT_TYPE,
                content_type.as_deref().unwrap_or("application/json"),
            );
            if let Some(payload) = payload {
                request = request.body(payload);
            }
            let response = request
                .send()
                .await
                .with_context(|| format!("请求 {url} 失败"))?;
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let bytes = response.bytes().await.context("读取智邦响应失败")?;
            let upstream_ms = started.elapsed().as_millis() as u64;

            if auth_rejected(status, content_type.as_deref(), &bytes) {
                if caller_session.is_some() {
                    // 调用方会话失效由调用方负责重登，网关不替他换身份。
                    return Ok(ForwardResponse {
                        status,
                        content_type,
                        body: bytes,
                        cached: false,
                        upstream_ms,
                        identity: "caller",
                    });
                }
                if let Some(token) = used_token.as_deref() {
                    self.invalidate_token(token).await;
                }
                last_error = Some(anyhow!("智邦拒绝移动端会话，已尝试重新登录"));
                continue;
            }
            let (content_type, body) = if is_customer_list(path_and_query) {
                normalize_customer_list_response(content_type, bytes)
            } else {
                (content_type, bytes)
            };
            return Ok(ForwardResponse {
                status,
                content_type,
                body,
                cached: false,
                upstream_ms,
                identity: if caller_session.is_some() {
                    "caller"
                } else {
                    "gateway"
                },
            });
        }
        Err(last_error.unwrap_or_else(|| anyhow!("移动端请求失败")))
    }

    /// 只清掉「本次请求实际用过」的 token：并发下如果别的请求已经换上新 token，
    /// 这里不能把它误清掉，否则会退化成串行登录风暴。
    async fn invalidate_token(&self, used: &str) {
        let mut guard = self.token.lock().await;
        if guard.as_ref().is_some_and(|token| token.value == used) {
            *guard = None;
        }
    }

    async fn api_token(&self) -> Result<String> {
        // 局部前置检查：路由层已拦截，走到这里说明账号缺失属于配置错误，明确报出来而不是发空账号。
        let (api_user, api_password) =
            self.cfg.api_credentials().map_err(|err| anyhow!("{err}"))?;
        // 快路径不拿登录锁：正常命中缓存时不受正在进行的登录阻塞。
        if let Some(token) = self.cached_token().await {
            return Ok(token);
        }
        // 并发请求同时发现 token 失效时，只有第一个真正登录；其余请求等它写入后复用。
        // 失败时锁内保留失败记录，冷却期内直接返回同一个错误，避免 N 个请求各登录一次。
        let mut login = self.token_login.lock().await;
        if let Some(token) = self.cached_token().await {
            return Ok(token);
        }
        if let Some(failure) = login.as_ref() {
            if failure.at.elapsed() < LOGIN_FAILURE_COOLDOWN {
                return Err(anyhow!(failure.message.clone()));
            }
        }

        let token = match self.login_token(api_user, api_password).await {
            Ok(token) => token,
            Err(err) => {
                let message = format!("{err:#}");
                *login = Some(LoginFailure {
                    at: Instant::now(),
                    message: message.clone(),
                });
                return Err(anyhow!(message));
            }
        };
        *login = None;
        let mut guard = self.token.lock().await;
        *guard = Some(Token {
            value: token.clone(),
            fetched_at: Instant::now(),
        });
        tracing::info!(target: "openapi", "OpenAPI token 已刷新");
        Ok(token)
    }

    async fn cached_token(&self) -> Option<String> {
        let guard = self.token.lock().await;
        guard
            .as_ref()
            .filter(|token| token.fetched_at.elapsed() < self.cfg.api_token_ttl)
            .map(|token| token.value.clone())
    }

    async fn login_token(&self, api_user: &str, api_password: &str) -> Result<String> {
        let url = format!("{}/webapi/v3/ov1/login", self.cfg.base_url);
        let serial = {
            use rand::Rng;
            let mut rng = rand::thread_rng();
            (0..16)
                .map(|_| format!("{:x}", rng.gen_range(0..16)))
                .collect::<String>()
        };
        let payload = serde_json::json!({
            "datas": [
                { "id": "user", "val": format!("txt:{api_user}") },
                { "id": "password", "val": format!("txt:{api_password}") },
                { "id": "serialnum", "val": format!("txt:{serial}") }
            ]
        });
        let response = self
            .http
            .post(&url)
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("OpenAPI 登录请求失败：{url}"))?;
        let status = response.status();
        let text = response.text().await.context("读取 OpenAPI 登录响应失败")?;
        let value: Value = serde_json::from_str(&text).with_context(|| {
            format!(
                "OpenAPI 登录响应不是 JSON（HTTP {status}）：{}",
                truncate(&text, 200)
            )
        })?;
        value
            .pointer("/header/session")
            .and_then(|v| v.as_str())
            .or_else(|| value.get("session").and_then(|v| v.as_str()))
            .or_else(|| value.pointer("/header/token").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("OpenAPI 登录未返回 session：{}", truncate(&text, 200)))
    }
}

fn is_customer_list(path_and_query: &str) -> bool {
    path_and_query
        .split_once('?')
        .map_or(path_and_query, |(path, _)| path)
        == "/sysa/mobilephone/salesmanage/custom/list.asp"
}

fn normalize_customer_list_response(
    content_type: Option<String>,
    body: Bytes,
) -> (Option<String>, Bytes) {
    if serde_json::from_slice::<Value>(&body).is_ok() {
        return (Some("application/json".into()), body);
    }

    let Some(normalized) = escape_json_string_controls(&body) else {
        return (content_type, body);
    };
    if serde_json::from_slice::<Value>(&normalized).is_ok() {
        (Some("application/json".into()), Bytes::from(normalized))
    } else {
        (content_type, body)
    }
}

/// Repair raw JSON control characters only while inside a quoted string.
/// Outside strings, bytes are preserved so malformed structure remains visible.
fn escape_json_string_controls(body: &[u8]) -> Option<Vec<u8>> {
    let mut normalized = Vec::with_capacity(body.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut changed = false;

    for &byte in body {
        if in_string && byte < 0x20 {
            if escaped {
                return None;
            }
            match byte {
                b'\t' => normalized.extend_from_slice(b"\\t"),
                b'\n' => normalized.extend_from_slice(b"\\n"),
                b'\r' => normalized.extend_from_slice(b"\\r"),
                _ => normalized.extend_from_slice(format!("\\u{byte:04x}").as_bytes()),
            }
            changed = true;
            continue;
        }

        normalized.push(byte);
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        }
    }

    changed.then_some(normalized)
}

/// 读取调用方请求体里已有的 session；空字符串、非 JSON、无该字段都视为未提供。
pub(crate) fn body_session(body: Option<&Bytes>) -> Option<&str> {
    #[derive(serde::Deserialize)]
    struct SessionProbe<'a> {
        session: Option<&'a str>,
    }
    let probe: SessionProbe<'_> = serde_json::from_slice(body?).ok()?;
    probe.session.map(str::trim).filter(|s| !s.is_empty())
}

fn inject_session(body: Option<&Bytes>, token: &str) -> Option<Bytes> {
    let body = body?;
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return Some(body.clone());
    };
    let Some(object) = value.as_object_mut() else {
        return Some(body.clone());
    };
    object.insert("session".into(), Value::String(token.to_string()));
    Some(Bytes::from(serde_json::to_vec(&value).ok()?))
}

/// 2026-12 智邦升级后，旧版本签发的会话会被明确拒绝为「凭证版本过低」。
/// 这条消息只用于 OpenAPI token 与移动端 session；Web 页面被踢回登录页仍走 `looks_like_login`。
const SESSION_VERSION_REJECTED: &str = "会话凭证版本过低";

fn session_rejected(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    text.contains("需要登录")
        || text.contains("会话已失效")
        || text.contains("session无效")
        || text.contains("session expired")
        || text.contains("\"Code\":400") && text.contains("登录")
}

fn explicit_token_rejection(body: &[u8]) -> bool {
    let Ok(reply) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    matches!(reply["Code"].as_u64(), Some(400 | 401))
        && matches!(
            reply["Msg"].as_str().map(str::trim),
            Some(
                "token expired"
                    | "token失效"
                    | "token无效"
                    | "系统已升级，会话凭证版本过低"
                    | SESSION_VERSION_REJECTED
            )
        )
}

fn token_rejected(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    text.contains("token无效")
        || text.contains("token expired")
        || text.contains("token失效")
        // 对网关自己的 token/移动端 session 而言，凭证版本过低等价于 token 失效。
        || text.contains(SESSION_VERSION_REJECTED)
}

/// 移动端一次判断两种失效：token 侧（含升级后的凭证版本错误）与会话侧。
fn auth_rejected(status: u16, content_type: Option<&str>, body: &[u8]) -> bool {
    token_rejected(body)
        || session_rejected(body)
        || mobile_login_html(status, content_type, body)
        || mobile_session_empty(status, body)
}

/// 移动端接口有时以 HTTP 200 返回登录 HTML，而不是跳转或 JSON 错误。
fn mobile_login_html(status: u16, content_type: Option<&str>, body: &[u8]) -> bool {
    if status != 200
        || !content_type.is_some_and(|value| value.to_ascii_lowercase().contains("text/html"))
    {
        return false;
    }
    let text = String::from_utf8_lossy(body);
    let lower = text.to_ascii_lowercase();
    // 移动端目标接口约定返回 JSON，因此任何 HTML 响应都只能是登录页/会话失效页。
    // 额外保留常见标记，便于日志与测试表达该判断依据。
    text.trim_start().starts_with('<')
        || lower.contains("login.ashx")
        || text.contains("<title>登录")
        || lower.contains("<title>login")
        || lower.contains("name=\"username\"")
}

/// 移动端列表接口的会话拒绝信封常见为 header.status=15 且 Session 为空。
fn mobile_session_empty(status: u16, body: &[u8]) -> bool {
    if status != 200 {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let header = value.get("header").and_then(Value::as_object);
    let rejected = header
        .and_then(|header| header.get("status"))
        .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
        == Some(15);
    let session_empty = header
        .and_then(|header| header.get("Session").or_else(|| header.get("session")))
        .is_none_or(|value| value.as_str().is_none_or(|text| text.trim().is_empty()));
    rejected && session_empty
}

/// application/x-www-form-urlencoded 编码：空格编码为 %20，服务端同样接受。
fn encode_form(form: &[(String, String)]) -> String {
    use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
    const FORM: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'*')
        .remove(b'-')
        .remove(b'.')
        .remove(b'_');
    form.iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                utf8_percent_encode(key, FORM),
                utf8_percent_encode(value, FORM)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn looks_like_login(page: &WebPage) -> bool {
    if page.status == 302 || page.status == 401 || page.status == 403 {
        return true;
    }
    let html = page
        .content_type
        .as_deref()
        .is_some_and(|ct| ct.contains("text/html"));
    html && page.body.len() < 300_000 && page.body.contains("login.ashx")
}

fn truncate(input: &str, limit: usize) -> String {
    input.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn customer_list_repairs_raw_string_control_characters() {
        let malformed = Bytes::from_static(b"{\"name\":\"a\tb\",\"line\":\"c\nd\"}");
        let (content_type, normalized) =
            normalize_customer_list_response(Some("text/html; Charset=utf-8".into()), malformed);
        assert_eq!(content_type.as_deref(), Some("application/json"));
        let value: Value = serde_json::from_slice(&normalized).unwrap();
        assert_eq!(value["name"], "a\tb");
        assert_eq!(value["line"], "c\nd");
    }

    #[test]
    fn customer_list_leaves_invalid_structure_and_other_content_untouched() {
        let malformed = Bytes::from_static(b"<html>\tlogin</html>");
        let original_type = Some("text/html; charset=utf-8".into());
        let (content_type, body) =
            normalize_customer_list_response(original_type.clone(), malformed.clone());
        assert_eq!(content_type, original_type);
        assert_eq!(body, malformed);

        let valid = Bytes::from_static(br#"{"header":{"status":0}}"#);
        let (content_type, body) = normalize_customer_list_response(None, valid.clone());
        assert_eq!(content_type.as_deref(), Some("application/json"));
        assert_eq!(body, valid);
        assert!(is_customer_list(
            "/sysa/mobilephone/salesmanage/custom/list.asp?page=3"
        ));
        assert!(!is_customer_list(
            "/sysa/mobilephone/salesmanage/product/billlist.asp"
        ));
    }

    #[test]
    fn customer_list_repairs_the_observed_page_three_shape() {
        let mut row = String::from("{\"header\":{\"status\":0},\"name\":\"");
        row.push('a');
        row.push('\t');
        row.push('b');
        row.push_str("\"}");
        let (content_type, body) = normalize_customer_list_response(
            Some("text/html; Charset=utf-8".into()),
            Bytes::from(row),
        );
        assert_eq!(content_type.as_deref(), Some("application/json"));
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["header"]["status"], 0);
        assert_eq!(value["name"], "a\tb");
    }

    #[test]
    fn encode_form_matches_urlencoded_rules() {
        let encoded = encode_form(&[
            ("__cmdtag".into(), "__cmd_change".into()),
            ("b_f_sv_company".into(), "测试 客户".into()),
            ("b_f_sv_contractlist".into(), "abc".into()),
        ]);
        assert_eq!(
            encoded,
            "__cmdtag=__cmd_change&b_f_sv_company=%E6%B5%8B%E8%AF%95%20%E5%AE%A2%E6%88%B7&b_f_sv_contractlist=a%01%03b%02%04c"
        );
    }

    #[test]
    fn injects_session_into_json_object() {
        let body = Bytes::from_static(br#"{"session":"stale","cmdkey":"refresh"}"#);
        let out = inject_session(Some(&body), "fresh").unwrap();
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["session"], "fresh");
        assert_eq!(value["cmdkey"], "refresh");
    }

    #[test]
    fn passes_through_non_json_body() {
        let body = Bytes::from_static(b"a=1&b=2");
        let out = inject_session(Some(&body), "fresh").unwrap();
        assert_eq!(out, body);
    }

    #[test]
    fn missing_body_stays_missing() {
        assert!(inject_session(None, "fresh").is_none());
    }

    #[tokio::test]
    async fn api_token_fails_with_missing_credentials_before_network() {
        let cfg = Arc::new(Config::for_test("http://127.0.0.1:9"));
        let http = reqwest::Client::new();
        let session = Arc::new(SessionManager::new(cfg.clone(), http.clone()));
        let upstream = Upstream::new(cfg, http, session);
        let err = upstream.api_token().await.unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("ZB_API_USER"),
            "错误文案应提示缺失变量：{text}"
        );
    }

    #[tokio::test]
    async fn detail_refreshes_once_and_reuses_fresh_identity() {
        use axum::{routing::post, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let logins = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let auth = logins.clone();
        let sent = calls.clone();
        let path = "/webapi/v3/sales/contract/detail";
        let app=Router::new().route("/webapi/v3/ov1/login",post(move || async move {
            axum::Json(serde_json::json!({"header":{"session":format!("fixture{}",auth.fetch_add(1,Ordering::SeqCst))}}))
        })).route(path,post(move |headers:axum::http::HeaderMap| async move {
            sent.fetch_add(1,Ordering::SeqCst);
            if headers["zbapi-token"]=="fixture1" {r#"{"Code":200,"Msg":"token expired"}"#} else {r#"{"Code":400,"Msg":"token expired"}"#}
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::for_test(&format!("http://{}", listener.local_addr().unwrap()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        config.api_user = Some("fixture".into());
        config.api_password = Some("fixture".into());
        let cfg = Arc::new(config);
        let http = reqwest::Client::new();
        let session = Arc::new(SessionManager::new(cfg.clone(), http.clone()));
        let upstream = Upstream::new(cfg, http, session);
        for caller in [None, Some("caller".to_owned()), None, None] {
            let expected = if caller.is_some() { 400 } else { 200 };
            let result = upstream
                .openapi(
                    Method::POST,
                    &format!("{path}?view=full"),
                    None,
                    None,
                    caller,
                )
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&result.body).unwrap()["Code"],
                expected
            );
        }
        assert_eq!(logins.load(Ordering::SeqCst), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn contract_add_never_replays_or_relogs() {
        use axum::{http::StatusCode, routing::post, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let path = "/webapi/v3/sale/contract/add";
        let sends = Arc::new(AtomicUsize::new(0));
        let logins = Arc::new(AtomicUsize::new(0));
        let count = sends.clone();
        let auth = logins.clone();
        let app = Router::new()
            .route(
                "/webapi/v3/ov1/login",
                post(move || async move {
                    auth.fetch_add(1, Ordering::SeqCst);
                    r#"{"header":{"session":"test"}}"#
                }),
            )
            .route(
                path,
                post(move || async move {
                    let (status, body) = match count.fetch_add(1, Ordering::SeqCst) {
                        0 => (StatusCode::OK, r#"{"Code":200,"Remark":"token expired"}"#),
                        1 => (StatusCode::UNAUTHORIZED, "token expired"),
                        _ => (StatusCode::TEMPORARY_REDIRECT, ""),
                    };
                    (status, [("location", path)], body)
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::for_test(&format!("http://{}", listener.local_addr().unwrap()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        config.api_user = Some("fixture".into());
        config.api_password = Some("fixture".into());
        let cfg = Arc::new(config);
        let http = reqwest::Client::new();
        let session = Arc::new(SessionManager::new(cfg.clone(), http.clone()));
        let upstream = Upstream::new(cfg, http, session);
        for (index, status) in [200, 401, 307, 307].into_iter().enumerate() {
            let caller = (index == 3).then(|| "caller".to_owned());
            let reply = upstream
                .openapi(Method::POST, path, None, None, caller)
                .await
                .unwrap();
            assert_eq!(reply.status, status);
            assert_eq!(sends.load(Ordering::SeqCst), index + 1);
            assert_eq!(logins.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn api_token_login_is_single_flight() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::extract::State as AxumState;
        use axum::routing::post;
        use axum::Router;

        async fn login(AxumState(count): AxumState<Arc<AtomicUsize>>) -> &'static str {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            r#"{"header":{"session":"fresh-token"}}"#
        }

        let count = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/webapi/v3/ov1/login", post(login))
            .with_state(count.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut cfg = Config::for_test(&base);
        cfg.api_user = Some("api-user".into());
        cfg.api_password = Some("api-password".into());
        let cfg = Arc::new(cfg);
        let http = reqwest::Client::new();
        let session = Arc::new(SessionManager::new(cfg.clone(), http.clone()));
        let upstream = Arc::new(Upstream::new(cfg, http, session));

        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let upstream = upstream.clone();
                tokio::spawn(async move { upstream.api_token().await.unwrap() })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap(), "fresh-token");
        }
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "并发请求只应触发一次 OpenAPI 登录"
        );
    }

    #[tokio::test]
    async fn api_token_failure_is_shared_during_cooldown() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::extract::State as AxumState;
        use axum::http::StatusCode;
        use axum::routing::post;
        use axum::Router;

        async fn login(
            AxumState(count): AxumState<Arc<AtomicUsize>>,
        ) -> (StatusCode, &'static str) {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            (StatusCode::INTERNAL_SERVER_ERROR, "boom")
        }

        let count = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/webapi/v3/ov1/login", post(login))
            .with_state(count.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut cfg = Config::for_test(&base);
        cfg.api_user = Some("api-user".into());
        cfg.api_password = Some("api-password".into());
        let cfg = Arc::new(cfg);
        let http = reqwest::Client::new();
        let session = Arc::new(SessionManager::new(cfg.clone(), http.clone()));
        let upstream = Arc::new(Upstream::new(cfg, http, session));

        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let upstream = upstream.clone();
                tokio::spawn(async move { upstream.api_token().await.unwrap_err().to_string() })
            })
            .collect();
        for task in tasks {
            let error = task.await.unwrap();
            assert!(
                error.contains("OpenAPI 登录响应不是 JSON"),
                "错误应来自登录失败：{error}"
            );
        }
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "冷却期内并发请求不应重复登录"
        );
    }

    #[tokio::test]
    async fn invalidate_token_does_not_clear_a_newer_token() {
        let cfg = Arc::new(Config::for_test("http://127.0.0.1:9"));
        let http = reqwest::Client::new();
        let session = Arc::new(SessionManager::new(cfg.clone(), http.clone()));
        let upstream = Upstream::new(cfg, http, session);

        *upstream.token.lock().await = Some(Token {
            value: "old".into(),
            fetched_at: Instant::now(),
        });
        upstream.invalidate_token("old").await;
        assert!(upstream.token.lock().await.is_none());

        *upstream.token.lock().await = Some(Token {
            value: "fresh".into(),
            fetched_at: Instant::now(),
        });
        upstream.invalidate_token("old").await;
        assert_eq!(
            upstream
                .token
                .lock()
                .await
                .as_ref()
                .map(|token| token.value.as_str()),
            Some("fresh")
        );
    }

    #[test]
    fn reads_caller_session_only_when_non_empty() {
        let body = Bytes::from_static(br#"{"session":"abc123"}"#);
        assert_eq!(body_session(Some(&body)), Some("abc123"));
        let blank = Bytes::from_static(br#"{"session":"  "}"#);
        assert!(body_session(Some(&blank)).is_none());
        let missing = Bytes::from_static(br#"{"cmdkey":"refresh"}"#);
        assert!(body_session(Some(&missing)).is_none());
        assert!(body_session(None).is_none());
    }

    #[test]
    fn detects_rejected_session() {
        assert!(session_rejected(
            "{\"Code\":400,\"Msg\":\"需要登录\"}".as_bytes()
        ));
        assert!(session_rejected("会话已失效".as_bytes()));
        assert!(session_rejected("需要登录".as_bytes()));
        assert!(session_rejected("session无效".as_bytes()));
        assert!(session_rejected("session expired".as_bytes()));
        assert!(session_rejected(
            "{\"Code\":400,\"Msg\":\"请重新登录\"}".as_bytes()
        ));
        // 升级提示属于 token/移动端会话，不应由 Web 页面会话谓词兜底。
        assert!(!session_rejected(SESSION_VERSION_REJECTED.as_bytes()));
        assert!(!session_rejected(br#"{"header":{"status":0}}"#));
    }

    #[test]
    fn detects_rejected_token() {
        assert!(token_rejected(
            "{\"Code\":400,\"Msg\":\"token无效\"}".as_bytes()
        ));
        assert!(token_rejected("token expired".as_bytes()));
        assert!(token_rejected("token失效".as_bytes()));
        assert!(token_rejected(
            "{\"Code\":400,\"Msg\":\"系统已升级，会话凭证版本过低\"}".as_bytes()
        ));
        assert!(!token_rejected(
            "{\"Code\":200,\"Msg\":\"保存成功\"}".as_bytes()
        ));
    }

    #[test]
    fn auth_rejected_is_single_predicate_for_mobile() {
        assert!(auth_rejected(
            200,
            Some("application/json"),
            SESSION_VERSION_REJECTED.as_bytes()
        ));
        assert!(auth_rejected(
            200,
            Some("application/json"),
            "需要登录".as_bytes()
        ));
        assert!(auth_rejected(
            200,
            Some("application/json"),
            "token expired".as_bytes()
        ));
        assert!(!auth_rejected(
            200,
            Some("application/json"),
            br#"{"header":{"status":0}}"#
        ));
    }

    #[test]
    fn detects_mobile_html_login_and_empty_session_envelope() {
        assert!(auth_rejected(
            200,
            Some("text/html; charset=utf-8"),
            br#"<html><title>login</title><script src=\"/sysn/view/init/login.ashx\"></script>"#
        ));
        assert!(auth_rejected(
            200,
            Some("application/json"),
            br#"{"header":{"status":15,"Session":""}}"#
        ));
        assert!(!auth_rejected(
            200,
            Some("application/json"),
            br#"{"header":{"status":15,"Session":"valid"}}"#
        ));
    }

    #[test]
    fn login_page_detection_requires_html_and_marker() {
        let page = WebPage {
            status: 200,
            content_type: Some("text/html; charset=utf-8".into()),
            body: "<script src='/sysn/view/init/login.ashx'>".into(),
            elapsed_ms: 1,
        };
        assert!(looks_like_login(&page));
        let page = WebPage {
            content_type: Some("application/json".into()),
            body: "login.ashx".into(),
            ..page
        };
        assert!(!looks_like_login(&page));
    }
}
