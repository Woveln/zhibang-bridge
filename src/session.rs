//! 智邦 Web 会话：账号密码登录 → Cookie 复用 → 失效自动重登。
//!
//! 只做一件事：给调用方一个可用的 Cookie 头。登录协议见 docs/REVERSE-ENGINEERING.md。

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::config::Config;
use crate::crypto;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    LoggedOut,
    LoggedIn,
    Expired,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub phase: Phase,
    pub account: String,
    pub logged_in_at: Option<DateTime<Utc>>,
    pub login_count: u64,
    pub relogin_count: u64,
    pub last_login_ms: Option<u64>,
    pub last_error: Option<String>,
}

struct Inner {
    phase: Phase,
    cookie: Option<String>,
    logged_in_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
    last_login_ms: Option<u64>,
    login_count: u64,
    relogin_count: u64,
}

/// 一组 WebForms 登录凭据。默认用 ZB_WEB_USER；合同明细写入可单独配 ZB_SAVE_USER。
#[derive(Clone, Debug)]
struct Credentials {
    user: String,
    password: String,
}

pub struct SessionManager {
    cfg: Arc<Config>,
    http: reqwest::Client,
    credentials: Credentials,
    inner: Mutex<Inner>,
    /// 串行化登录，避免并发请求同时触发重登
    login_lock: Mutex<()>,
}

impl SessionManager {
    pub fn new(cfg: Arc<Config>, http: reqwest::Client) -> Self {
        let credentials = Credentials {
            user: cfg.web_user.clone(),
            password: cfg.web_password.clone(),
        };
        Self::with_credentials_inner(cfg, http, credentials)
    }

    /// 用另一组账号登录（合同明细写入账号），其余行为与默认会话一致。
    pub fn with_credentials(
        cfg: Arc<Config>,
        http: reqwest::Client,
        user: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        let credentials = Credentials {
            user: user.into(),
            password: password.into(),
        };
        Self::with_credentials_inner(cfg, http, credentials)
    }

    fn with_credentials_inner(
        cfg: Arc<Config>,
        http: reqwest::Client,
        credentials: Credentials,
    ) -> Self {
        Self {
            cfg,
            http,
            credentials,
            inner: Mutex::new(Inner {
                phase: Phase::LoggedOut,
                cookie: None,
                logged_in_at: None,
                last_error: None,
                last_login_ms: None,
                login_count: 0,
                relogin_count: 0,
            }),
            login_lock: Mutex::new(()),
        }
    }

    pub fn account(&self) -> String {
        mask_account(&self.credentials.user)
    }

    pub async fn status(&self) -> Status {
        let inner = self.inner.lock().await;
        Status {
            phase: inner.phase,
            account: mask_account(&self.credentials.user),
            logged_in_at: inner.logged_in_at,
            login_count: inner.login_count,
            relogin_count: inner.relogin_count,
            last_login_ms: inner.last_login_ms,
            last_error: inner.last_error.clone(),
        }
    }

    /// 拿到可用 Cookie；没有或已失效则登录。force=true 强制重新登录。
    pub async fn cookie(&self, force: bool) -> Result<String> {
        {
            let inner = self.inner.lock().await;
            if !force && inner.phase == Phase::LoggedIn {
                if let Some(cookie) = &inner.cookie {
                    return Ok(cookie.clone());
                }
            }
        }
        self.login(force).await?;
        let inner = self.inner.lock().await;
        inner
            .cookie
            .clone()
            .ok_or_else(|| anyhow!("登录成功但没有拿到会话 Cookie"))
    }

    /// 标记会话失效，下次调用会重新登录。
    pub async fn invalidate(&self, reason: &str) {
        let mut inner = self.inner.lock().await;
        inner.phase = Phase::Expired;
        inner.cookie = None;
        inner.last_error = Some(format!("会话失效：{reason}"));
        inner.relogin_count += 1;
    }

    async fn login(&self, force: bool) -> Result<()> {
        let _guard = self.login_lock.lock().await;
        {
            let inner = self.inner.lock().await;
            if !force && inner.phase == Phase::LoggedIn && inner.cookie.is_some() {
                return Ok(());
            }
        }

        let started = std::time::Instant::now();
        let result = self.login_once().await;

        let mut inner = self.inner.lock().await;
        match result {
            Ok(cookie) => {
                inner.phase = Phase::LoggedIn;
                inner.cookie = Some(cookie);
                inner.logged_in_at = Some(Utc::now());
                inner.last_error = None;
                inner.last_login_ms = Some(started.elapsed().as_millis() as u64);
                inner.login_count += 1;
                tracing::info!(
                    target: "session",
                    account = %self.account(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "智邦会话登录成功"
                );
                Ok(())
            }
            Err(err) => {
                inner.phase = Phase::Failed;
                inner.cookie = None;
                inner.last_error = Some(format!("{err:#}"));
                tracing::error!(
                    target: "session",
                    account = %self.account(),
                    error = %format!("{err:#}"),
                    "智邦会话登录失败"
                );
                Err(err)
            }
        }
    }

    async fn login_once(&self) -> Result<String> {
        let base = &self.cfg.base_url;
        let pairs = login_pairs(&self.cfg, &self.credentials);
        let form = crypto::encode_form(&pairs);

        let response = self
            .http
            .post(format!("{base}/sysn/view/init/login.ashx?jax=zb"))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form)
            .send()
            .await
            .context("提交登录表单失败")?;

        let mut cookies = Cookies::default();
        cookies.absorb(response.headers());
        let status = response.status();
        let text = response.text().await.context("读取登录响应失败")?;
        let (code, message) = parse_result(&text).ok_or_else(|| {
            anyhow!(
                "登录响应无法解析（HTTP {status}，{} 字节）；通常是编码顺序错误或实例地址不对",
                text.len()
            )
        })?;
        if code != 0 {
            bail!("智邦拒绝登录：{message}（result={code}）");
        }
        if message.len() < 16 {
            bail!("登录响应缺少 sign（message 过短）");
        }

        let dvn = Utc::now().timestamp_millis();
        let login_url = format!("{base}/sysn/view/init/login.ashx");
        let body = format!(
            "sign={}&loginUrl={}&systemType=1&__ajaxsign=1",
            percent_encode(&message),
            percent_encode(&login_url)
        );
        let response = self
            .http
            .post(format!("{base}/SYSA/checkin2.asp?dvn={dvn}"))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .context("提交 checkin2 失败")?;
        cookies.absorb(response.headers());
        let text = response.text().await.context("读取 checkin2 响应失败")?;
        let ok = text.contains("登录成功") || parse_result(&text).is_some_and(|(c, _)| c == 0);
        if !ok {
            bail!("checkin2 未确认登录成功：{}", truncate(&text, 120));
        }
        if cookies.is_empty() {
            bail!("checkin2 成功但没有下发任何 Cookie");
        }
        Ok(cookies.header())
    }
}

/// 登录表单的 19 个参数，顺序与实测一致（服务端不校验顺序，但保持一致便于对比抓包）。
fn login_pairs(cfg: &Config, credentials: &Credentials) -> Vec<(&'static str, String)> {
    let login_url = format!(
        "{}/sysn/view/init/login.ashx",
        cfg.base_url.replace(':', "%3A")
    );
    vec![
        ("usname", escape(credentials.user.as_str())),
        ("password", credentials.password.clone()),
        ("remberus", "1".into()),
        ("remberps", String::new()),
        ("yzmcode", String::new()),
        ("subsystemkey", String::new()),
        ("subsystemuid", "-1".into()),
        ("jmgpwd", String::new()),
        ("jmgguid", String::new()),
        ("jmgmiyao", String::new()),
        ("MACAddr", String::new()),
        ("mobileloginkey", String::new()),
        ("clientrndsign", random_digits(16)),
        ("loginUrl", login_url),
        ("loginway", "1".into()),
        ("LangIndex", "zh_cn".into()),
        ("__msgid", "DoLogin".into()),
        ("__syscurr_cmd_text", "%u767B%20%20%u5F55".into()),
        ("__ajaxsign", "1".into()),
    ]
}

/// JS escape() 的等价实现：非 ASCII 字符转成 %uXXXX。
fn escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 6);
    for ch in input.chars() {
        match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '@' | '*' | '_' | '+' | '-' | '.' | '/' => {
                out.push(ch)
            }
            ' ' => out.push_str("%20"),
            _ => {
                let mut buf = [0u16; 2];
                for unit in ch.encode_utf16(&mut buf) {
                    out.push_str(&format!("%u{unit:04X}"));
                }
            }
        }
    }
    out
}

fn random_digits(n: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..n)
        .map(|_| char::from(b'0' + rng.gen_range(0..10)))
        .collect()
}

fn percent_encode(input: &str) -> String {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    utf8_percent_encode(input, NON_ALPHANUMERIC).to_string()
}

fn truncate(input: &str, limit: usize) -> String {
    input.chars().take(limit).collect()
}

/// 宽松解析 {result:0,message:"..."}；服务端返回的不是严格 JSON。
fn parse_result(text: &str) -> Option<(i64, String)> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        if let Some(result) = value.get("result") {
            let code = result
                .as_i64()
                .or_else(|| result.as_str().and_then(|s| s.trim().parse().ok()));
            if let Some(code) = code {
                let message = value
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or_default()
                    .to_string();
                return Some((code, message));
            }
        }
    }

    let idx = text.find("result")?;
    let rest = text[idx + "result".len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    let code: i64 = rest[..end].parse().ok()?;

    let msg_idx = text.find("message")?;
    let rest = text[msg_idx + "message".len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"').unwrap_or(rest.len());
    Some((code, rest[..end].to_string()))
}

#[derive(Default)]
struct Cookies {
    jar: BTreeMap<String, String>,
}

impl Cookies {
    fn absorb(&mut self, headers: &reqwest::header::HeaderMap) {
        for value in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(text) = value.to_str() else { continue };
            let pair = text.split(';').next().unwrap_or_default().trim();
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty()
                || name.eq_ignore_ascii_case("expires")
                || name.eq_ignore_ascii_case("path")
            {
                continue;
            }
            self.jar.insert(name.to_string(), value.trim().to_string());
        }
    }

    fn is_empty(&self) -> bool {
        self.jar.is_empty()
    }

    fn header(&self) -> String {
        self.jar
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn mask_account(account: &str) -> String {
    let chars: Vec<char> = account.chars().collect();
    if chars.len() <= 1 {
        return "*".into();
    }
    let keep = chars.len().min(2);
    format!("{}***", chars[..keep].iter().collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_loose_result() {
        assert_eq!(
            parse_result(r#"{result:0,message:"abc123"}"#),
            Some((0, "abc123".into()))
        );
        assert_eq!(
            parse_result(r#"{"result":-1,"message":"密码错误"}"#),
            Some((-1, "密码错误".into()))
        );
        assert!(parse_result("<html>login</html>").is_none());
    }

    #[test]
    fn escapes_unicode_like_js_escape() {
        assert_eq!(escape("邓伊华"), "%u9093%u4F0A%u534E");
        assert_eq!(escape("abc-1_2"), "abc-1_2");
    }
}
