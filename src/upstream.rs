//! 与智邦实例通信：Web 页面（逆向接口）与 OpenAPI（转发）。

use std::sync::Arc;
use std::time::Instant;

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

pub struct Upstream {
    cfg: Arc<Config>,
    http: reqwest::Client,
    session: Arc<SessionManager>,
    token: Mutex<Option<Token>>,
    cache: Mutex<TtlCache<ForwardResponse>>,
}

impl Upstream {
    pub fn new(cfg: Arc<Config>, http: reqwest::Client, session: Arc<SessionManager>) -> Self {
        Self {
            cfg,
            http,
            session,
            token: Mutex::new(None),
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
    pub async fn web_post_form_with(
        &self,
        session: &SessionManager,
        path: &str,
        form: &[(String, String)],
    ) -> Result<WebPage> {
        let url = self.web_url(path)?;
        let payload = encode_form(form);
        let mut last_error = None;
        for attempt in 0..2 {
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
        let attempts = if caller_token.is_some() { 1 } else { 2 };
        for attempt in 0..attempts {
            let token = match &caller_token {
                Some(token) => token.clone(),
                None => self.api_token(attempt > 0).await?,
            };
            let url = format!("{}{}", self.cfg.base_url, path_and_query);
            let started = Instant::now();
            let mut request = self
                .http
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

            if token_rejected(&bytes) && caller_token.is_none() {
                *self.token.lock().await = None;
                last_error = Some(anyhow!("智邦拒绝 OpenAPI token，已尝试重新登录"));
                continue;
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
        for attempt in 0..attempts {
            let payload = match &caller_session {
                Some(_) => body.clone(),
                None => {
                    let token = self.api_token(attempt > 0).await?;
                    inject_session(body.as_ref(), &token)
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

            if token_rejected(&bytes) || session_rejected(&bytes) {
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
                *self.token.lock().await = None;
                last_error = Some(anyhow!("智邦拒绝移动端会话，已尝试重新登录"));
                continue;
            }
            return Ok(ForwardResponse {
                status,
                content_type,
                body: bytes,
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

    async fn api_token(&self, force: bool) -> Result<String> {
        // 局部前置检查：路由层已拦截，走到这里说明账号缺失属于配置错误，明确报出来而不是发空账号。
        let (api_user, api_password) =
            self.cfg.api_credentials().map_err(|err| anyhow!("{err}"))?;
        {
            let guard = self.token.lock().await;
            if !force {
                if let Some(token) = guard.as_ref() {
                    if token.fetched_at.elapsed() < self.cfg.api_token_ttl {
                        return Ok(token.value.clone());
                    }
                }
            }
        }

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
        let token = value
            .pointer("/header/session")
            .and_then(|v| v.as_str())
            .or_else(|| value.get("session").and_then(|v| v.as_str()))
            .or_else(|| value.pointer("/header/token").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("OpenAPI 登录未返回 session：{}", truncate(&text, 200)))?
            .to_string();

        let mut guard = self.token.lock().await;
        *guard = Some(Token {
            value: token.clone(),
            fetched_at: Instant::now(),
        });
        tracing::info!(target: "openapi", "OpenAPI token 已刷新");
        Ok(token)
    }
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

fn session_rejected(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    text.contains("需要登录")
        || text.contains("会话已失效")
        || text.contains("会话凭证版本过低")
        || text.contains("session无效")
        || text.contains("session expired")
        || text.contains("\"Code\":400") && text.contains("登录")
}

fn token_rejected(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    text.contains("token无效")
        || text.contains("token expired")
        || text.contains("token失效")
        // 2026-12 智邦升级后，旧版本签发的会话会被明确拒绝为「凭证版本过低」。
        // 对网关自己的 token/移动端 session 而言这与 token 失效等价，应触发重新登录。
        || text.contains("会话凭证版本过低")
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
        let err = upstream.api_token(false).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("ZB_API_USER"),
            "错误文案应提示缺失变量：{text}"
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
        assert!(session_rejected(
            "{\"header\":{\"status\":2,\"message\":\"系统已升级，会话凭证版本过低，请退出后，重新输入账号密码登录进入。\"}}"
                .as_bytes()
        ));
        assert!(!session_rejected(br#"{"header":{"status":0}}"#));
    }

    #[test]
    fn detects_rejected_token() {
        assert!(token_rejected(
            "{\"Code\":400,\"Msg\":\"token无效\"}".as_bytes()
        ));
        assert!(token_rejected("token expired".as_bytes()));
        assert!(token_rejected(
            "{\"Code\":400,\"Msg\":\"系统已升级，会话凭证版本过低\"}".as_bytes()
        ));
        assert!(!token_rejected(
            "{\"Code\":200,\"Msg\":\"保存成功\"}".as_bytes()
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
