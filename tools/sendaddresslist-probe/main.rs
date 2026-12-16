//! One-shot, read-only probe for the Zhibang customer shipping-address list callback.
//!
//! Frozen scope (do not generalize):
//! - target customer id is fixed to 5890;
//! - exactly one Web login sequence (2 POSTs), one shell GET, one callback POST;
//! - no redirect following, no retries, no automatic re-login, no pagination;
//! - stops on any anomaly or empty result;
//! - outputs only a redacted structural report (never row values, credentials,
//!   cookies, raw pages, or raw server error bodies);
//! - reads only ZB_BASE_URL, ZB_WEB_USER, and ZB_WEB_PASSWORD_FILE;
//! - does not listen, does not persist files, and does not read the full env or
//!   any save/api identity.

use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rand::Rng;
use reqwest::header::{CONTENT_TYPE, COOKIE, SET_COOKIE, USER_AGENT};
use reqwest::redirect::Policy;
use reqwest::Client;
use serde_json::{json, Value};

const TOOL: &str = "zhibang-bridge-sendaddresslist-readonly-probe";
const VERSION: &str = "1.0.0";
const CUSTOMER_ID: u64 = 5890;

const LOGIN_SUBMIT_PATH: &str = "/sysn/view/init/login.ashx?jax=zb";
const LOGIN_RESULT_PATH: &str = "/sysn/view/init/login.ashx";
const CHECKIN_PATH: &str = "/SYSA/checkin2.asp";
const LIST_PATH: &str = "/SYSN/view/store/sent/sendaddresslist.ashx";
const PAGE_PARAMS_MARKER: &str = "PageInitParams[0]=";
const LIST_PAGE_SIZE: u32 = 500;
const LIST_PAGE_INDEX: u32 = 1;

const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const LOGIN_BODY_LIMIT: usize = 64 * 1024;
const SHELL_BODY_LIMIT: usize = 2 * 1024 * 1024;
const CALLBACK_BODY_LIMIT: usize = 4 * 1024 * 1024;
const USER_AGENT_VALUE: &str = "zhibang-bridge/0.1";

const LOGIN_URL_VALUE: &str = "%u767B%20%20%u5F55";

#[derive(Clone, Copy, Debug, Default)]
struct Requests {
    login_submit_posts: u8,
    login_checkin_posts: u8,
    shell_gets: u8,
    callback_posts: u8,
}

#[derive(Debug)]
struct ProbeError {
    stage: &'static str,
    code: &'static str,
    http_status: Option<u16>,
    exit_code: u8,
}

impl ProbeError {
    fn config(code: &'static str) -> Self {
        Self {
            stage: "config",
            code,
            http_status: None,
            exit_code: 5,
        }
    }

    fn request(stage: &'static str, code: &'static str) -> Self {
        Self {
            stage,
            code,
            http_status: None,
            exit_code: 6,
        }
    }

    fn http_status(stage: &'static str, code: &'static str, status: u16) -> Self {
        Self {
            stage,
            code,
            http_status: Some(status),
            exit_code: 6,
        }
    }

    fn response(stage: &'static str, code: &'static str) -> Self {
        Self {
            stage,
            code,
            http_status: None,
            exit_code: 7,
        }
    }

    fn timeout(stage: &'static str) -> Self {
        Self {
            stage,
            code: "timeout",
            http_status: None,
            exit_code: 4,
        }
    }
}

struct Config {
    base_url: String,
    user: String,
    password: String,
}

struct Probe {
    base_url: String,
    user: String,
    client: Client,
    cookie: String,
    deadline: Instant,
    requests: Requests,
}

#[derive(Debug)]
struct HttpResult {
    status: u16,
    set_cookies: Vec<String>,
    body: Vec<u8>,
}

#[derive(Default)]
struct Cookies {
    jar: BTreeMap<String, String>,
}

impl Cookies {
    fn absorb(&mut self, set_cookies: &[String]) {
        for text in set_cookies {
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

struct ListState {
    view_state: String,
    list_view_id: String,
}

struct RunOutcome {
    structure: Value,
    result: &'static str,
    anomalies: Vec<&'static str>,
    exit_code: u8,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let (report, code) = run().await;
    let rendered = match serde_json::to_string_pretty(&report) {
        Ok(text) => text,
        Err(_) => format!(
            "{{\"tool\":\"{TOOL}\",\"version\":\"{VERSION}\",\"customer_id\":{CUSTOMER_ID},\"result\":\"error\",\"error\":{{\"stage\":\"output\",\"code\":\"serialize_failed\"}}}}"
        ),
    };
    println!("{rendered}");
    ExitCode::from(code)
}

fn base_report(requests: &Requests, result: &str) -> Value {
    json!({
        "tool": TOOL,
        "version": VERSION,
        "customer_id": CUSTOMER_ID,
        "result": result,
        "requests": {
            "login_submit_posts": requests.login_submit_posts,
            "login_checkin_posts": requests.login_checkin_posts,
            "shell_gets": requests.shell_gets,
            "callback_posts": requests.callback_posts,
        },
        "error": null,
        "anomalies": [],
        "structure": null,
    })
}

async fn run() -> (Value, u8) {
    if std::env::args_os().len() != 1 {
        let err = ProbeError::config("unexpected_args");
        return error_report(Requests::default(), err);
    }

    let cfg = match load_config() {
        Ok(cfg) => cfg,
        Err(err) => return error_report(Requests::default(), err),
    };
    let client = match Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .user_agent(USER_AGENT_VALUE)
        .build()
    {
        Ok(client) => client,
        Err(_) => {
            return error_report(
                Requests::default(),
                ProbeError::config("client_build_failed"),
            )
        }
    };

    let mut probe = Probe {
        base_url: cfg.base_url,
        user: cfg.user,
        client,
        cookie: String::new(),
        deadline: Instant::now() + TOTAL_TIMEOUT,
        requests: Requests::default(),
    };
    let password = cfg.password;
    let outcome = run_probe(&mut probe, &password).await;
    drop(password);
    let requests = probe.requests;
    drop(probe);

    match outcome {
        Ok(outcome) => {
            let mut report = base_report(&requests, outcome.result);
            report["anomalies"] = json!(outcome.anomalies);
            report["structure"] = outcome.structure;
            (report, outcome.exit_code)
        }
        Err(err) => error_report(requests, err),
    }
}

fn error_report(requests: Requests, err: ProbeError) -> (Value, u8) {
    let result = if err.code == "timeout" {
        "timeout"
    } else {
        "error"
    };
    let mut report = base_report(&requests, result);
    let mut error = serde_json::Map::new();
    error.insert("stage".into(), json!(err.stage));
    error.insert("code".into(), json!(err.code));
    if let Some(status) = err.http_status {
        error.insert("http_status".into(), json!(status));
    }
    report["error"] = Value::Object(error);
    (report, err.exit_code)
}

fn load_config() -> Result<Config, ProbeError> {
    let raw_base = std::env::var("ZB_BASE_URL").map_err(|_| ProbeError::config("env_missing"))?;
    let base_url = raw_base.trim().trim_end_matches('/').to_string();
    if base_url.is_empty() {
        return Err(ProbeError::config("base_url_invalid"));
    }
    let parsed =
        reqwest::Url::parse(&base_url).map_err(|_| ProbeError::config("base_url_invalid"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !(parsed.path().is_empty() || parsed.path() == "/")
    {
        return Err(ProbeError::config("base_url_invalid"));
    }

    let user = std::env::var("ZB_WEB_USER")
        .map_err(|_| ProbeError::config("env_missing"))?
        .trim()
        .to_string();
    if user.is_empty() {
        return Err(ProbeError::config("env_missing"));
    }

    let password_path = std::env::var("ZB_WEB_PASSWORD_FILE")
        .map_err(|_| ProbeError::config("env_missing"))?
        .trim()
        .to_string();
    if password_path.is_empty() {
        return Err(ProbeError::config("env_missing"));
    }
    let password = std::fs::read_to_string(&password_path)
        .map_err(|_| ProbeError::config("password_file_unreadable"))?
        .trim()
        .to_string();
    if password.is_empty() {
        return Err(ProbeError::config("password_empty"));
    }

    Ok(Config {
        base_url,
        user,
        password,
    })
}

async fn run_probe(probe: &mut Probe, password: &str) -> Result<RunOutcome, ProbeError> {
    login(probe, password).await?;
    let state = fetch_shell(probe).await?;
    let callback = fetch_callback(probe, &state).await?;
    inspect_callback(&callback)
}

async fn http_request(
    probe: &mut Probe,
    stage: &'static str,
    requests_field: RequestKind,
    request: reqwest::RequestBuilder,
    body_limit: usize,
) -> Result<HttpResult, ProbeError> {
    let now = Instant::now();
    if now >= probe.deadline {
        return Err(ProbeError::timeout(stage));
    }
    let limit = (probe.deadline - now).min(REQUEST_TIMEOUT);
    match requests_field {
        RequestKind::LoginSubmit => {
            probe.requests.login_submit_posts = probe.requests.login_submit_posts.saturating_add(1)
        }
        RequestKind::LoginCheckin => {
            probe.requests.login_checkin_posts =
                probe.requests.login_checkin_posts.saturating_add(1)
        }
        RequestKind::ShellGet => {
            probe.requests.shell_gets = probe.requests.shell_gets.saturating_add(1)
        }
        RequestKind::CallbackPost => {
            probe.requests.callback_posts = probe.requests.callback_posts.saturating_add(1)
        }
    }
    let result = tokio::time::timeout(limit, async move {
        let mut response = request
            .send()
            .await
            .map_err(|_| ProbeError::request(stage, "request_failed"))?;
        let status = response.status().as_u16();
        let set_cookies = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| ProbeError::request(stage, "body_read_failed"))?
        {
            if body.len().saturating_add(chunk.len()) > body_limit {
                return Err(ProbeError::request(stage, "response_too_large"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(HttpResult {
            status,
            set_cookies,
            body,
        })
    })
    .await;
    match result {
        Ok(inner) => inner,
        Err(_) => Err(ProbeError::timeout(stage)),
    }
}

enum RequestKind {
    LoginSubmit,
    LoginCheckin,
    ShellGet,
    CallbackPost,
}

async fn login(probe: &mut Probe, password: &str) -> Result<(), ProbeError> {
    let pairs = login_pairs(&probe.base_url, &probe.user, password);
    let form = encode_login_form(&pairs);
    let request = probe
        .client
        .post(format!("{}{}", probe.base_url, LOGIN_SUBMIT_PATH))
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form);
    let response = http_request(
        probe,
        "login_submit",
        RequestKind::LoginSubmit,
        request,
        LOGIN_BODY_LIMIT,
    )
    .await?;
    if response.status != 200 {
        return Err(ProbeError::http_status(
            "login_submit",
            "unexpected_http_status",
            response.status,
        ));
    }
    let mut cookies = Cookies::default();
    cookies.absorb(&response.set_cookies);
    let text = std::str::from_utf8(&response.body)
        .map_err(|_| ProbeError::response("login_submit", "response_invalid"))?;
    let (code, message) = parse_result(text)
        .ok_or_else(|| ProbeError::response("login_submit", "response_invalid"))?;
    if code != 0 || message.len() < 16 {
        return Err(ProbeError::response("login_submit", "login_rejected"));
    }
    drop(response);

    let dvn = unix_millis();
    let login_url = format!("{}{}", probe.base_url, LOGIN_RESULT_PATH);
    let body = format!(
        "sign={}&loginUrl={}&systemType=1&__ajaxsign=1",
        percent_encode(&message),
        percent_encode(&login_url)
    );
    drop(message);
    let request = probe
        .client
        .post(format!("{}{}?dvn={}", probe.base_url, CHECKIN_PATH, dvn))
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body);
    let response = http_request(
        probe,
        "login_checkin",
        RequestKind::LoginCheckin,
        request,
        LOGIN_BODY_LIMIT,
    )
    .await?;
    if response.status != 200 {
        return Err(ProbeError::http_status(
            "login_checkin",
            "unexpected_http_status",
            response.status,
        ));
    }
    cookies.absorb(&response.set_cookies);
    let text = std::str::from_utf8(&response.body)
        .map_err(|_| ProbeError::response("login_checkin", "response_invalid"))?;
    let ok = text.contains("登录成功") || parse_result(text).is_some_and(|(code, _)| code == 0);
    if !ok {
        return Err(ProbeError::response("login_checkin", "login_not_confirmed"));
    }
    if cookies.is_empty() {
        return Err(ProbeError::response("login_checkin", "no_cookie"));
    }
    probe.cookie = cookies.header();
    Ok(())
}

async fn fetch_shell(probe: &mut Probe) -> Result<ListState, ProbeError> {
    let url = format!("{}{}?company={}", probe.base_url, LIST_PATH, CUSTOMER_ID);
    let request = probe
        .client
        .get(url)
        .header(COOKIE, &probe.cookie)
        .header(USER_AGENT, USER_AGENT_VALUE);
    let response = http_request(
        probe,
        "shell_get",
        RequestKind::ShellGet,
        request,
        SHELL_BODY_LIMIT,
    )
    .await?;
    if response.status != 200 {
        return Err(ProbeError::http_status(
            "shell_get",
            "unexpected_http_status",
            response.status,
        ));
    }
    let html = std::str::from_utf8(&response.body)
        .map_err(|_| ProbeError::response("shell_get", "response_invalid"))?;
    parse_address_list_state(html)
        .ok_or_else(|| ProbeError::response("shell_get", "page_state_invalid"))
}

async fn fetch_callback(probe: &mut Probe, state: &ListState) -> Result<Value, ProbeError> {
    let form = build_list_form(state);
    let payload = encode_form(&form);
    let url = format!(
        "{}{}?company={}&jax=zb",
        probe.base_url, LIST_PATH, CUSTOMER_ID
    );
    let request = probe
        .client
        .post(url)
        .header(COOKIE, &probe.cookie)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(USER_AGENT, USER_AGENT_VALUE)
        .body(payload);
    let response = http_request(
        probe,
        "callback_post",
        RequestKind::CallbackPost,
        request,
        CALLBACK_BODY_LIMIT,
    )
    .await?;
    if response.status != 200 {
        return Err(ProbeError::http_status(
            "callback_post",
            "unexpected_http_status",
            response.status,
        ));
    }
    serde_json::from_slice::<Value>(&response.body)
        .map_err(|_| ProbeError::response("callback_post", "response_not_json"))
}

// ---------- Login protocol (frozen copy of audited bridge behavior) ----------

fn login_pairs(base_url: &str, user: &str, password: &str) -> Vec<(&'static str, String)> {
    let login_url = format!("{}{}", base_url.replace(':', "%3A"), LOGIN_RESULT_PATH);
    vec![
        ("usname", escape(user)),
        ("password", password.to_string()),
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
        ("__syscurr_cmd_text", LOGIN_URL_VALUE.into()),
        ("__ajaxsign", "1".into()),
    ]
}

fn swap_pairs(input: &str) -> String {
    let mut chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i + 1 < chars.len() {
        chars.swap(i, i + 1);
        i += 2;
    }
    chars.into_iter().collect()
}

fn encode_value(value: &str, rng: &mut impl Rng) -> String {
    let base = STANDARD.encode(value.as_bytes());
    let swapped = swap_pairs(&base);
    let body = swapped
        .replacen("==", "mss2gdhb", 1)
        .replacen('=', "mssgdhb", 1);
    let prefix: String = (0..2)
        .map(|_| char::from(b'0' + rng.gen_range(0..10)))
        .collect();
    format!("{prefix}2TebEh4m6d7g9z{body}")
}

fn encode_pairs(pairs: &[(&str, String)]) -> String {
    let mut rng = rand::thread_rng();
    pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}\u{2}{}",
                encode_value(k, &mut rng),
                encode_value(v, &mut rng)
            )
        })
        .collect::<Vec<_>>()
        .join("\u{1}")
}

fn encode_login_form(pairs: &[(&str, String)]) -> String {
    let raw = encode_pairs(pairs);
    format!(
        "__zbservices_endata={}",
        utf8_percent_encode(&raw, NON_ALPHANUMERIC)
    )
}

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
    let mut rng = rand::thread_rng();
    (0..n)
        .map(|_| char::from(b'0' + rng.gen_range(0..10)))
        .collect()
}

fn percent_encode(input: &str) -> String {
    utf8_percent_encode(input, NON_ALPHANUMERIC).to_string()
}

fn parse_result(text: &str) -> Option<(i64, String)> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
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

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn encode_form(form: &[(String, String)]) -> String {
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

// ---------- Shell page parsing (frozen copy of audited shipping parser) ----------

fn parse_page_root(html: &str) -> Option<Value> {
    let index = html.find(PAGE_PARAMS_MARKER)?;
    let tail = &html[index + PAGE_PARAMS_MARKER.len()..];
    let root = serde_json::Deserializer::from_str(tail)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    root.is_object().then_some(root)
}

fn normalize_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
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

fn parse_address_list_state(html: &str) -> Option<ListState> {
    let root = parse_page_root(html)?;
    let listview = root.get("listview").and_then(Value::as_object);
    let list_view_id = listview
        .and_then(|lv| scalar_trim(lv.get("id")))
        .or_else(|| hidden_viewstate(html, None).map(|(id, _)| id))?;
    let hidden = hidden_viewstate(html, Some(&list_view_id)).map(|(_, value)| value);
    let model_viewstate = listview
        .and_then(|lv| scalar_trim(lv.get("viewstate")))
        .filter(|value| usable_view_state(value));
    let view_state = hidden.or(model_viewstate)?;
    Some(ListState {
        view_state,
        list_view_id,
    })
}

fn build_list_form(state: &ListState) -> Vec<(String, String)> {
    let page_info = json!({
        "selpos": 0,
        "isdbsize": true,
        "recordcount": 0,
        "pagesize": LIST_PAGE_SIZE,
        "pageindex": LIST_PAGE_INDEX,
        "pagecount": 1,
        "IsApplyFormuled": 1,
        "NullDataNeedFormuled": 0,
        "endpos": u64::from(LIST_PAGE_INDEX) * u64::from(LIST_PAGE_SIZE) - 1,
    });
    let page_info = serde_json::to_string(&page_info).unwrap_or_else(|_| "{}".to_string());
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

// ---------- Redacted structural inspection ----------

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn safe_key(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "<key>".to_string()
    } else {
        cleaned
    }
}

fn scalar_shape(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(_) => "bool".into(),
        Value::Number(number) => {
            if number.as_f64() == Some(0.0) {
                "number:zero".into()
            } else {
                "number".into()
            }
        }
        Value::String(text) => {
            if text.is_empty() {
                "string:empty".into()
            } else if text.trim().is_empty() {
                "string:blank".into()
            } else if text.trim() == "0" {
                "string:zero".into()
            } else {
                "string:nonempty".into()
            }
        }
        Value::Array(array) => {
            if array.is_empty() {
                "array:empty".into()
            } else {
                "array:nonempty".into()
            }
        }
        Value::Object(_) => "object".into(),
    }
}

fn __json_shape(value: &Value) -> String {
    match value {
        Value::Object(object) => {
            let mut fields = object
                .iter()
                .map(|(key, val)| {
                    let label = safe_key(key);
                    format!("{label}:{}", scalar_shape(val))
                })
                .collect::<Vec<_>>();
            fields.sort();
            format!("object{{{}}}", fields.join(","))
        }
        other => scalar_shape(other),
    }
}

fn cell_schema(value: &Value) -> String {
    match value {
        Value::String(text) => {
            if let Some(rest) = text.strip_prefix("__json:") {
                match serde_json::from_str::<Value>(rest) {
                    Ok(parsed) => format!("string:__json:{}", __json_shape(&parsed)),
                    Err(_) => "string:__json:unparsed".into(),
                }
            } else if text.is_empty() {
                "string:empty".into()
            } else if text.trim().is_empty() {
                "string:blank".into()
            } else if text.trim() == "0" {
                "string:zero".into()
            } else {
                "string:nonempty".into()
            }
        }
        Value::Number(number) => {
            if number.as_u64() == Some(0) {
                "number:zero".into()
            } else {
                "number".into()
            }
        }
        Value::Null => "null".into(),
        Value::Bool(_) => "bool".into(),
        Value::Array(_) => "array".into(),
        Value::Object(_) => "object".into(),
    }
}

fn safe_label(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "<empty>".to_string()
    } else {
        cleaned
    }
}

fn text_shape(value: Option<&Value>) -> Value {
    match value.and_then(Value::as_str) {
        Some(text) if !text.trim().is_empty() => json!({
            "present": true,
            "length": text.chars().count(),
        }),
        _ => json!({"present": false}),
    }
}

fn header_shape(header: &Value) -> (Value, bool) {
    let Some(object) = header.as_object() else {
        return (json!({"object": false}), false);
    };
    let dbname = object
        .get("dbname")
        .and_then(Value::as_str)
        .map(safe_label)
        .unwrap_or_else(|| "<missing>".to_string());
    let title = text_shape(object.get("title"));
    let mut field_types = BTreeMap::new();
    for (key, value) in object {
        field_types.insert(safe_key(key), json_type(value));
    }
    let valid = !dbname.is_empty() && dbname != "<missing>";
    (
        json!({
            "dbname": dbname,
            "title": title,
            "field_types": field_types,
        }),
        valid,
    )
}

fn header_candidate(header: &Value, needles: &[&str]) -> bool {
    let Some(object) = header.as_object() else {
        return false;
    };
    let dbname = object
        .get("dbname")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    let title = object
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    needles
        .iter()
        .any(|needle| dbname.contains(needle) || title.contains(needle))
}

fn inspect_callback(value: &Value) -> Result<RunOutcome, ProbeError> {
    let root = value
        .as_object()
        .ok_or_else(|| ProbeError::response("callback_post", "shape_invalid"))?;
    let mut top_types = BTreeMap::new();
    for (key, val) in root {
        top_types.insert(safe_key(key), json_type(val));
    }

    let headers = root
        .get("headers")
        .and_then(Value::as_array)
        .ok_or_else(|| ProbeError::response("callback_post", "shape_invalid"))?;
    let rows = root
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| ProbeError::response("callback_post", "shape_invalid"))?;
    let page = root
        .get("page")
        .and_then(Value::as_object)
        .ok_or_else(|| ProbeError::response("callback_post", "shape_invalid"))?;
    let page_u64 = |name: &str| -> Result<u64, ProbeError> {
        page.get(name)
            .and_then(Value::as_u64)
            .ok_or_else(|| ProbeError::response("callback_post", "shape_invalid"))
    };
    let recordcount = page_u64("recordcount")?;
    let pagesize = page_u64("pagesize")?;
    let pageindex = page_u64("pageindex")?;
    let pagecount = page_u64("pagecount")?;

    let mut page_key_types = BTreeMap::new();
    for (key, val) in page {
        page_key_types.insert(safe_key(key), json_type(val));
    }

    let mut anomalies: Vec<&'static str> = Vec::new();
    if headers.is_empty() {
        anomalies.push("empty_headers");
    }
    if pagecount != 1 {
        anomalies.push("multi_page_response");
    }
    if pageindex != LIST_PAGE_INDEX as u64 {
        anomalies.push("pageindex_echo_mismatch");
    }
    if pagesize == 0 || pagesize > u64::from(LIST_PAGE_SIZE) {
        anomalies.push("pagesize_out_of_range");
    }

    let mut headers_out = Vec::with_capacity(headers.len());
    let mut header_shapes_valid = true;
    let mut seen_dbnames = BTreeSet::new();
    let mut dbnames: Vec<String> = Vec::with_capacity(headers.len());
    let mut default_candidates = Vec::new();
    let mut customer_candidates = Vec::new();
    for (index, header) in headers.iter().enumerate() {
        let (shape, valid) = header_shape(header);
        if !valid {
            header_shapes_valid = false;
        }
        if let Some(dbname) = shape.get("dbname").and_then(Value::as_str) {
            if !seen_dbnames.insert(dbname.to_string()) {
                header_shapes_valid = false;
            }
            if !dbname.is_empty() && dbname != "<missing>" {
                dbnames.push(dbname.to_string());
            } else {
                dbnames.push(format!("<missing:{index}>"));
            }
        } else {
            dbnames.push(format!("<missing:{index}>"));
        }
        if header_candidate(header, &["default", "istel", "默认"]) {
            default_candidates.push(format!(
                "{}:{}",
                index,
                shape
                    .get("dbname")
                    .and_then(Value::as_str)
                    .unwrap_or("<missing>")
            ));
        }
        if header_candidate(
            header,
            &["company", "customer", "客户", "supplier", "供应商"],
        ) {
            customer_candidates.push(format!(
                "{}:{}",
                index,
                shape
                    .get("dbname")
                    .and_then(Value::as_str)
                    .unwrap_or("<missing>")
            ));
        }
        headers_out.push(shape);
    }
    if !header_shapes_valid {
        anomalies.push("header_shape_invalid");
    }

    let id_index = dbnames
        .iter()
        .position(|name| name == "id")
        .filter(|index| *index < headers.len());
    if id_index.is_none() {
        anomalies.push("missing_id_header");
    }

    let mut column_schema_counts: Vec<BTreeMap<String, usize>> =
        vec![BTreeMap::new(); headers.len()];
    let mut row_lengths: BTreeMap<String, usize> = BTreeMap::new();
    let mut first_row_shapes: Vec<Value> = Vec::new();
    let mut id_cell_types: BTreeSet<String> = BTreeSet::new();
    let mut id_empty_count = 0usize;
    let mut id_zero_count = 0usize;
    let mut id_nonzero_number_count = 0usize;
    let mut id_nonzero_text_numeric_count = 0usize;
    let mut id_other_count = 0usize;
    let mut id_seen: BTreeSet<String> = BTreeSet::new();
    let mut duplicate_id_count = 0usize;

    for (row_index, row) in rows.iter().enumerate() {
        let cells = row
            .as_array()
            .ok_or_else(|| ProbeError::response("callback_post", "shape_invalid"))?;
        *row_lengths.entry(cells.len().to_string()).or_default() += 1;
        if cells.len() != headers.len() && !anomalies.contains(&"row_column_count_mismatch") {
            anomalies.push("row_column_count_mismatch");
        }
        if row_index == 0 {
            for (index, header) in headers.iter().enumerate() {
                let dbname = header
                    .get("dbname")
                    .and_then(Value::as_str)
                    .map(safe_label)
                    .unwrap_or_else(|| "<missing>".to_string());
                let shape = cells
                    .get(index)
                    .map(cell_schema)
                    .unwrap_or_else(|| "<missing-cell>".to_string());
                first_row_shapes.push(json!({
                    "index": index,
                    "dbname": dbname,
                    "shape": shape,
                }));
            }
        }
        for (index, cell) in cells.iter().enumerate().take(headers.len()) {
            let schema = cell_schema(cell);
            *column_schema_counts[index]
                .entry(schema.clone())
                .or_default() += 1;
            if id_index == Some(index) {
                id_cell_types.insert(schema);
                match cell {
                    Value::Null => id_empty_count += 1,
                    Value::Number(number) => {
                        if number.as_u64() == Some(0) {
                            id_zero_count += 1;
                        } else {
                            id_nonzero_number_count += 1;
                        }
                        let key = number.to_string();
                        if !id_seen.insert(key) {
                            duplicate_id_count += 1;
                        }
                    }
                    Value::String(text) => {
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            id_empty_count += 1;
                        } else if trimmed == "0" {
                            id_zero_count += 1;
                        } else {
                            if trimmed.parse::<u64>().is_ok() {
                                id_nonzero_text_numeric_count += 1;
                            }
                            let key = trimmed.to_string();
                            if !id_seen.insert(key) {
                                duplicate_id_count += 1;
                            }
                        }
                    }
                    _ => id_other_count += 1,
                }
            }
        }
    }

    if recordcount != rows.len() as u64 {
        anomalies.push("recordcount_mismatch");
    }
    if duplicate_id_count > 0 {
        anomalies.push("duplicate_id");
    }
    if id_empty_count > 0 || id_zero_count > 0 {
        anomalies.push("blank_id_rows");
    }
    if id_index.is_some() && rows.is_empty() && recordcount == 0 {
        // Empty lists are valid; there are simply no primary-key cells to inspect.
    } else if id_index.is_none() {
        anomalies.push("id_column_unavailable");
    }
    if id_other_count > 0 {
        anomalies.push("id_cell_type_invalid");
    }
    if rows.len() > LIST_PAGE_SIZE as usize {
        anomalies.push("row_count_exceeds_page_size");
    }

    let mut column_schemas_out = Vec::new();
    for (index, counts) in column_schema_counts.into_iter().enumerate() {
        let dbname = dbnames
            .get(index)
            .cloned()
            .unwrap_or_else(|| format!("<missing:{index}>"));
        column_schemas_out.push(json!({
            "index": index,
            "dbname": dbname,
            "schema_counts": counts,
        }));
    }

    let id_column = match id_index {
        Some(index) => json!({
            "present": true,
            "index": index,
            "dbname": dbnames.get(index).cloned().unwrap_or_else(|| "id".into()),
            "cell_types": id_cell_types,
            "empty_count": id_empty_count,
            "zero_count": id_zero_count,
            "nonzero_number_count": id_nonzero_number_count,
            "nonzero_text_numeric_count": id_nonzero_text_numeric_count,
            "other_type_count": id_other_count,
            "duplicate_id_count": duplicate_id_count,
            "distinct_nonempty_id_count": id_seen.len(),
        }),
        None => json!({
            "present": false,
            "cell_types": id_cell_types,
            "empty_count": id_empty_count,
            "zero_count": id_zero_count,
            "nonzero_number_count": id_nonzero_number_count,
            "nonzero_text_numeric_count": id_nonzero_text_numeric_count,
            "other_type_count": id_other_count,
            "duplicate_id_count": duplicate_id_count,
            "distinct_nonempty_id_count": id_seen.len(),
        }),
    };

    let structure = json!({
        "top_level_key_types": top_types,
        "page": {
            "key_types": page_key_types,
            "recordcount": recordcount,
            "pagesize": pagesize,
            "pageindex": pageindex,
            "pagecount": pagecount,
        },
        "headers": headers_out,
        "header_count": headers.len(),
        "row_count": rows.len(),
        "row_lengths": row_lengths,
        "row_cell_schemas": column_schemas_out,
        "first_row_shapes": first_row_shapes,
        "id_column": id_column,
        "default_candidate_columns": default_candidates,
        "customer_supplier_candidate_columns": customer_candidates,
    });

    let (result, exit_code) = if !anomalies.is_empty() {
        ("anomaly", 3)
    } else if rows.is_empty() {
        ("empty", 2)
    } else {
        ("ok", 0)
    };

    Ok(RunOutcome {
        structure,
        result,
        anomalies,
        exit_code,
    })
}
