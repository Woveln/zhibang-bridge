#!/usr/bin/env python3
"""Loopback verification harness for the standalone read-only probe.

Runs the Linux/amd64 binary against an in-process fake Zhibang upstream bound to
127.0.0.1. All upstream values are synthetic. No real credentials or production
hosts are used. The harness verifies request counts, exact paths/forms, redirect
non-following, error redaction, timeout behavior, empty/anomaly stop behavior,
and that the probe creates no files. Pass `--docker` to run the binary inside a
linux/amd64 Alpine container when the host cannot execute that ELF directly.
"""

import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

SYNTH_USER = "probe-test-user"
SYNTH_PASSWORD = "probe-test-password-SECRET"
SIGN = "0123456789abcdef0123456789abcdef0123456789abcdef"
COOKIE_FIRST = "ASP.NET_SessionId=FAKE_ASP_COOKIE_SECRET"
COOKIE_SECOND = "ZBCCSN=FAKE_ZBCCSN_COOKIE_SECRET"
HIDDEN_VIEWSTATE = "GZ$FAKE_HIDDEN_VIEWSTATE_SECRET"
MODEL_VIEWSTATE = "GZ$FAKE_MODEL_VIEWSTATE_SECRET"
HEADER_TITLE_SECRET = "HEADER_TITLE_SECRET_PII"
ROW_SENTINELS = [
    "ROW_SECRET_RECIPIENT",
    "ROW_SECRET_MOBILE_13800000000",
    "ROW_SECRET_PHONE",
    "ROW_SECRET_ADDRESS_LINE",
    "ROW_SECRET_ZIP_99887766",
    "ROW_SECRET_REMARK",
    "ROW_SECRET_LINK_LABEL",
    "ROW_SECRET_LINK_VALUE",
    "FAKE_CALLBACK_TOKEN_VALUE",
]
ALL_FORBIDDEN = [
    SYNTH_USER,
    SYNTH_PASSWORD,
    SIGN,
    COOKIE_FIRST,
    COOKIE_SECOND,
    HIDDEN_VIEWSTATE,
    MODEL_VIEWSTATE,
    HEADER_TITLE_SECRET,
    "FAKE_ASP_COOKIE_SECRET",
    "FAKE_ZBCCSN_COOKIE_SECRET",
] + ROW_SENTINELS


def callback_json(rows, *, recordcount, pagesize=500, pageindex=1, pagecount=1):
    return {
        "headers": [
            {"dbname": "id", "title": HEADER_TITLE_SECRET, "type": "int", "hidden": True, "width": 0},
            {"dbname": "receiver", "title": "收货人", "type": "string", "cansave": True},
            {"dbname": "mobile", "title": "手机", "type": "string"},
            {"dbname": "phone", "title": "固定电话", "type": "string"},
            {"dbname": "AllAddress", "title": "收货地址", "type": "string"},
            {"dbname": "zip", "title": "邮编", "type": "string"},
            {"dbname": "DeliveryRemark", "title": "备注", "type": "string"},
        ],
        "page": {
            "recordcount": recordcount,
            "pagesize": pagesize,
            "pageindex": pageindex,
            "pagecount": pagecount,
            "selpos": 0,
            "isdb": True,
        },
        "rows": rows,
        "extra_token": "FAKE_CALLBACK_TOKEN_VALUE",
    }


def shell_html():
    # Deliberately invalid/unusual listview viewstate forms are not used; the
    # hidden input takes priority, matching the audited bridge parser.
    init = {
        "listview": {
            "id": "MainList",
            "viewstate": MODEL_VIEWSTATE,
            "keyfield": "id",
        }
    }
    return (
        "<html><script>window.PageInitParams[0]="
        + json.dumps(init, ensure_ascii=False)
        + ";</script>"
        + f'<input name="__viewstate_lvw_MainList" value="{HIDDEN_VIEWSTATE}" />'
        + "</html>"
    )


class FakeState:
    def __init__(self, scenario):
        self.scenario = scenario
        self.records = []
        self.lock = threading.Lock()
        self.stop = threading.Event()

    def record(self, method, path, query, headers, body):
        with self.lock:
            self.records.append(
                {
                    "method": method,
                    "path": path,
                    "query": query,
                    "headers": headers,
                    "body": body,
                }
            )


class FakeHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        return

    def _read_body(self):
        length = int(self.headers.get("Content-Length", "0") or 0)
        return self.rfile.read(length) if length else b""

    def _send(self, status, body=b"", headers=None):
        if isinstance(body, str):
            body = body.encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Content-Type", "text/html; charset=utf-8")
        for name, value in headers or []:
            self.send_header(name, value)
        self.end_headers()
        try:
            self.wfile.write(body)
        except BrokenPipeError:
            pass

    def _handle(self):
        parsed = urlsplit(self.path)
        body = self._read_body()
        headers = {k.lower(): v for k, v in self.headers.items()}
        state: FakeState = self.server.fake_state
        state.record(self.command, parsed.path, parsed.query, headers, body)
        scenario = state.scenario
        stage = None
        if parsed.path == "/sysn/view/init/login.ashx" and parsed.query == "jax=zb":
            stage = "login_submit"
        elif parsed.path == "/SYSA/checkin2.asp":
            stage = "login_checkin"
        elif parsed.path == "/SYSN/view/store/sent/sendaddresslist.ashx":
            if parsed.query == "company=5890":
                stage = "shell_get"
            elif parsed.query == "company=5890&jax=zb":
                stage = "callback_post"
            else:
                stage = "unexpected_list_query"
        else:
            stage = "unexpected_path"

        delay_key = f"{stage}_delay"
        delay = scenario.get(delay_key)
        if delay:
            state.stop.wait(delay)

        override = scenario.get(stage)
        if override:
            status, body_out, extra_headers = override
            self._send(status, body_out, extra_headers)
            return

        if stage == "login_submit":
            if scenario.get("redirect_stage") == stage:
                self._send(302, scenario.get("redirect_body", ""), [("Location", "/should-not-follow-SECRET")])
                return
            self._send(
                200,
                json.dumps({"result": 0, "message": SIGN}, ensure_ascii=False),
                [("Set-Cookie", COOKIE_FIRST + "; Path=/; HttpOnly")],
            )
        elif stage == "login_checkin":
            if scenario.get("redirect_stage") == stage:
                self._send(302, scenario.get("redirect_body", ""), [("Location", "/should-not-follow-SECRET")])
                return
            self._send(
                200,
                json.dumps({"result": 0, "message": "SYSA端登录成功"}, ensure_ascii=False),
                [("Set-Cookie", COOKIE_SECOND + "; Path=/; HttpOnly")],
            )
        elif stage == "shell_get":
            if scenario.get("redirect_stage") == stage:
                self._send(302, scenario.get("redirect_body", ""), [("Location", "/should-not-follow-SECRET")])
                return
            self._send(200, shell_html())
        elif stage == "callback_post":
            if scenario.get("redirect_stage") == stage:
                self._send(302, scenario.get("redirect_body", ""), [("Location", "/should-not-follow-SECRET")])
                return
            payload = scenario.get("callback_payload")
            self._send(200, json.dumps(payload, ensure_ascii=False))
        else:
            self._send(404, "UNEXPECTED_PATH_SECRET")

    def do_GET(self):
        self._handle()

    def do_POST(self):
        self._handle()


class FakeServer(ThreadingHTTPServer):
    daemon_threads = True
    block_on_close = False
    allow_reuse_address = True

    def __init__(self, addr, handler, scenario):
        super().__init__(addr, handler)
        self.fake_state = FakeState(scenario)


def start_server(scenario):
    server = FakeServer(("127.0.0.1", 0), FakeHandler, scenario)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread


def run_probe(binary, scenario, *, use_outer_timeout=True, docker_mode=False):
    server, thread = start_server(scenario)
    root = tempfile.mkdtemp(prefix="sendaddresslist-loopback-")
    pass_path = Path(root) / "password.txt"
    pass_path.write_text(SYNTH_PASSWORD + "\n", encoding="utf-8")
    os.chmod(pass_path, stat.S_IRUSR | stat.S_IWUSR)
    cwd = Path(root) / "cwd"
    tmp_dir = Path(root) / "tmp"
    cwd.mkdir()
    tmp_dir.mkdir()
    if docker_mode:
        base_url = f"http://host.docker.internal:{server.server_address[1]}"
        password_file = "/run/probe/password.txt"
        tmp_mount = "/run/probe/tmp"
        cwd_mount = "/run/probe/cwd"
    else:
        base_url = f"http://127.0.0.1:{server.server_address[1]}"
        password_file = str(pass_path)
        tmp_mount = str(tmp_dir)
        cwd_mount = str(cwd)
    env = {
        "ZB_BASE_URL": base_url,
        "ZB_WEB_USER": SYNTH_USER,
        "ZB_WEB_PASSWORD_FILE": password_file,
        "TMPDIR": tmp_mount,
        "LC_ALL": "C",
    }
    cmd = []
    if use_outer_timeout:
        cmd += ["timeout", "-k", "5", "45"]
    if docker_mode:
        cmd = [
            "timeout",
            "-k",
            "5",
            "45",
            "/usr/local/bin/docker",
            "run",
            "--rm",
            "--platform",
            "linux/amd64",
            "--add-host",
            "host.docker.internal:host-gateway",
            "-v",
            f"{binary}:/probe:ro",
            "-v",
            f"{root}:/run/probe:rw",
            "-w",
            cwd_mount,
            "-e",
            f"ZB_BASE_URL={base_url}",
            "-e",
            f"ZB_WEB_USER={SYNTH_USER}",
            "-e",
            f"ZB_WEB_PASSWORD_FILE={password_file}",
            "-e",
            f"TMPDIR={tmp_mount}",
            "-e",
            "LC_ALL=C",
            "--entrypoint",
            "/probe",
            "alpine:3.22",
        ]
    else:
        cmd.append(str(binary))
    started = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=50,
        )
    finally:
        elapsed = time.monotonic() - started
        server.fake_state.stop.set()
        server.shutdown()
        server.server_close()
        thread.join(timeout=1)
        leftovers_cwd = list(cwd.iterdir())
        leftovers_tmp = list(tmp_dir.iterdir())
        pass_exists = pass_path.exists()
        shutil.rmtree(root, ignore_errors=True)
    assert not leftovers_cwd, f"probe created files in cwd: {leftovers_cwd}"
    assert not leftovers_tmp, f"probe created files in TMPDIR: {leftovers_tmp}"
    assert pass_exists
    assert proc.stderr == "", f"unexpected stderr: {proc.stderr[:200]!r}"
    try:
        report = json.loads(proc.stdout)
    except Exception as exc:
        raise AssertionError(f"stdout not JSON: {exc}; stdout_head={proc.stdout[:200]!r}")
    raw_output = proc.stdout
    for forbidden in ALL_FORBIDDEN:
        assert forbidden not in raw_output, f"redaction failure: leaked {forbidden!r}"
    return proc, report, server.fake_state.records, elapsed


def decode_form_body(body_bytes):
    text = body_bytes.decode("utf-8")
    parsed = parse_qs(text, keep_blank_values=True)
    return {key: values[0] for key, values in parsed.items()}


def assert_request_shape(records, scenario_name):
    assert len(records) == 4, f"{scenario_name}: expected 4 requests, got {len(records)}"
    stages = []
    for rec in records:
        if rec["path"] == "/sysn/view/init/login.ashx" and rec["query"] == "jax=zb":
            assert rec["method"] == "POST"
            stages.append("login_submit")
        elif rec["path"] == "/SYSA/checkin2.asp":
            assert rec["method"] == "POST"
            stages.append("login_checkin")
        elif rec["path"] == "/SYSN/view/store/sent/sendaddresslist.ashx" and rec["query"] == "company=5890":
            assert rec["method"] == "GET"
            assert rec["headers"].get("cookie", "") == f"{COOKIE_FIRST}; {COOKIE_SECOND}"
            stages.append("shell_get")
        elif rec["path"] == "/SYSN/view/store/sent/sendaddresslist.ashx" and rec["query"] == "company=5890&jax=zb":
            assert rec["method"] == "POST"
            assert rec["headers"].get("cookie", "") == f"{COOKIE_FIRST}; {COOKIE_SECOND}"
            form = decode_form_body(rec["body"])
            expected_keys = {
                "__Command",
                "__ViewState",
                "__ListViewID",
                "__HeadersConfig",
                "__ListViewPageInfo",
                "__ListViewSubtotal",
                "__ListViewUiInfo",
                "__ajaxsign",
                "__sys_msgid",
            }
            assert set(form) == expected_keys, f"callback form keys mismatch: {sorted(form)}"
            assert form["__ViewState"] == HIDDEN_VIEWSTATE
            assert form["__ListViewID"] == "MainList"
            assert form["__ajaxsign"] == "1"
            assert form["__sys_msgid"] == "sdk_sys_ListViewCallBack"
            page_info = json.loads(form["__ListViewPageInfo"])
            assert page_info["pagesize"] == 500
            assert page_info["pageindex"] == 1
            assert page_info["pagecount"] == 1
            assert page_info["recordcount"] == 0
            assert page_info["endpos"] == 499
            stages.append("callback_post")
        else:
            raise AssertionError(f"unexpected request path/query: {rec['method']} {rec['path']}?{rec['query']}")
    assert stages == ["login_submit", "login_checkin", "shell_get", "callback_post"], stages

    # Validate login payloads without printing them.
    submit_form = decode_form_body(records[0]["body"])
    assert set(submit_form) == {"__zbservices_endata"}
    checkin_form = decode_form_body(records[1]["body"])
    assert set(checkin_form) == {"sign", "loginUrl", "systemType", "__ajaxsign"}
    assert checkin_form["systemType"] == "1"
    assert checkin_form["__ajaxsign"] == "1"
    assert checkin_form["loginUrl"].endswith("/sysn/view/init/login.ashx")


def main():
    if len(sys.argv) not in (2, 3) or (len(sys.argv) == 3 and sys.argv[2] != "--docker"):
        print("usage: verify-loopback.py <probe-binary> [--docker]", file=sys.stderr)
        return 2
    binary = Path(sys.argv[1]).resolve()
    assert binary.is_file(), f"binary not found: {binary}"
    docker_mode = len(sys.argv) == 3

    success_payload = callback_json(
        [
            [
                101,
                f'__json:{{"fieldvalue":"{ROW_SENTINELS[0]}","links":[{{"n":"{ROW_SENTINELS[6]}","v":"{ROW_SENTINELS[7]}"}}]}}',
                ROW_SENTINELS[1],
                "",
                ROW_SENTINELS[3],
                ROW_SENTINELS[4],
                ROW_SENTINELS[5],
            ],
            [
                "102",
                '__json:{"fieldvalue":"","links":[]}',
                None,
                ROW_SENTINELS[2],
                " ",
                "",
                "",
            ],
        ],
        recordcount=2,
    )

    scenarios = []

    # 1. Success: one page, synthetic rows, output redaction and no files.
    proc, report, records, _ = run_probe(binary, {"callback_payload": success_payload}, docker_mode=docker_mode)
    assert proc.returncode == 0, (proc.returncode, report)
    assert_request_shape(records, "success")
    assert report["result"] == "ok" and report["error"] is None and report["anomalies"] == []
    assert report["requests"] == {
        "login_submit_posts": 1,
        "login_checkin_posts": 1,
        "shell_gets": 1,
        "callback_posts": 1,
    }
    structure = report["structure"]
    assert structure["header_count"] == 7
    assert [h["dbname"] for h in structure["headers"]] == [
        "id", "receiver", "mobile", "phone", "AllAddress", "zip", "DeliveryRemark"
    ]
    assert structure["headers"][0]["title"] == {
        "present": True,
        "length": len(HEADER_TITLE_SECRET),
    }
    assert HEADER_TITLE_SECRET not in json.dumps(report)
    assert structure["row_count"] == 2
    assert structure["row_lengths"] == {"7": 2}
    assert structure["page"]["recordcount"] == 2
    assert structure["page"]["pagesize"] == 500
    assert structure["page"]["pageindex"] == 1
    assert structure["page"]["pagecount"] == 1
    assert structure["id_column"]["duplicate_id_count"] == 0
    assert structure["id_column"]["nonzero_number_count"] == 1
    assert structure["id_column"]["nonzero_text_numeric_count"] == 1
    assert "__json" in structure["first_row_shapes"][1]["shape"]
    assert structure["default_candidate_columns"] == []
    assert structure["customer_supplier_candidate_columns"] == []
    scenarios.append("success")

    # 2. Empty result: stop immediately with exit 2.
    empty_payload = callback_json([], recordcount=0)
    proc, report, records, _ = run_probe(binary, {"callback_payload": empty_payload}, docker_mode=docker_mode)
    assert proc.returncode == 2, (proc.returncode, report)
    assert_request_shape(records, "empty")
    assert report["result"] == "empty" and report["anomalies"] == []
    assert report["structure"]["row_count"] == 0
    assert report["requests"]["callback_posts"] == 1
    scenarios.append("empty")

    # 3. Multi-page anomaly: stop after one callback, never fetch page 2.
    anomaly_rows = success_payload["rows"][:1]
    anomaly_payload = callback_json(anomaly_rows, recordcount=2, pagecount=2)
    proc, report, records, _ = run_probe(binary, {"callback_payload": anomaly_payload}, docker_mode=docker_mode)
    assert proc.returncode == 3, (proc.returncode, report)
    assert_request_shape(records, "multi_page_anomaly")
    assert report["result"] == "anomaly"
    assert "multi_page_response" in report["anomalies"]
    assert "recordcount_mismatch" in report["anomalies"]
    assert report["requests"]["callback_posts"] == 1
    scenarios.append("multi_page_anomaly")

    # 4. Redirect on shell GET: never follow, report fixed error, leak nothing.
    proc, report, records, _ = run_probe(
        binary,
        {
            "callback_payload": success_payload,
            "redirect_stage": "shell_get",
            "redirect_body": "REDIRECT_BODY_SECRET",
        },
        docker_mode=docker_mode,
    )
    assert proc.returncode == 6, (proc.returncode, report)
    assert len(records) == 3, f"redirect followed or extra requests: {len(records)}"
    assert all("should-not-follow-SECRET" not in r["path"] for r in records)
    assert report["result"] == "error"
    assert report["error"]["stage"] == "shell_get"
    assert report["error"]["code"] == "unexpected_http_status"
    assert report["error"]["http_status"] == 302
    assert report["requests"] == {
        "login_submit_posts": 1,
        "login_checkin_posts": 1,
        "shell_gets": 1,
        "callback_posts": 0,
    }
    assert "REDIRECT_BODY_SECRET" not in json.dumps(report)
    assert "should-not-follow-SECRET" not in json.dumps(report)
    scenarios.append("redirect_no_follow")

    # 5. Login rejection: stop immediately, no retry, no server body echo.
    proc, report, records, _ = run_probe(
        binary,
        {
            "callback_payload": success_payload,
            "login_submit": (
                200,
                '{"result":-1,"message":"LOGIN_REJECT_BODY_SECRET"}',
                [],
            ),
        },
        docker_mode=docker_mode,
    )
    assert proc.returncode == 7, (proc.returncode, report)
    assert len(records) == 1, f"login rejection retried: {len(records)}"
    assert report["error"]["stage"] == "login_submit"
    assert report["error"]["code"] == "login_rejected"
    assert report["requests"]["login_submit_posts"] == 1
    assert report["requests"]["login_checkin_posts"] == 0
    assert report["structure"] is None
    assert "LOGIN_REJECT_BODY_SECRET" not in json.dumps(report)
    scenarios.append("login_rejected_no_retry")

    # 6. Callback HTTP error with secret body: fixed error only, no body echo.
    proc, report, records, _ = run_probe(
        binary,
        {
            "callback_payload": success_payload,
            "callback_post": (500, "CALLBACK_HTTP_ERROR_BODY_SECRET", []),
        },
        docker_mode=docker_mode,
    )
    assert proc.returncode == 6, (proc.returncode, report)
    assert_request_shape(records, "callback_http_error")
    assert report["error"] == {
        "stage": "callback_post",
        "code": "unexpected_http_status",
        "http_status": 500,
    }
    assert "CALLBACK_HTTP_ERROR_BODY_SECRET" not in json.dumps(report)
    scenarios.append("callback_http_error_redaction")

    # 7. Callback invalid JSON with secret body: shape/parse error, no echo.
    proc, report, records, _ = run_probe(
        binary,
        {
            "callback_payload": success_payload,
            "callback_post": (200, "CALLBACK_INVALID_JSON_SECRET", []),
        },
        docker_mode=docker_mode,
    )
    assert proc.returncode == 7, (proc.returncode, report)
    assert_request_shape(records, "callback_invalid_json")
    assert report["error"] == {"stage": "callback_post", "code": "response_not_json"}
    assert "CALLBACK_INVALID_JSON_SECRET" not in json.dumps(report)
    scenarios.append("callback_invalid_json_redaction")

    # 8. Timeout: fake upstream stalls login; internal 10s timeout must fire
    # before outer 45s timeout, with one request only and no retry.
    proc, report, records, elapsed = run_probe(
        binary,
        {
            "callback_payload": success_payload,
            "login_submit_delay": 12,
        },
        docker_mode=docker_mode,
    )
    assert proc.returncode == 4, (proc.returncode, report)
    assert 9.0 <= elapsed < 20.0, f"timeout elapsed unexpected: {elapsed:.2f}s"
    assert len(records) == 1, f"timeout retried: {len(records)}"
    assert report["result"] == "timeout"
    assert report["error"] == {"stage": "login_submit", "code": "timeout"}
    assert report["requests"]["login_submit_posts"] == 1
    assert report["requests"]["login_checkin_posts"] == 0
    assert report["structure"] is None
    scenarios.append("timeout_internal")

    print(json.dumps({"tool": "loopback-verification", "passed": scenarios, "count": len(scenarios)}, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except AssertionError as exc:
        print(f"VERIFY FAILED: {exc}", file=sys.stderr)
        sys.exit(1)
