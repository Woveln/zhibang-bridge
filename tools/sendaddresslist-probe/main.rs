//! One-shot, read-only probe for the Zhibang customer shipping-address list callback.
//!
//! Frozen scope (do not generalize):
//! - target customer id is fixed to 5890 (never emitted in output);
//! - exactly one Web login sequence (2 POSTs), one shell GET, one callback POST;
//! - strict two-step authentication verification (fails closed on rejection,
//!   ambiguity, malformed structure, or missing step-2 session cookie);
//! - no redirect following, no retries, no automatic re-login, no pagination;
//! - stops on any anomaly or empty result;
//! - outputs only a fixed-whitelist redacted structural report (never customer id,
//!   dynamic keys/values, row values, credentials, cookies, raw pages, or raw
//!   server error bodies);
//! - reads only ZB_BASE_URL, ZB_WEB_USER, and ZB_WEB_PASSWORD_FILE (readable
//!   regular file only);
//! - does not listen, does not persist files, and does not read the full env or
//!   any save/api identity.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Read;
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
const EXPECTED_LIST_VIEW_ID: &str = "MainList";
const EXPECTED_LIST_KEYFIELD: &str = "id";
const EXPECTED_CHECKIN_MESSAGE: &str = "SYSA端登录成功";
const SESSION_COOKIE_NAME: &str = "ZBCCSN";
const LIST_PAGE_SIZE: u32 = 500;
const LIST_PAGE_INDEX: u32 = 1;

const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const PASSWORD_FILE_MAX_BYTES: u64 = 4096;
const LOGIN_BODY_LIMIT: usize = 64 * 1024;
const SHELL_BODY_LIMIT: usize = 2 * 1024 * 1024;
const CALLBACK_BODY_LIMIT: usize = 4 * 1024 * 1024;
const USER_AGENT_VALUE: &str = "zhibang-bridge/0.1";

const LOGIN_URL_VALUE: &str = "%u767B%20%20%u5F55";

const KNOWN_TOP_LEVEL_KEYS: [&str; 3] = ["headers", "page", "rows"];
const KNOWN_PAGE_KEYS: [&str; 8] = [
    "recordcount",
    "pagesize",
    "pageindex",
    "pagecount",
    "selpos",
    "isdb",
    "isdbsize",
    "endpos",
];
const REQUIRED_HEADER_DBNAMES: [&str; 7] = [
    "id",
    "receiver",
    "mobile",
    "phone",
    "AllAddress",
    "zip",
    "DeliveryRemark",
];
const KNOWN_HEADER_ATTR_KEYS: [&str; 7] = [
    "dbname", "title", "type", "hidden", "display", "cansave", "width",
];

#[derive(Clone, Copy, Debug, Default)]
struct Requests {
    login_submit_posts: u8,
    login_checkin_posts: u8,
    shell_gets: u8,
    callback_posts: u8,
}

#[derive(Debug, PartialEq, Eq)]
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
    cookies: Cookies,
    deadline: Instant,
    requests: Requests,
}

#[derive(Debug)]
struct HttpResult {
    status: u16,
    set_cookies: Vec<String>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct CookieValue {
    value: String,
    expires_at: Option<SystemTime>,
}

#[derive(Clone, Default)]
struct Cookies {
    jar: BTreeMap<String, CookieValue>,
}

impl Cookies {
    fn absorb(&mut self, set_cookies: &[String]) -> Result<(), ()> {
        for text in set_cookies {
            let (name, value, expires_at) = parse_set_cookie(text)?;
            let existing = self
                .jar
                .keys()
                .find(|k| k.eq_ignore_ascii_case(&name))
                .cloned();
            if let Some(key) = existing {
                self.jar.remove(&key);
            }
            if !value.is_empty() && expires_at.is_none_or(|when| when > SystemTime::now()) {
                self.jar.insert(name, CookieValue { value, expires_at });
            }
        }
        Ok(())
    }

    fn remove_expired(&mut self) {
        let now = SystemTime::now();
        self.jar
            .retain(|_, cookie| cookie.expires_at.is_none_or(|when| when > now));
    }

    fn has_nonempty_ci(&mut self, target: &str) -> bool {
        self.remove_expired();
        self.jar.iter().any(|(name, cookie)| {
            name.eq_ignore_ascii_case(target) && !cookie.value.trim().is_empty()
        })
    }

    fn valid_header(&mut self, target: &str) -> Result<String, ()> {
        if !self.has_nonempty_ci(target) {
            return Err(());
        }
        Ok(self.header())
    }

    fn header(&self) -> String {
        self.jar
            .iter()
            .map(|(k, cookie)| format!("{k}={}", cookie.value))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

#[derive(Debug, PartialEq, Eq)]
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
            "{{\"tool\":\"{TOOL}\",\"version\":\"{VERSION}\",\"result\":\"error\",\"error\":{{\"stage\":\"output\",\"code\":\"serialize_failed\"}}}}"
        ),
    };
    println!("{rendered}");
    ExitCode::from(code)
}

fn base_report(requests: &Requests, result: &str) -> Value {
    json!({
        "tool": TOOL,
        "version": VERSION,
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
    let deadline = Instant::now() + TOTAL_TIMEOUT;
    if std::env::args_os().len() != 1 {
        let err = ProbeError::config("unexpected_args");
        return error_report(Requests::default(), err);
    }

    let cfg = match load_config(deadline) {
        Ok(cfg) => cfg,
        Err(err) => return error_report(Requests::default(), err),
    };
    if Instant::now() >= deadline {
        return error_report(Requests::default(), ProbeError::timeout("config"));
    }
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
        cookies: Cookies::default(),
        deadline,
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

fn load_config(deadline: Instant) -> Result<Config, ProbeError> {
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
    if Instant::now() >= deadline {
        return Err(ProbeError::timeout("config"));
    }
    let password = read_password_file(&password_path)?;
    if Instant::now() >= deadline {
        return Err(ProbeError::timeout("config"));
    }

    Ok(Config {
        base_url,
        user,
        password,
    })
}

fn open_regular_readonly(path: &str) -> Result<std::fs::File, ProbeError> {
    // stat(2) does not block on FIFOs without a writer.
    let stat_meta =
        std::fs::metadata(path).map_err(|_| ProbeError::config("password_file_unreadable"))?;
    if !stat_meta.file_type().is_file() {
        return Err(ProbeError::config("password_file_not_regular"));
    }
    if stat_meta.len() > PASSWORD_FILE_MAX_BYTES {
        return Err(ProbeError::config("password_file_too_large"));
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "aarch64",
                target_arch = "riscv64"
            )
        ))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(target_os = "macos")]
        const O_NONBLOCK: i32 = 0x4;
        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(
                    target_arch = "x86_64",
                    target_arch = "x86",
                    target_arch = "aarch64",
                    target_arch = "riscv64"
                )
            )
        ))]
        options.custom_flags(O_NONBLOCK);
    }

    let file = options
        .open(path)
        .map_err(|_| ProbeError::config("password_file_unreadable"))?;
    // Re-check opened descriptor with fstat(2) to avoid TOCTOU replacement with FIFO/device.
    let fmeta = file
        .metadata()
        .map_err(|_| ProbeError::config("password_file_unreadable"))?;
    if !fmeta.file_type().is_file() {
        return Err(ProbeError::config("password_file_not_regular"));
    }
    if fmeta.len() > PASSWORD_FILE_MAX_BYTES {
        return Err(ProbeError::config("password_file_too_large"));
    }
    Ok(file)
}

fn read_password_file(path: &str) -> Result<String, ProbeError> {
    let file = open_regular_readonly(path)?;
    let mut bytes = Vec::new();
    file.take(PASSWORD_FILE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ProbeError::config("password_file_unreadable"))?;
    if bytes.len() as u64 > PASSWORD_FILE_MAX_BYTES {
        return Err(ProbeError::config("password_file_too_large"));
    }
    let text =
        String::from_utf8(bytes).map_err(|_| ProbeError::config("password_file_unreadable"))?;
    let password = text.trim().to_string();
    if password.is_empty() {
        return Err(ProbeError::config("password_empty"));
    }
    Ok(password)
}

async fn run_probe(probe: &mut Probe, password: &str) -> Result<RunOutcome, ProbeError> {
    login(probe, password).await?;
    let state = fetch_shell(probe).await?;
    let callback = fetch_callback(probe, &state).await?;
    if Instant::now() >= probe.deadline {
        return Err(ProbeError::timeout("callback_post"));
    }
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
    let mut step1_cookies = Cookies::default();
    step1_cookies
        .absorb(&response.set_cookies)
        .map_err(|_| ProbeError::response("login_submit", "cookie_invalid"))?;
    let text = std::str::from_utf8(&response.body)
        .map_err(|_| ProbeError::response("login_submit", "response_invalid"))?;
    let (code, sign) = parse_auth_response(text)
        .ok_or_else(|| ProbeError::response("login_submit", "response_invalid"))?;
    if code != 0 {
        return Err(ProbeError::response("login_submit", "login_rejected"));
    }
    if !is_valid_sign(&sign) {
        return Err(ProbeError::response("login_submit", "sign_invalid"));
    }
    drop(response);

    let dvn = unix_millis();
    let login_url = format!("{}{}", probe.base_url, LOGIN_RESULT_PATH);
    let body = format!(
        "sign={}&loginUrl={}&systemType=1&__ajaxsign=1",
        percent_encode(&sign),
        percent_encode(&login_url)
    );
    drop(sign);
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
    let text = std::str::from_utf8(&response.body)
        .map_err(|_| ProbeError::response("login_checkin", "response_invalid"))?;
    let (code, message) = parse_auth_response(text)
        .ok_or_else(|| ProbeError::response("login_checkin", "response_invalid"))?;
    if code != 0 || message != EXPECTED_CHECKIN_MESSAGE {
        return Err(ProbeError::response("login_checkin", "login_not_confirmed"));
    }

    // Step 2 must establish the authenticated session cookie on its own;
    // any cookie set during step 1 alone cannot satisfy this check.
    let mut step2_cookies = Cookies::default();
    step2_cookies
        .absorb(&response.set_cookies)
        .map_err(|_| ProbeError::response("login_checkin", "cookie_invalid"))?;
    if !step2_cookies.has_nonempty_ci(SESSION_COOKIE_NAME) {
        return Err(ProbeError::response("login_checkin", "no_session_cookie"));
    }

    let mut merged = step1_cookies;
    merged
        .absorb(&response.set_cookies)
        .map_err(|_| ProbeError::response("login_checkin", "cookie_invalid"))?;
    if !merged.has_nonempty_ci(SESSION_COOKIE_NAME) {
        return Err(ProbeError::response("login_checkin", "no_session_cookie"));
    }
    probe.cookies = merged;
    Ok(())
}

async fn fetch_shell(probe: &mut Probe) -> Result<ListState, ProbeError> {
    let cookie = probe
        .cookies
        .valid_header(SESSION_COOKIE_NAME)
        .map_err(|_| ProbeError::response("shell_get", "session_invalid"))?;
    let url = format!("{}{}?company={}", probe.base_url, LIST_PATH, CUSTOMER_ID);
    let request = probe
        .client
        .get(url)
        .header(COOKIE, cookie)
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
    probe
        .cookies
        .absorb(&response.set_cookies)
        .map_err(|_| ProbeError::response("shell_get", "cookie_invalid"))?;
    if !probe.cookies.has_nonempty_ci(SESSION_COOKIE_NAME) {
        return Err(ProbeError::response("shell_get", "session_invalid"));
    }
    let html = std::str::from_utf8(&response.body)
        .map_err(|_| ProbeError::response("shell_get", "response_invalid"))?;
    parse_address_list_state(html)
        .ok_or_else(|| ProbeError::response("shell_get", "page_state_invalid"))
}

async fn fetch_callback(probe: &mut Probe, state: &ListState) -> Result<Value, ProbeError> {
    let cookie = probe
        .cookies
        .valid_header(SESSION_COOKIE_NAME)
        .map_err(|_| ProbeError::response("callback_post", "session_invalid"))?;
    let form = build_list_form(state);
    let payload = encode_form(&form);
    let url = format!(
        "{}{}?company={}&jax=zb",
        probe.base_url, LIST_PATH, CUSTOMER_ID
    );
    let request = probe
        .client
        .post(url)
        .header(COOKIE, cookie)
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
    probe
        .cookies
        .absorb(&response.set_cookies)
        .map_err(|_| ProbeError::response("callback_post", "cookie_invalid"))?;
    if !probe.cookies.has_nonempty_ci(SESSION_COOKIE_NAME) {
        return Err(ProbeError::response("callback_post", "session_invalid"));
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

fn parse_set_cookie(text: &str) -> Result<(String, String, Option<SystemTime>), ()> {
    let mut parts = text.split(';');
    let pair = parts.next().ok_or(())?.trim();
    let (raw_name, raw_value) = pair.split_once('=').ok_or(())?;
    let name = raw_name.trim();
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(());
    }
    let value = parse_cookie_value(raw_value.trim())?;
    let mut max_age = None;
    let mut expires = None;
    for attribute in parts {
        let attribute = attribute.trim();
        if attribute.is_empty() {
            continue;
        }
        let Some((raw_key, raw_value)) = attribute.split_once('=') else {
            if attribute.eq_ignore_ascii_case("max-age")
                || attribute.eq_ignore_ascii_case("expires")
            {
                return Err(());
            }
            continue;
        };
        let key = raw_key.trim();
        let value = raw_value.trim();
        if key.eq_ignore_ascii_case("max-age") {
            let seconds = value.parse::<i64>().map_err(|_| ())?;
            max_age = Some(if seconds <= 0 {
                UNIX_EPOCH
            } else {
                SystemTime::now()
                    .checked_add(Duration::from_secs(seconds as u64))
                    .ok_or(())?
            });
        } else if key.eq_ignore_ascii_case("expires") {
            expires = Some(parse_http_date(value).ok_or(())?);
        }
    }
    Ok((name.to_string(), value, max_age.or(expires)))
}

fn parse_cookie_value(raw: &str) -> Result<String, ()> {
    if raw.starts_with('"') {
        if !raw.ends_with('"') || raw.len() < 2 {
            return Err(());
        }
        let inner = &raw[1..raw.len() - 1];
        if inner.trim().is_empty()
            || inner.contains('"')
            || inner.contains(';')
            || inner.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
        {
            return Err(());
        }
        return Ok(inner.to_string());
    }
    if raw.contains('"') || raw.contains(';') || raw.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(());
    }
    Ok(raw.to_string())
}

fn parse_http_date(value: &str) -> Option<SystemTime> {
    let fields: Vec<&str> = value.split_whitespace().collect();
    if fields.len() != 6 || fields[5] != "GMT" || !fields[0].ends_with(',') {
        return None;
    }
    let day = fields[1].parse::<u32>().ok()?;
    let month = match fields[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = fields[3].parse::<i32>().ok()?;
    let time: Vec<u32> = fields[4]
        .split(':')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    if time.len() != 3 || day == 0 || time[0] > 23 || time[1] > 59 || time[2] > 59 {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > max_day {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    if days < 0 && year < 1970 {
        return None;
    }
    let seconds = (days as u64)
        .checked_mul(86_400)?
        .checked_add(u64::from(time[0]) * 3_600 + u64::from(time[1]) * 60 + u64::from(time[2]))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

// Howard Hinnant's civil-date conversion, with an explicit day-range check.
fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || year < 1601 {
        return None;
    }
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let month_i = i64::from(month);
    let day_i = i64::from(day);
    let doy = (153 * (month_i + if month_i > 2 { -3 } else { 9 }) + 2) / 5 + day_i - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days)
}

/// Strictly parses a complete Zhibang auth object in either of the two known
/// complete formats:
/// - strict JSON object: `{"result": 0, "message": "..."}`
/// - complete unquoted-key object literal: `{result: 0, message: "..."}`
///
/// Rejects truncated strings/braces, trailing data, duplicate keys, unknown
/// extra fields, non-integer `result`, and non-string `message`.
fn parse_auth_response(text: &str) -> Option<(i64, String)> {
    let mut rest = text.trim();
    rest = rest.strip_prefix('{')?;

    let mut result_code: Option<i64> = None;
    let mut message: Option<String> = None;

    for pair_index in 0..2 {
        rest = rest.trim_start();
        let (key, after_key) = parse_auth_key(rest)?;
        rest = after_key.trim_start().strip_prefix(':')?.trim_start();
        match key {
            "result" => {
                if result_code.is_some() {
                    return None;
                }
                let (code, after_num) = parse_strict_i64(rest)?;
                result_code = Some(code);
                rest = after_num;
            }
            "message" => {
                if message.is_some() {
                    return None;
                }
                let (msg, after_str) = parse_json_string_prefix(rest)?;
                message = Some(msg);
                rest = after_str;
            }
            _ => return None,
        }
        rest = rest.trim_start();
        if pair_index == 0 {
            rest = rest.strip_prefix(',')?;
        } else {
            rest = rest.strip_prefix('}')?;
        }
    }

    if !rest.trim().is_empty() {
        return None;
    }

    Some((result_code?, message?))
}

fn parse_auth_key(input: &str) -> Option<(&'static str, &str)> {
    if let Some(after_quote) = input.strip_prefix('"') {
        if let Some(rest) = after_quote.strip_prefix("result\"") {
            return Some(("result", rest));
        }
        if let Some(rest) = after_quote.strip_prefix("message\"") {
            return Some(("message", rest));
        }
        return None;
    }
    for key in ["result", "message"] {
        if let Some(rest) = input.strip_prefix(key) {
            if rest.starts_with(':') || rest.starts_with(char::is_whitespace) {
                return Some((key, rest));
            }
        }
    }
    None
}

fn parse_strict_i64(input: &str) -> Option<(i64, &str)> {
    let bytes = input.as_bytes();
    let mut pos = 0;
    if bytes.first() == Some(&b'-') {
        pos += 1;
    }
    let digits_start = pos;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos == digits_start {
        return None;
    }
    // Reject leading zeros like 00 or -01, floats like 0.0, exponents like 1e2, etc.
    let digits = &input[digits_start..pos];
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    let next = bytes.get(pos).copied();
    if let Some(b) = next {
        if !matches!(b, b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n') {
            return None;
        }
    }
    let code = input[..pos].parse::<i64>().ok()?;
    Some((code, &input[pos..]))
}

fn parse_json_string_prefix(input: &str) -> Option<(String, &str)> {
    if !input.starts_with('"') {
        return None;
    }
    let bytes = input.as_bytes();
    let mut pos = 1;
    let mut escaped = false;
    while pos < bytes.len() {
        let b = bytes[pos];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            let literal = &input[..=pos];
            let parsed = serde_json::from_str::<String>(literal).ok()?;
            return Some((parsed, &input[pos + 1..]));
        } else if b < 0x20 {
            return None;
        }
        pos += 1;
    }
    None
}

fn is_valid_sign(sign: &str) -> bool {
    (16..=256).contains(&sign.len())
        && sign
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'='))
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

// ---------- Shell page parsing (strict MainList identity) ----------

fn parse_page_root(html: &str) -> Option<Value> {
    let index = html.find(PAGE_PARAMS_MARKER)?;
    let tail = &html[index + PAGE_PARAMS_MARKER.len()..];
    let root = serde_json::Deserializer::from_str(tail)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    root.is_object().then_some(root)
}

fn strict_string_trim(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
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

fn hidden_viewstate(html: &str, expected_id: &str) -> Option<String> {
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
        if list_id != expected_id {
            continue;
        }
        let Some(value) = attr_value(tag, "value") else {
            continue;
        };
        if usable_view_state(&value) {
            return Some(value.trim().to_string());
        }
    }
    None
}

fn parse_address_list_state(html: &str) -> Option<ListState> {
    let root = parse_page_root(html)?;
    let listview = root.get("listview").and_then(Value::as_object)?;
    let list_view_id = strict_string_trim(listview.get("id"))?;
    let keyfield = strict_string_trim(listview.get("keyfield"))?;
    if list_view_id != EXPECTED_LIST_VIEW_ID || keyfield != EXPECTED_LIST_KEYFIELD {
        return None;
    }
    let hidden = hidden_viewstate(html, EXPECTED_LIST_VIEW_ID);
    let model_viewstate =
        strict_string_trim(listview.get("viewstate")).filter(|value| usable_view_state(value));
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

// ---------- Fixed-whitelist redacted structural inspection ----------

#[derive(Default)]
struct TypeCounts {
    null: usize,
    bool_count: usize,
    number: usize,
    string: usize,
    array: usize,
    object: usize,
}

impl TypeCounts {
    fn record(&mut self, value: &Value) {
        match value {
            Value::Null => self.null += 1,
            Value::Bool(_) => self.bool_count += 1,
            Value::Number(_) => self.number += 1,
            Value::String(_) => self.string += 1,
            Value::Array(_) => self.array += 1,
            Value::Object(_) => self.object += 1,
        }
    }

    fn total(&self) -> usize {
        self.null + self.bool_count + self.number + self.string + self.array + self.object
    }

    fn to_json(&self) -> Value {
        json!({
            "null": self.null,
            "bool": self.bool_count,
            "number": self.number,
            "string": self.string,
            "array": self.array,
            "object": self.object,
        })
    }
}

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

fn cell_schema(value: &Value) -> &'static str {
    match value {
        Value::String(text) => {
            if let Some(rest) = text.strip_prefix("__json:") {
                match serde_json::from_str::<Value>(rest) {
                    Ok(Value::Object(map))
                        if map.len() == 2
                            && map.contains_key("fieldvalue")
                            && map.contains_key("links") =>
                    {
                        "string_json_linkbox"
                    }
                    Ok(Value::Object(_)) => "string_json_object",
                    Ok(_) => "string_json_other",
                    Err(_) => "string_json_invalid",
                }
            } else if text.is_empty() {
                "string_empty"
            } else if text.trim().is_empty() {
                "string_blank"
            } else if text.trim() == "0" {
                "string_zero"
            } else {
                "string_nonempty"
            }
        }
        Value::Number(number) => {
            if number.as_u64() == Some(0) {
                "number_zero"
            } else if number.as_i64().is_some() || number.as_u64().is_some() {
                "number_int"
            } else {
                "number_float"
            }
        }
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn fixed_cell_shape_counts(counts: &BTreeMap<&'static str, usize>) -> Value {
    let count = |name: &'static str| counts.get(name).copied().unwrap_or(0);
    json!({
        "null": count("null"),
        "bool": count("bool"),
        "number_int": count("number_int"),
        "number_float": count("number_float"),
        "number_zero": count("number_zero"),
        "string_empty": count("string_empty"),
        "string_blank": count("string_blank"),
        "string_zero": count("string_zero"),
        "string_nonempty": count("string_nonempty"),
        "string_json_linkbox": count("string_json_linkbox"),
        "string_json_object": count("string_json_object"),
        "string_json_other": count("string_json_other"),
        "string_json_invalid": count("string_json_invalid"),
        "array": count("array"),
        "object": count("object"),
    })
}

fn whitelist_dbname(raw: &str) -> Option<&'static str> {
    REQUIRED_HEADER_DBNAMES
        .iter()
        .copied()
        .find(|&known| known == raw)
}

fn header_matches_needles(
    raw_dbname: Option<&str>,
    raw_title: Option<&str>,
    needles: &[&str],
) -> bool {
    let dbname = raw_dbname.unwrap_or_default().to_lowercase();
    let title = raw_title.unwrap_or_default().to_lowercase();
    needles
        .iter()
        .any(|needle| dbname.contains(needle) || title.contains(needle))
}

struct HeaderInspection {
    output: Value,
    raw_dbname: Option<String>,
    redacted_dbname: &'static str,
    shape_valid: bool,
    unknown_dbname: bool,
    default_candidate: bool,
    customer_candidate: bool,
}

fn inspect_header(header: &Value, index: usize) -> HeaderInspection {
    let Some(object) = header.as_object() else {
        return HeaderInspection {
            output: json!({
                "index": index,
                "is_object": false,
                "dbname": "<missing>",
                "title_present": false,
                "title_length": 0,
                "attr_count": 0,
                "unknown_attr_count": 0,
                "unknown_attr_type_counts": TypeCounts::default().to_json(),
            }),
            raw_dbname: None,
            redacted_dbname: "<missing>",
            shape_valid: false,
            unknown_dbname: false,
            default_candidate: false,
            customer_candidate: false,
        };
    };

    let mut shape_valid = true;
    let mut unknown_dbname = false;
    let mut raw_dbname: Option<String> = None;
    let redacted_dbname = match object.get("dbname") {
        Some(Value::String(raw)) => {
            if raw.is_empty() || raw.trim().is_empty() {
                shape_valid = false;
                "<empty>"
            } else if raw != raw.trim() {
                shape_valid = false;
                unknown_dbname = true;
                "<unknown>"
            } else {
                raw_dbname = Some(raw.clone());
                match whitelist_dbname(raw) {
                    Some(known) => known,
                    None => {
                        unknown_dbname = true;
                        "<unknown>"
                    }
                }
            }
        }
        _ => {
            shape_valid = false;
            "<missing>"
        }
    };

    let (raw_title, title_present, title_length) = match object.get("title") {
        None | Some(Value::Null) => (None, false, 0),
        Some(Value::String(text)) => (
            Some(text.as_str()),
            !text.trim().is_empty(),
            text.chars().count(),
        ),
        Some(_) => {
            shape_valid = false;
            (None, false, 0)
        }
    };

    let mut unknown_attrs = TypeCounts::default();
    for (key, value) in object {
        if !KNOWN_HEADER_ATTR_KEYS.contains(&key.as_str()) {
            unknown_attrs.record(value);
        }
    }

    let default_candidate = header_matches_needles(
        raw_dbname.as_deref(),
        raw_title,
        &["default", "istel", "默认"],
    );
    let customer_candidate = header_matches_needles(
        raw_dbname.as_deref(),
        raw_title,
        &["company", "customer", "客户", "supplier", "供应商"],
    );

    HeaderInspection {
        output: json!({
            "index": index,
            "is_object": true,
            "dbname": redacted_dbname,
            "title_present": title_present,
            "title_length": title_length,
            "attr_count": object.len(),
            "unknown_attr_count": unknown_attrs.total(),
            "unknown_attr_type_counts": unknown_attrs.to_json(),
        }),
        raw_dbname,
        redacted_dbname,
        shape_valid,
        unknown_dbname,
        default_candidate,
        customer_candidate,
    }
}

fn push_anomaly(anomalies: &mut Vec<&'static str>, code: &'static str) {
    if !anomalies.contains(&code) {
        anomalies.push(code);
    }
}

fn inspect_callback(value: &Value) -> Result<RunOutcome, ProbeError> {
    let root = value
        .as_object()
        .ok_or_else(|| ProbeError::response("callback_post", "shape_invalid"))?;

    let mut top_unknown = TypeCounts::default();
    for (key, val) in root {
        if !KNOWN_TOP_LEVEL_KEYS.contains(&key.as_str()) {
            top_unknown.record(val);
        }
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

    let mut page_unknown = TypeCounts::default();
    for (key, val) in page {
        if !KNOWN_PAGE_KEYS.contains(&key.as_str()) {
            page_unknown.record(val);
        }
    }

    let mut anomalies: Vec<&'static str> = Vec::new();
    if headers.is_empty() {
        push_anomaly(&mut anomalies, "empty_headers");
    }
    if pageindex != u64::from(LIST_PAGE_INDEX) {
        push_anomaly(&mut anomalies, "pageindex_echo_mismatch");
    }
    if pagesize == 0 || pagesize > u64::from(LIST_PAGE_SIZE) {
        push_anomaly(&mut anomalies, "pagesize_out_of_range");
    }
    if rows.is_empty() && recordcount == 0 {
        if pagecount > 1 {
            push_anomaly(&mut anomalies, "multi_page_response");
        }
    } else if pagecount == 0 {
        push_anomaly(&mut anomalies, "pagecount_invalid");
    } else if pagecount > 1 {
        push_anomaly(&mut anomalies, "multi_page_response");
    }
    if (rows.len() as u64) > pagesize {
        push_anomaly(&mut anomalies, "row_count_exceeds_pagesize");
    }
    if rows.len() > LIST_PAGE_SIZE as usize {
        push_anomaly(&mut anomalies, "row_count_exceeds_requested_page_size");
    }
    if pagecount <= 1 && recordcount > pagesize {
        push_anomaly(&mut anomalies, "recordcount_exceeds_pagesize");
    }

    let mut headers_out = Vec::with_capacity(headers.len());
    let mut redacted_dbnames: Vec<&'static str> = Vec::with_capacity(headers.len());
    let mut seen_raw_dbnames: BTreeSet<String> = BTreeSet::new();
    let mut id_indices: Vec<usize> = Vec::new();
    let mut default_candidate_count = 0usize;
    let mut customer_candidate_count = 0usize;

    for (index, header) in headers.iter().enumerate() {
        let inspected = inspect_header(header, index);
        if !inspected.shape_valid {
            push_anomaly(&mut anomalies, "header_shape_invalid");
        }
        if inspected.unknown_dbname {
            push_anomaly(&mut anomalies, "unknown_header_dbname");
        }
        if inspected.default_candidate {
            default_candidate_count += 1;
        }
        if inspected.customer_candidate {
            customer_candidate_count += 1;
        }
        if let Some(raw_name) = inspected.raw_dbname {
            if raw_name == "id" {
                id_indices.push(index);
            }
            if !seen_raw_dbnames.insert(raw_name) {
                push_anomaly(&mut anomalies, "duplicate_header_dbname");
            }
        }
        redacted_dbnames.push(inspected.redacted_dbname);
        headers_out.push(inspected.output);
    }

    for &required in &REQUIRED_HEADER_DBNAMES {
        if !seen_raw_dbnames.contains(required) {
            if required == "id" {
                push_anomaly(&mut anomalies, "missing_id_header");
            } else {
                push_anomaly(&mut anomalies, "missing_required_header");
            }
        }
    }

    let id_index = if id_indices.len() == 1 {
        Some(id_indices[0])
    } else {
        None
    };

    let mut column_schema_counts: Vec<BTreeMap<&'static str, usize>> =
        vec![BTreeMap::new(); headers.len()];
    let mut row_length_expected_count = 0usize;
    let mut row_length_other_count = 0usize;
    let mut id_empty_count = 0usize;
    let mut id_zero_count = 0usize;
    let mut id_nonzero_number_count = 0usize;
    let mut id_nonzero_text_numeric_count = 0usize;
    let mut id_other_count = 0usize;
    let mut id_seen: BTreeSet<u64> = BTreeSet::new();
    let mut duplicate_id_count = 0usize;

    for row in rows {
        let cells = row
            .as_array()
            .ok_or_else(|| ProbeError::response("callback_post", "shape_invalid"))?;
        if cells.len() == headers.len() {
            row_length_expected_count += 1;
        } else {
            row_length_other_count += 1;
            push_anomaly(&mut anomalies, "row_column_count_mismatch");
        }
        for (index, cell) in cells.iter().enumerate().take(headers.len()) {
            let schema = cell_schema(cell);
            *column_schema_counts[index].entry(schema).or_default() += 1;
            if id_index == Some(index) {
                match cell {
                    Value::Null => id_empty_count += 1,
                    Value::Number(number) => match number.as_u64() {
                        Some(0) => id_zero_count += 1,
                        Some(positive) => {
                            id_nonzero_number_count += 1;
                            if !id_seen.insert(positive) {
                                duplicate_id_count += 1;
                            }
                        }
                        None => id_other_count += 1,
                    },
                    Value::String(text) => {
                        if text.trim().is_empty() {
                            id_empty_count += 1;
                        } else if text == "0" {
                            id_zero_count += 1;
                        } else if text == text.trim()
                            && !text.starts_with('0')
                            && text.bytes().all(|b| b.is_ascii_digit())
                        {
                            match text.parse::<u64>() {
                                Ok(positive) if positive > 0 => {
                                    id_nonzero_text_numeric_count += 1;
                                    if !id_seen.insert(positive) {
                                        duplicate_id_count += 1;
                                    }
                                }
                                _ => id_other_count += 1,
                            }
                        } else {
                            id_other_count += 1;
                        }
                    }
                    _ => id_other_count += 1,
                }
            }
        }
    }

    if recordcount != rows.len() as u64 {
        push_anomaly(&mut anomalies, "recordcount_mismatch");
    }
    if duplicate_id_count > 0 {
        push_anomaly(&mut anomalies, "duplicate_id");
    }
    if id_empty_count > 0 || id_zero_count > 0 {
        push_anomaly(&mut anomalies, "blank_id_rows");
    }
    if id_index.is_none() {
        push_anomaly(&mut anomalies, "id_column_unavailable");
    }
    if id_other_count > 0 {
        push_anomaly(&mut anomalies, "id_cell_type_invalid");
    }

    let mut column_schemas_out = Vec::with_capacity(headers.len());
    for (index, counts) in column_schema_counts.into_iter().enumerate() {
        column_schemas_out.push(json!({
            "index": index,
            "dbname": redacted_dbnames[index],
            "shape_counts": fixed_cell_shape_counts(&counts),
        }));
    }

    let id_column = match id_index {
        Some(index) => json!({
            "present": true,
            "index": index,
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
        "top_level": {
            "key_count": root.len(),
            "known_keys": {
                "headers": json_type(root.get("headers").unwrap_or(&Value::Null)),
                "page": json_type(root.get("page").unwrap_or(&Value::Null)),
                "rows": json_type(root.get("rows").unwrap_or(&Value::Null)),
            },
            "unknown_key_count": top_unknown.total(),
            "unknown_key_type_counts": top_unknown.to_json(),
        },
        "page": {
            "key_count": page.len(),
            "recordcount": recordcount,
            "pagesize": pagesize,
            "pageindex": pageindex,
            "pagecount": pagecount,
            "unknown_key_count": page_unknown.total(),
            "unknown_key_type_counts": page_unknown.to_json(),
        },
        "headers": headers_out,
        "header_count": headers.len(),
        "row_count": rows.len(),
        "row_length_expected_count": row_length_expected_count,
        "row_length_other_count": row_length_other_count,
        "row_cell_schemas": column_schemas_out,
        "id_column": id_column,
        "default_candidate_count": default_candidate_count,
        "customer_supplier_candidate_count": customer_candidate_count,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const VALID_SIGN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    fn sample_callback(rows: Value, recordcount: u64, pagesize: u64, pagecount: u64) -> Value {
        json!({
            "headers": [
                {"dbname": "id", "title": "编号", "type": "int", "hidden": true},
                {"dbname": "receiver", "title": "收货人", "type": "string", "cansave": true},
                {"dbname": "mobile", "title": "手机", "type": "string"},
                {"dbname": "phone", "title": "固定电话", "type": "string"},
                {"dbname": "AllAddress", "title": "收货地址", "type": "string"},
                {"dbname": "zip", "title": "邮编", "type": "string"},
                {"dbname": "DeliveryRemark", "title": "备注", "type": "string"},
            ],
            "page": {
                "recordcount": recordcount,
                "pagesize": pagesize,
                "pageindex": 1,
                "pagecount": pagecount,
                "selpos": 0,
                "isdb": true,
            },
            "rows": rows,
        })
    }

    fn collect_strings_and_keys(
        value: &Value,
        keys: &mut BTreeSet<String>,
        strings: &mut BTreeSet<String>,
    ) {
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    keys.insert(k.clone());
                    collect_strings_and_keys(v, keys, strings);
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_strings_and_keys(item, keys, strings);
                }
            }
            Value::String(s) => {
                strings.insert(s.clone());
            }
            _ => {}
        }
    }

    #[test]
    fn auth_parser_accepts_complete_known_formats_only() {
        assert_eq!(
            parse_auth_response(&format!(r#"{{"result":0,"message":"{VALID_SIGN}"}}"#)),
            Some((0, VALID_SIGN.to_string()))
        );
        assert_eq!(
            parse_auth_response(&format!(r#"{{result:0,message:"{VALID_SIGN}"}}"#)),
            Some((0, VALID_SIGN.to_string()))
        );
        assert_eq!(
            parse_auth_response(r#" { "message" : "SYSA端登录成功" , "result" : 0 } "#),
            Some((0, "SYSA端登录成功".to_string()))
        );
        assert_eq!(
            parse_auth_response(r#"{"result":-1,"message":"未登录成功"}"#),
            Some((-1, "未登录成功".to_string()))
        );

        let rejected = [
            // Truncated string and missing closing brace
            &format!(r#"{{result:0,message:"{VALID_SIGN}"#),
            // Missing closing brace
            &format!(r#"{{result:0,message:"{VALID_SIGN}""#),
            // Trailing content
            &format!(r#"{{"result":0,"message":"{VALID_SIGN}"}} extra"#),
            // Extra field
            &format!(r#"{{"result":0,"message":"{VALID_SIGN}","extra":1}}"#),
            // Duplicate key
            &format!(r#"{{"result":0,"result":-1,"message":"{VALID_SIGN}"}}"#),
            // Non-integer result
            &format!(r#"{{"result":"0","message":"{VALID_SIGN}"}}"#),
            &format!(r#"{{"result":0.0,"message":"{VALID_SIGN}"}}"#),
            &format!(r#"{{"result":00,"message":"{VALID_SIGN}"}}"#),
            // Plaintext / HTML / empty
            "SYSA端登录成功",
            "登录成功",
            "<html>login</html>",
            "{}",
            "",
        ];
        for raw in rejected {
            assert!(
                parse_auth_response(raw).is_none(),
                "expected auth parser to reject: {raw}"
            );
        }
    }

    #[test]
    fn sign_validation_rejects_short_whitespace_and_text_messages() {
        assert!(is_valid_sign(VALID_SIGN));
        assert!(is_valid_sign("AbCdEf0123456789-_+/=="));
        assert!(!is_valid_sign("short"));
        assert!(!is_valid_sign("未登录成功未登录成功未登录成功未登录成功"));
        assert!(!is_valid_sign("0123456789abcdef login failed"));
        assert!(!is_valid_sign(""));
    }

    #[test]
    fn cookies_require_step2_zbccsn_and_handle_deletion() {
        let mut step1 = Cookies::default();
        step1
            .absorb(&[
                "ASP.NET_SessionId=FAKE1; Path=/; HttpOnly".to_string(),
                "ZBCCSN=STALE; Path=/".to_string(),
            ])
            .expect("valid step1 cookies");

        let mut step2_empty = Cookies::default();
        step2_empty.absorb(&[]).expect("empty cookie list");
        assert!(!step2_empty.has_nonempty_ci(SESSION_COOKIE_NAME));

        let mut step2_cleared = Cookies::default();
        step2_cleared
            .absorb(&["ZBCCSN=; Path=/; Max-Age=0".to_string()])
            .expect("cleared cookie");
        assert!(!step2_cleared.has_nonempty_ci(SESSION_COOKIE_NAME));

        let mut step2_expired = Cookies::default();
        step2_expired
            .absorb(&["ZBCCSN=GONE; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/".to_string()])
            .expect("expired cookie");
        assert!(!step2_expired.has_nonempty_ci(SESSION_COOKIE_NAME));

        let mut step2_other = Cookies::default();
        step2_other
            .absorb(&["ASP.NET_SessionId=NEW; Path=/".to_string()])
            .expect("other cookie");
        assert!(!step2_other.has_nonempty_ci(SESSION_COOKIE_NAME));

        let mut step2_ok = Cookies::default();
        let step2_headers = vec!["ZBCCSN=FRESH; Path=/; HttpOnly".to_string()];
        step2_ok
            .absorb(&step2_headers)
            .expect("valid session cookie");
        assert!(step2_ok.has_nonempty_ci(SESSION_COOKIE_NAME));

        let mut merged = step1;
        merged.absorb(&step2_headers).expect("valid session cookie");
        assert_eq!(merged.header(), "ASP.NET_SessionId=FAKE1; ZBCCSN=FRESH");

        let future = parse_set_cookie("ZBCCSN=mock; Expires=Wed, 09 Jun 2099 10:18:14 GMT; Path=/")
            .expect("future expiry")
            .2;
        assert!(future.is_some_and(|when| when > SystemTime::now()));
        let past = parse_set_cookie("ZBCCSN=mock; Expires=Wed, 09 Jun 2021 10:18:14 GMT; Path=/")
            .expect("past expiry")
            .2;
        assert!(past.is_some_and(|when| when <= SystemTime::now()));
        assert!(parse_set_cookie("ZBCCSN=\"\"; Path=/").is_err());
        assert!(parse_set_cookie("ZBCCSN=\"   \"; Path=/").is_err());
        assert!(parse_set_cookie("ZBCCSN=\"unterminated; Path=/").is_err());
        assert!(parse_set_cookie("ZBCCSN=mock; Expires=not-a-date; Path=/").is_err());
        assert!(
            parse_set_cookie("ZBCCSN=mock; Expires=Wed, 31 Feb 2099 10:18:14 GMT; Path=/").is_err()
        );
        assert!(parse_set_cookie("ZBCCSN=mock; Max-Age").is_err());
        assert!(parse_set_cookie("ZBCCSN=mock; Expires").is_err());

        let mut ttl = Cookies::default();
        ttl.absorb(&[
            "ZBCCSN=OK; Expires=Wed, 09 Jun 2021 10:18:14 GMT; Max-Age=120; Path=/".to_string(),
        ])
        .expect("max-age overrides past expires");
        assert!(ttl.has_nonempty_ci(SESSION_COOKIE_NAME));
        ttl.absorb(&[
            "ZBCCSN=DEAD; Expires=Wed, 09 Jun 2099 10:18:14 GMT; Max-Age=0; Path=/".to_string(),
        ])
        .expect("max-age=0 overrides future expires");
        assert!(!ttl.has_nonempty_ci(SESSION_COOKIE_NAME));
        assert!(ttl.valid_header(SESSION_COOKIE_NAME).is_err());
    }

    #[test]
    fn shell_parser_requires_mainlist_and_id_keyfield() {
        let good = r#"<html><script>PageInitParams[0]={"listview":{"id":"MainList","keyfield":"id","viewstate":"GZ$model"}};</script><input name="__viewstate_lvw_MainList" value="GZ$hidden" /></html>"#;
        let state = parse_address_list_state(good).expect("valid MainList");
        assert_eq!(state.list_view_id, "MainList");
        assert_eq!(state.view_state, "GZ$hidden");

        let wrong_list = r#"PageInitParams[0]={"listview":{"id":"OtherList","keyfield":"id","viewstate":"GZ$mock"}};"#;
        assert!(parse_address_list_state(wrong_list).is_none());

        let missing_id_with_hidden_other = r#"PageInitParams[0]={"listview":{"keyfield":"id"}};<input name="__viewstate_lvw_OtherList" value="GZ$hidden" />"#;
        assert!(parse_address_list_state(missing_id_with_hidden_other).is_none());

        let wrong_keyfield = r#"PageInitParams[0]={"listview":{"id":"MainList","keyfield":"ord","viewstate":"GZ$mock"}};"#;
        assert!(parse_address_list_state(wrong_keyfield).is_none());

        let missing_keyfield =
            r#"PageInitParams[0]={"listview":{"id":"MainList","viewstate":"GZ$mock"}};"#;
        assert!(parse_address_list_state(missing_keyfield).is_none());
    }

    #[test]
    fn callback_redaction_strips_customer_id_and_all_dynamic_keys_and_values() {
        let mut payload = sample_callback(
            json!([[
                101,
                r#"__json:{"MOCK_ROW_KEY_13800000000":"MOCK_VALUE"}"#,
                "13800000000",
                "",
                "ADDR_SECRET",
                "100000",
                "REMARK_SECRET",
            ]]),
            1,
            500,
            1,
        );
        payload["MOCK_TOP_KEY"] = json!(1);
        payload["page"]["MOCK_PAGE_KEY"] = json!(2);
        payload["headers"][1]["MOCK_HEADER_KEY"] = json!("SECRET");
        payload["headers"][2]["dbname"] = json!("MOCK_DBNAME");

        let outcome = inspect_callback(&payload).expect("inspectable");
        assert_eq!(outcome.exit_code, 3);
        assert!(outcome.anomalies.contains(&"unknown_header_dbname"));
        assert!(outcome.anomalies.contains(&"missing_required_header"));

        let mut report = base_report(&Requests::default(), outcome.result);
        report["anomalies"] = json!(outcome.anomalies);
        report["structure"] = outcome.structure;
        let rendered = serde_json::to_string(&report).expect("json");
        for forbidden in [
            "customer_id",
            "5890",
            "MOCK_TOP_KEY",
            "MOCK_PAGE_KEY",
            "MOCK_HEADER_KEY",
            "MOCK_DBNAME",
            "MOCK_ROW_KEY_13800000000",
            "MOCK_VALUE",
            "ADDR_SECRET",
            "REMARK_SECRET",
        ] {
            assert!(!rendered.contains(forbidden), "leaked {forbidden}");
        }

        let (cfg_err, code) = error_report(Requests::default(), ProbeError::config("env_missing"));
        assert_eq!(code, 5);
        let cfg_text = serde_json::to_string(&cfg_err).expect("json");
        assert!(!cfg_text.contains("customer_id"));
        assert!(!cfg_text.contains("5890"));

        let mut keys = BTreeSet::new();
        let mut strings = BTreeSet::new();
        collect_strings_and_keys(&report, &mut keys, &mut strings);
        assert!(strings.contains("<unknown>"));
        assert!(keys.contains("string_json_object"));
        assert_eq!(
            report["structure"]["row_cell_schemas"][1]["shape_counts"]["string_json_object"],
            1
        );
        assert_eq!(report["structure"]["top_level"]["unknown_key_count"], 1);
        assert_eq!(report["structure"]["page"]["unknown_key_count"], 1);
        assert_eq!(report["structure"]["headers"][1]["unknown_attr_count"], 1);
        assert_eq!(report["structure"]["headers"][2]["dbname"], "<unknown>");
    }

    #[test]
    fn callback_validates_headers_pagesize_and_primary_key_strictly() {
        // Empty dbname -> anomaly
        let mut empty_dbname = sample_callback(json!([[1, "a", "", "", "", "", ""]]), 1, 500, 1);
        empty_dbname["headers"][2]["dbname"] = json!("");
        let out = inspect_callback(&empty_dbname).expect("inspect");
        assert_eq!(out.exit_code, 3);
        assert!(out.anomalies.contains(&"header_shape_invalid"));

        // Oversize page: pagesize=1 but 2 rows -> anomaly
        let oversize = sample_callback(
            json!([[1, "a", "", "", "", "", ""], [2, "b", "", "", "", "", ""],]),
            2,
            1,
            1,
        );
        let out = inspect_callback(&oversize).expect("inspect");
        assert_eq!(out.exit_code, 3);
        assert!(out.anomalies.contains(&"row_count_exceeds_pagesize"));

        // Empty list with pagecount=0 -> valid empty (exit 2)
        let empty_zero_pages = sample_callback(json!([]), 0, 500, 0);
        let out = inspect_callback(&empty_zero_pages).expect("inspect");
        assert_eq!(out.exit_code, 2);
        assert!(out.anomalies.is_empty());

        // Invalid primary keys must all fail with exit 3 and never count as positive
        for invalid_id in [
            json!(-1),
            json!(0),
            json!(0.0),
            json!(1.0),
            json!(1.5),
            json!("0"),
            json!("00"),
            json!("01"),
            json!(" 1 "),
            json!("foo"),
            json!(null),
            json!(""),
            json!(true),
        ] {
            let payload =
                sample_callback(json!([[invalid_id, "a", "", "", "", "", ""]]), 1, 500, 1);
            let out = inspect_callback(&payload).expect("inspect");
            assert_eq!(out.exit_code, 3, "expected exit 3 for id={invalid_id}");
            assert_eq!(out.structure["id_column"]["nonzero_number_count"], 0);
            assert_eq!(out.structure["id_column"]["nonzero_text_numeric_count"], 0);
        }

        // Duplicate across number and string representations (101 vs "101")
        let dup = sample_callback(
            json!([
                [101, "a", "", "", "", "", ""],
                ["101", "b", "", "", "", "", ""],
            ]),
            2,
            500,
            1,
        );
        let out = inspect_callback(&dup).expect("inspect");
        assert_eq!(out.exit_code, 3);
        assert!(out.anomalies.contains(&"duplicate_id"));
        assert_eq!(out.structure["id_column"]["duplicate_id_count"], 1);
    }

    #[test]
    fn password_file_requires_readable_regular_file() {
        let dir = std::env::temp_dir().join(format!(
            "zb-probe-test-{}-{}",
            std::process::id(),
            unix_millis()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");

        // Regular file with surrounding whitespace & CRLF
        let good: PathBuf = dir.join("pw.txt");
        std::fs::write(&good, b"  MOCK_pw  \r\n").expect("write");
        assert_eq!(
            read_password_file(good.to_str().unwrap()).expect("read"),
            "MOCK_pw"
        );

        // Directory rejected
        assert_eq!(
            read_password_file(dir.to_str().unwrap()),
            Err(ProbeError::config("password_file_not_regular"))
        );

        // Too large rejected
        let big = dir.join("big.txt");
        std::fs::write(&big, vec![b'a'; (PASSWORD_FILE_MAX_BYTES + 10) as usize]).expect("write");
        assert_eq!(
            read_password_file(big.to_str().unwrap()),
            Err(ProbeError::config("password_file_too_large"))
        );

        // Missing rejected
        let missing = dir.join("missing.txt");
        assert_eq!(
            read_password_file(missing.to_str().unwrap()),
            Err(ProbeError::config("password_file_unreadable"))
        );

        // Invalid UTF-8 rejected
        let bad_utf8 = dir.join("bad.bin");
        std::fs::write(&bad_utf8, [0xff, 0xfe]).expect("write");
        assert_eq!(
            read_password_file(bad_utf8.to_str().unwrap()),
            Err(ProbeError::config("password_file_unreadable"))
        );

        // Empty / whitespace rejected
        let blank = dir.join("blank.txt");
        std::fs::write(&blank, b" \r\n ").expect("write");
        assert_eq!(
            read_password_file(blank.to_str().unwrap()),
            Err(ProbeError::config("password_empty"))
        );

        // FIFO rejected immediately without blocking
        #[cfg(unix)]
        {
            let fifo = dir.join("pw.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(status.success());
            let started = Instant::now();
            let err = read_password_file(fifo.to_str().unwrap());
            assert_eq!(err, Err(ProbeError::config("password_file_not_regular")));
            assert!(started.elapsed() < Duration::from_secs(2));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
