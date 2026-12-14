//! 隔离比较关闭和开启诊断时的 HTTP 结果。只在内存里比对合成报文。

use super::*;
use std::io::{self, Write};
use std::sync::Mutex;

const KEY: &str = "sysIcusIInheritIdIidI4023";
const OTHER: &str = "sysIcusIInheritIdIidI9901";
const CONTRACT: &str = "/SYSN/view/sales/contract/contract.ashx";
const SAVED: &str = "保存成功 PRIVATE_UPSTREAM";
// 每次尝试的页面和预期保存响应，None 表示校验应当阻止提交。
type Attempt<'a> = (&'a Value, Option<&'static str>);

#[derive(Default, Clone)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Call {
    Login,
    Checkin,
    Modify,
    Save,
    Unexpected,
}

#[derive(Default, PartialEq)]
struct Traffic {
    calls: Vec<Call>,
    forms: Vec<Bytes>,
}

struct Run {
    status: StatusCode,
    response: Value,
    traffic: Traffic,
    events: Vec<Value>,
}

fn page(extra: Value) -> Value {
    let mut headers = vec![
        json!({"dbname":"id", "cansave":true}),
        json!({"dbname":contracts::BUSINESS_TYPE_DBNAME, "cansave":true,
            "source":{"options":[{"v":"正常"},{"v":"赠送"}]}}),
        json!({"dbname":"num1", "cansave":true}),
        json!({"dbname":"PRIVATE_HEADER_KEY", "title":"PRIVATE_TITLE", "cansave":false}),
    ];
    headers.extend_from_slice(extra.as_array().unwrap());
    let rows = [(71821, "赠送"), (71822, "正常")].map(|(id, kind)| {
        let mut cells = vec![json!(id), json!(kind), json!("1")];
        cells.resize(headers.len(), json!("PRIVATE_CELL"));
        cells
    });
    json!({
        "uistate":"modify", "savetimestamp":"PRIVATE_TIMESTAMP",
        "groups":[{"fields":[{"dbname":"company", "value":"PRIVATE_COMPANY"},
            {"dbname":"contractlist", "uitype":"listview"}]}],
        "layers":[{"id":"contractlist", "headers":headers, "rows":rows}]
    })
}

fn request() -> Value {
    json!({"rows":[
        {"row_id":71822, "fields":{(KEY):"PRIVATE_REQUEST_B", "num1":" 2 "}},
        {"row_id":71821, "fields":{(KEY):"PRIVATE_REQUEST_A"}}
    ]})
}

// Tokio 的单线程测试配合线程级订阅器，不改进程级日志或环境配置。
async fn run(attempts: &[Attempt<'_>], body: &Value, enabled: bool) -> Run {
    let capture = Capture::default();
    let writer = capture.clone();
    let logs = tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .without_time()
        .with_target(false)
        .with_level(false)
        .with_env_filter(if enabled {
            "off,contract_logistics_skip=warn"
        } else {
            "off"
        })
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(logs);
    let traffic = Arc::new(Mutex::new(Traffic::default()));
    let calls = traffic.clone();
    let fixtures: Vec<_> = attempts
        .iter()
        .map(|(page, reply)| {
            (
                format!("<script>window.PageInitParams[0]={page};</script>"),
                *reply,
            )
        })
        .collect();
    let fake = Router::new().fallback(
        move |method: Method, uri: axum::http::Uri, data: Bytes| async move {
            let mut traffic = calls.lock().unwrap();
            let index = traffic.forms.len();
            match (method, uri.path()) {
                (Method::POST, "/sysn/view/init/login.ashx") => {
                    traffic.calls.push(Call::Login);
                    r#"{"result":0,"message":"0123456789abcdef"}"#.into_response()
                }
                (Method::POST, "/SYSA/checkin2.asp") => {
                    traffic.calls.push(Call::Checkin);
                    (
                        [("set-cookie", "ZBCCSN=PRIVATE_COOKIE; Path=/")],
                        "登录成功",
                    )
                        .into_response()
                }
                (Method::GET, CONTRACT) if uri.query() == Some("view=Modify&ord=48") => {
                    traffic.calls.push(Call::Modify);
                    fixtures[index].0.clone().into_response()
                }
                (Method::POST, CONTRACT) if uri.query() == Some("view=Modify&ord=48") => {
                    traffic.calls.push(Call::Save);
                    traffic.forms.push(data);
                    fixtures[index].1.expect("意外提交").into_response()
                }
                _ => {
                    traffic.calls.push(Call::Unexpected);
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        },
    );
    let gateway = gateway_url(&serve(fake).await).await;
    let (status, response) =
        post_detail_fields(&reqwest::Client::new(), &gateway, body.clone()).await;
    let traffic = std::mem::take(&mut *traffic.lock().unwrap());
    let events = serde_json::Deserializer::from_slice(&capture.0.lock().unwrap())
        .into_iter::<Value>()
        .collect::<Result<_, _>>()
        .unwrap();
    Run {
        status,
        response,
        traffic,
        events,
    }
}

async fn compare(page: Value, body: Value, status: StatusCode, reason: Option<&str>) -> Run {
    let reply = (status == StatusCode::OK).then_some(SAVED);
    compare_attempts(&[(&page, reply)], &body, status, reason).await
}

async fn compare_attempts(
    attempts: &[Attempt<'_>],
    body: &Value,
    status: StatusCode,
    reason: Option<&str>,
) -> Run {
    let before = run(attempts, body, false).await;
    let after = run(attempts, body, true).await;
    assert!(before.events.is_empty());
    assert_eq!(after.status, status);
    assert!(before.status == after.status && before.response == after.response);
    assert!(before.traffic == after.traffic, "请求顺序或保存报文有变化");
    let mut expected = vec![];
    if !attempts.is_empty() {
        expected.extend([Call::Login, Call::Checkin]);
    }
    for (_, reply) in attempts {
        expected.push(Call::Modify);
        if reply.is_some() {
            expected.push(Call::Save);
        }
    }
    assert_eq!(after.traffic.calls, expected);
    // 整个事件必须只有固定枚举，任何哨兵、原始键名或额外字段都会失败。
    let expected: Vec<_> = reason.into_iter().map(|r| json!({"reason":r})).collect();
    assert!(after.events == expected, "诊断事件不符合白名单");
    after
}

#[tokio::test]
async fn multi_row_success_preserves_original_types_and_only_updates_matching_ids() {
    let result = compare(
        page(json!([{"dbname":KEY, "cansave":true}])),
        request(),
        StatusCode::OK,
        None,
    )
    .await;
    assert!(result.response["report"].get("notes").is_none());
    let raw = std::str::from_utf8(&result.traffic.forms[0]).unwrap();
    let table = form_field(raw, "b_f_sv_contractlist").unwrap();
    let lines: Vec<Vec<_>> = table
        .split("\u{2}\u{4}")
        .map(|line| line.split("\u{1}\u{3}").collect())
        .collect();
    assert!(lines[0] == ["id", contracts::BUSINESS_TYPE_DBNAME, "num1", KEY]);
    assert!(lines[1] == ["71821", "赠送", "1", "PRIVATE_REQUEST_A"]);
    assert!(lines[2] == ["71822", "正常", " 2 ", "PRIVATE_REQUEST_B"]);
}

#[tokio::test]
async fn multi_row_skips_preserve_every_note_and_emit_one_reason_per_grid() {
    for (extra, reason) in [
        (json!([]), "MissingKeyNameUnknown"),
        (
            json!([{"dbname":OTHER, "title":"物流公司", "cansave":true}]),
            "MissingKeySameTitleCandidate",
        ),
        (
            json!([{"dbname":OTHER, "title":"物流公司备注", "cansave":true}]),
            "MissingKeyNameUnknown",
        ),
        (
            json!([{"dbname":"PRIVATE_KEY", "title":"物流公司"}]),
            "MissingKeyNameUnknown",
        ),
        (
            json!([{"dbname":OTHER, "title":"物流公司"},{"dbname":OTHER}]),
            "MissingKeyAmbiguousTitle",
        ),
        (
            json!([{"dbname":OTHER, "title":"物流公司"},{"dbname":"sysIcusIInheritIdIidI9902", "title":"物流公司"}]),
            "MissingKeyAmbiguousTitle",
        ),
        (json!([{"dbname":KEY, "cansave":false}]), "CansaveFalse"),
        (
            json!([{"dbname":KEY, "cansave":false}, {"dbname":OTHER,"title":"物流公司","cansave":true}]),
            "CansaveFalse",
        ),
        (
            json!([{"dbname":KEY, "cansave":["PRIVATE_FLAG"]}]),
            "CansaveTypeMismatch",
        ),
        (json!([{"dbname":KEY}]), "CansaveMissing"),
        (json!([{"dbname":KEY, "cansave":null}]), "CansaveNull"),
        (
            json!([{"dbname":KEY, "cansave":"true"}]),
            "CansaveTypeMismatch",
        ),
        (json!([{"dbname":KEY, "cansave":1}]), "CansaveTypeMismatch"),
        (
            json!([{"dbname":KEY, "cansave":{"PRIVATE_FLAG":"PRIVATE_VALUE"}}]),
            "CansaveTypeMismatch",
        ),
        (
            json!([{"dbname":KEY, "cansave":false},{"dbname":KEY}]),
            "DuplicateKey",
        ),
    ] {
        let result = compare(page(extra), request(), StatusCode::OK, Some(reason)).await;
        let notes = [71821, 71822]
            .map(|id| format!("明细列 {KEY} 不在合同明细可保存列中，已跳过（行 Id={id}）"));
        assert!(result.response["report"]["notes"] == json!(notes));
        let raw = std::str::from_utf8(&result.traffic.forms[0]).unwrap();
        let table = form_field(raw, "b_f_sv_contractlist").unwrap();
        assert!(!table.contains("PRIVATE_REQUEST") && !table.contains(KEY));
    }
}

#[tokio::test]
async fn missing_key_with_complete_titles_uses_only_the_selected_grid() {
    let mut fixture = page(json!([]));
    for h in fixture["layers"][0]["headers"].as_array_mut().unwrap() {
        h["title"] = json!("PRIVATE_TITLE");
    }
    let second = page(json!([{"dbname":KEY, "title":"物流公司", "cansave":true}]));
    fixture["layers"]
        .as_array_mut()
        .unwrap()
        .push(second["layers"][0].clone());
    compare(fixture, request(), StatusCode::OK, Some("MissingKey")).await;
}

#[tokio::test]
async fn retries_report_only_the_attempt_that_supplied_notes() {
    let missing = page(json!([]));
    let excluded = page(json!([{"dbname":KEY,"cansave":false}]));
    let writable = page(json!([{"dbname":KEY,"cansave":true}]));
    for (last, reason) in [(&excluded, Some("CansaveFalse")), (&writable, None)] {
        let attempts = [(&missing, Some("重复提交")), (last, Some(SAVED))];
        let result = compare_attempts(&attempts, &request(), StatusCode::OK, reason).await;
        assert_eq!(result.response["report"]["attempts"], 2);
        assert_eq!(
            result.response["report"].get("notes").is_some(),
            reason.is_some()
        );
    }
    compare_attempts(
        &[(&missing, Some("PopMessage(\"PRIVATE_REJECTION\")"))],
        &request(),
        StatusCode::BAD_GATEWAY,
        None,
    )
    .await;
}

#[tokio::test]
async fn unrelated_skips_and_savable_duplicates_do_not_emit() {
    let other =
        json!({"rows":[{"row_id":71821, "fields":{"PRIVATE_REQUEST_KEY":"PRIVATE_VALUE"}}]});
    compare(page(json!([])), other, StatusCode::OK, None).await;
    compare(
        page(json!([{"dbname":KEY,"cansave":false},{"dbname":KEY,"cansave":true}])),
        request(),
        StatusCode::OK,
        None,
    )
    .await;
}

#[tokio::test]
async fn failed_validation_does_not_emit_or_submit() {
    compare_attempts(&[], &json!({"rows":[]}), StatusCode::BAD_REQUEST, None).await;
    let mut details = page(json!([]));
    details["uistate"] = json!("details");
    compare(details, request(), StatusCode::INTERNAL_SERVER_ERROR, None).await;
    let mut malformed = page(json!([]));
    malformed["layers"][0]["rows"] = json!([null]);
    compare(malformed, request(), StatusCode::BAD_GATEWAY, None).await;
    let mut missing_row = request();
    missing_row["rows"][0]["row_id"] = json!(99999);
    compare(page(json!([])), missing_row, StatusCode::BAD_REQUEST, None).await;
}
