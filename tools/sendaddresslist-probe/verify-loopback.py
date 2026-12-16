#!/usr/bin/env python3
"""Loopback verification harness for the standalone read-only probe.

Runs the Linux/amd64 binary against an in-process fake Zhibang upstream bound to
127.0.0.1. All upstream values are synthetic. No real credentials or production
hosts are used.

Verifies:
- exact request counts, paths, cookies, and callback form fields;
- strict two-step authentication validation (rejects failure codes, negation
  substrings, ambiguous messages, malformed/truncated responses, invalid signs,
  plaintext confirmations, missing/empty/expired step-2 ZBCCSN cookies, and
  step-1 cookies masquerading as step-2 session cookies);
- fixed-whitelist JSON output redaction across success, anomaly, and config
  error paths (forbids customer_id, 5890, and all dynamic keys/values);
- strict shell page control validation (MainList + keyfield=id), raw header
  validation before redaction, page capacity checks, strict positive-integer
  primary key checks, and readable regular-file password checks (including FIFO
  rejection without blocking);
- redirect non-following, HTTP/JSON error redaction, internal timeout, and zero
  file creation by the probe;
- README controlled execution command: private unique directory, install/SHA-256
  failure never executes, minimal environment (env -i), preserved exit status,
  redacted report review on stdout, outer timeout retention, and reliable cleanup
  on normal exit, set -e, non-zero exit, and SIGTERM/SIGINT signals.

Pass `--docker` to run the Linux/amd64 binary inside a container when the host
cannot execute that ELF directly.
"""

import hashlib
import json
import os
import re
import shutil
import signal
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
DYNAMIC_KEY_SENTINELS = [
    "MOCK_TOP_KEY",
    "MOCK_PAGE_KEY",
    "MOCK_HEADER_KEY",
    "MOCK_DBNAME",
    "MOCK_ROW_KEY_13800000000",
    "MOCK_VALUE",
    "customer_id",
    "5890",
]
ALL_FORBIDDEN = (
    [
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
    ]
    + ROW_SENTINELS
    + DYNAMIC_KEY_SENTINELS
)

ALLOWED_JSON_KEYS = {
    # Envelope
    "tool",
    "version",
    "result",
    "requests",
    "error",
    "anomalies",
    "structure",
    # Requests
    "login_submit_posts",
    "login_checkin_posts",
    "shell_gets",
    "callback_posts",
    # Error
    "stage",
    "code",
    "http_status",
    # Structure top-level
    "top_level",
    "key_count",
    "known_keys",
    "headers",
    "page",
    "rows",
    "unknown_key_count",
    "unknown_key_type_counts",
    # Type counts
    "null",
    "bool",
    "number",
    "string",
    "array",
    "object",
    # Page
    "recordcount",
    "pagesize",
    "pageindex",
    "pagecount",
    # Headers
    "header_count",
    "index",
    "is_object",
    "dbname",
    "title_present",
    "title_length",
    "attr_count",
    "unknown_attr_count",
    "unknown_attr_type_counts",
    # Rows & cell schemas
    "row_count",
    "row_length_expected_count",
    "row_length_other_count",
    "row_cell_schemas",
    "shape_counts",
    "number_int",
    "number_float",
    "number_zero",
    "string_empty",
    "string_blank",
    "string_zero",
    "string_nonempty",
    "string_json_linkbox",
    "string_json_object",
    "string_json_other",
    "string_json_invalid",
    # ID column
    "id_column",
    "present",
    "empty_count",
    "zero_count",
    "nonzero_number_count",
    "nonzero_text_numeric_count",
    "other_type_count",
    "duplicate_id_count",
    "distinct_nonempty_id_count",
    # Candidate counters
    "default_candidate_count",
    "customer_supplier_candidate_count",
}

ALLOWED_JSON_STRINGS = {
    "zhibang-bridge-sendaddresslist-readonly-probe",
    "1.0.0",
    # Result enum
    "ok",
    "empty",
    "anomaly",
    "error",
    "timeout",
    # Stages
    "config",
    "login_submit",
    "login_checkin",
    "shell_get",
    "callback_post",
    "output",
    # Error codes
    "unexpected_args",
    "env_missing",
    "base_url_invalid",
    "password_file_unreadable",
    "password_file_not_regular",
    "password_file_too_large",
    "password_empty",
    "client_build_failed",
    "request_failed",
    "body_read_failed",
    "response_too_large",
    "unexpected_http_status",
    "response_invalid",
    "login_rejected",
    "sign_invalid",
    "login_not_confirmed",
    "no_session_cookie",
    "cookie_invalid",
    "session_invalid",
    "page_state_invalid",
    "response_not_json",
    "shape_invalid",
    "timeout",
    "serialize_failed",
    # Anomalies
    "empty_headers",
    "pageindex_echo_mismatch",
    "pagesize_out_of_range",
    "pagecount_invalid",
    "multi_page_response",
    "row_count_exceeds_pagesize",
    "row_count_exceeds_requested_page_size",
    "recordcount_exceeds_pagesize",
    "header_shape_invalid",
    "unknown_header_dbname",
    "duplicate_header_dbname",
    "missing_id_header",
    "missing_required_header",
    "row_column_count_mismatch",
    "recordcount_mismatch",
    "duplicate_id",
    "blank_id_rows",
    "id_column_unavailable",
    "id_cell_type_invalid",
    # JSON types
    "null",
    "bool",
    "number",
    "string",
    "array",
    "object",
    # Whitelisted dbnames & placeholders
    "id",
    "receiver",
    "mobile",
    "phone",
    "AllAddress",
    "zip",
    "DeliveryRemark",
    "<unknown>",
    "<empty>",
    "<missing>",
}


def assert_strict_whitelist_report(report, raw_output):
    for forbidden in ALL_FORBIDDEN:
        assert forbidden not in raw_output, f"redaction failure: leaked {forbidden!r}"

    def walk(node, path="$"):
        if isinstance(node, dict):
            for key, val in node.items():
                assert key in ALLOWED_JSON_KEYS, f"non-whitelisted key at {path}: {key!r}"
                walk(val, f"{path}.{key}")
        elif isinstance(node, list):
            for idx, item in enumerate(node):
                walk(item, f"{path}[{idx}]")
        elif isinstance(node, str):
            assert node in ALLOWED_JSON_STRINGS, f"non-whitelisted string at {path}: {node!r}"

    walk(report)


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


def shell_html(*, list_id="MainList", keyfield="id", include_hidden=True, include_model=True):
    listview = {}
    if list_id is not None:
        listview["id"] = list_id
    if keyfield is not None:
        listview["keyfield"] = keyfield
    if include_model:
        listview["viewstate"] = MODEL_VIEWSTATE
    init = {"listview": listview}
    hidden = ""
    if include_hidden:
        hidden_id = list_id if list_id is not None else "OtherList"
        hidden = f'<input name="__viewstate_lvw_{hidden_id}" value="{HIDDEN_VIEWSTATE}" />'
    return (
        "<html><script>window.PageInitParams[0]="
        + json.dumps(init, ensure_ascii=False)
        + ";</script>"
        + hidden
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

        delay = scenario.get(f"{stage}_delay")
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


def run_probe(
    binary,
    scenario,
    *,
    use_outer_timeout=True,
    docker_mode=False,
    password_mode="regular",
    password_bytes=None,
    env_overrides=None,
):
    server, thread = start_server(scenario)
    root = tempfile.mkdtemp(prefix="sendaddresslist-loopback-")
    pass_path = Path(root) / "password.txt"
    if password_mode == "regular":
        data = (SYNTH_PASSWORD + "\n").encode("utf-8") if password_bytes is None else password_bytes
        pass_path.write_bytes(data)
        os.chmod(pass_path, stat.S_IRUSR | stat.S_IWUSR)
    elif password_mode == "fifo":
        os.mkfifo(pass_path, 0o600)
    elif password_mode == "dir":
        pass_path.mkdir(mode=0o700)
    elif password_mode == "missing":
        pass
    else:
        raise ValueError(f"unknown password_mode: {password_mode}")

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
    if env_overrides:
        for k, v in env_overrides.items():
            if v is None:
                env.pop(k, None)
            else:
                env[k] = v

    if docker_mode:
        cmd = [
            "docker",
            "run",
            "--rm",
            "--pull",
            "never",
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
        ]
        for k, v in env.items():
            cmd += ["-e", f"{k}={v}"]
        cmd += ["--entrypoint", "/probe", "alpine:3.22"]
        if use_outer_timeout and shutil.which("timeout"):
            cmd = ["timeout", "-k", "5", "45"] + cmd
    else:
        cmd = []
        if use_outer_timeout:
            cmd += ["timeout", "-k", "5", "45"]
        cmd.append(str(binary))

    started = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=cwd,
            env=os.environ.copy() if docker_mode else env,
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
        shutil.rmtree(root, ignore_errors=True)
    assert not leftovers_cwd, f"probe created files in cwd: {leftovers_cwd}"
    assert not leftovers_tmp, f"probe created files in TMPDIR: {leftovers_tmp}"
    assert proc.stderr == "", f"unexpected stderr: {proc.stderr[:200]!r}"
    try:
        report = json.loads(proc.stdout)
    except Exception as exc:
        raise AssertionError(f"stdout not JSON: {exc}; stdout_head={proc.stdout[:200]!r}")
    assert_strict_whitelist_report(report, proc.stdout)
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

    submit_form = decode_form_body(records[0]["body"])
    assert set(submit_form) == {"__zbservices_endata"}
    checkin_form = decode_form_body(records[1]["body"])
    assert set(checkin_form) == {"sign", "loginUrl", "systemType", "__ajaxsign"}
    assert checkin_form["systemType"] == "1"
    assert checkin_form["__ajaxsign"] == "1"
    assert checkin_form["loginUrl"].endswith("/sysn/view/init/login.ashx")


def read_positive_pid(marker, *, timeout=5.0):
    deadline = time.monotonic() + timeout
    last = ""
    while time.monotonic() < deadline:
        try:
            raw = marker.read_text(encoding="utf-8").strip()
            last = raw
            pid = int(raw)
            if pid > 0:
                return pid
        except (FileNotFoundError, ValueError):
            pass
        time.sleep(0.02)
    raise AssertionError(f"marker did not contain a positive PID: {marker}={last!r}")


def extract_readme_command():
    readme = (Path(__file__).resolve().parent / "README.md").read_text(encoding="utf-8")
    marker = "## Controlled execution command"
    idx = readme.index(marker)
    section = readme[idx:]
    match = re.search(r"```bash\n(.*?)\n```", section, re.DOTALL)
    assert match is not None, "Controlled execution command bash block not found in README.md"
    return match.group(1)


def verify_readme_command(*, docker_mode=False):
    recipe_template = extract_readme_command()
    assert "timeout -k 5 45" in recipe_template, "outer timeout missing from README command"
    assert "mktemp -d" in recipe_template, "private mktemp directory missing from README command"
    assert "sha256sum -c" in recipe_template, "SHA-256 verification missing from README command"
    assert "env -i" in recipe_template, "minimal env -i missing from README command"

    if docker_mode:
        # Run the Linux bash command tests inside an offline Linux/amd64 container.
        script = r"""
import hashlib, os, signal, subprocess, tempfile, time
from pathlib import Path

recipe_template = Path("/recipe.sh").read_text(encoding="utf-8")

def read_positive_pid(marker, *, timeout=5.0):
    deadline = time.monotonic() + timeout
    last = ""
    while time.monotonic() < deadline:
        try:
            raw = marker.read_text(encoding="utf-8").strip()
            last = raw
            pid = int(raw)
            if pid > 0:
                return pid
        except (FileNotFoundError, ValueError):
            pass
        time.sleep(0.02)
    raise AssertionError(f"marker did not contain a positive PID: {marker}={last!r}")

def render(src, digest, recipe=recipe_template):
    r = recipe
    r = r.replace("/approved/private/path/sendaddresslist-probe", str(src))
    r = r.replace("<approved-sha256>", digest)
    r = r.replace("http://<approved-zhibang-host>:<port>", "http://127.0.0.1:1")
    r = r.replace("<approved-read-only-bridge-account>", "MOCK")
    r = r.replace("/approved/private/path/readonly-password", "/tmp/MOCK")
    return r

def run_all():
    with tempfile.TemporaryDirectory(prefix="zb-wrap-suite-") as root:
        root_p = Path(root)
        tmp_box = root_p / "tmpbox"
        tmp_box.mkdir(mode=0o700)
        stub = root_p / "stub-probe"
        ran_marker = root_p / "stub-ran"
        stub.write_text(
            "#!/bin/sh\n"
            f"echo ran > '{ran_marker}'\n"
            'if [ -n "${SYNTH_UNRELATED:-}" ]; then echo inherited >&2; fi\n'
            'if [ -n "${HTTP_PROXY:-}" ]; then echo proxy_inherited >&2; fi\n'
            'echo \'{"result":"empty","report":"redacted-ok"}\'\n'
            "exit 2\n",
            encoding="utf-8",
        )
        stub.chmod(0o700)
        good_digest = hashlib.sha256(stub.read_bytes()).hexdigest()

        base_env = {
            "PATH": "/usr/bin:/bin",
            "TMPDIR": str(tmp_box),
            "SYNTH_UNRELATED": "MOCK",
            "HTTP_PROXY": "http://127.0.0.1:9",
        }

        # 1. Plain bash and set -e: non-zero exit 2 preserved, minimal env, report shown, clean tmpbox
        for mode in ("plain", "errexit"):
            ran_marker.unlink(missing_ok=True)
            cmd = ("set -e\n" if mode == "errexit" else "") + render(stub, good_digest)
            proc = subprocess.run(["/bin/bash", "-c", cmd], env=base_env, capture_output=True, text=True, timeout=15)
            assert proc.returncode == 2, (mode, proc.returncode, proc.stderr)
            assert "inherited" not in proc.stderr, (mode, proc.stderr)
            assert '"redacted-ok"' in proc.stdout, (mode, proc.stdout)
            assert ran_marker.exists(), mode
            assert list(tmp_box.iterdir()) == [], (mode, list(tmp_box.iterdir()))

        # 2. SHA-256 mismatch: must fail and NEVER run stub, clean tmpbox
        ran_marker.unlink(missing_ok=True)
        bad_digest = "0" * 64
        proc = subprocess.run(["/bin/bash", "-c", render(stub, bad_digest)], env=base_env, capture_output=True, text=True, timeout=15)
        assert proc.returncode != 0
        assert not ran_marker.exists(), "stub executed despite SHA-256 mismatch!"
        assert proc.stdout == ""
        assert list(tmp_box.iterdir()) == [], list(tmp_box.iterdir())

        # 3. Failed install (missing source): must fail and NEVER run stub, clean tmpbox
        ran_marker.unlink(missing_ok=True)
        missing_src = root_p / "does-not-exist"
        proc = subprocess.run(["/bin/bash", "-c", render(missing_src, good_digest)], env=base_env, capture_output=True, text=True, timeout=15)
        assert proc.returncode != 0
        assert not ran_marker.exists(), "stub executed despite install failure!"
        assert proc.stdout == ""
        assert list(tmp_box.iterdir()) == [], list(tmp_box.iterdir())

        # 4. Signal cleanup (SIGTERM & SIGINT): kills running probe and cleans private dir
        sleep_stub = root_p / "sleep-probe"
        started_marker = root_p / "sleep-started"
        sleep_stub.write_text(
            "#!/bin/sh\n"
            f"echo $$ > '{started_marker}'\n"
            "exec /bin/sleep 30\n",
            encoding="utf-8",
        )
        sleep_stub.chmod(0o700)
        sleep_digest = hashlib.sha256(sleep_stub.read_bytes()).hexdigest()
        for sig, expected_rc in ((signal.SIGTERM, 143), (signal.SIGINT, 130)):
            started_marker.unlink(missing_ok=True)
            child = subprocess.Popen(["/bin/bash", "-c", render(sleep_stub, sleep_digest)], env=base_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            stub_pid = read_positive_pid(started_marker)
            child.send_signal(sig)
            out, err = child.communicate(timeout=10)
            assert child.returncode == expected_rc, (sig, child.returncode, err)
            time.sleep(0.1)
            assert not Path(f"/proc/{stub_pid}").exists(), f"stub pid {stub_pid} survived {sig}"
            assert list(tmp_box.iterdir()) == [], (sig, list(tmp_box.iterdir()))

        # 5. Outer timeout cleanup (shortened from 45s to 1s for fast offline test)
        short_recipe = recipe_template.replace("timeout -k 5 45", "timeout -k 1 1")
        started_marker.unlink(missing_ok=True)
        proc = subprocess.run(["/bin/bash", "-c", render(sleep_stub, sleep_digest, short_recipe)], env=base_env, capture_output=True, text=True, timeout=10)
        assert proc.returncode == 124, (proc.returncode, proc.stderr)
        assert list(tmp_box.iterdir()) == [], list(tmp_box.iterdir())

run_all()
print("wrapper-ok")
"""
        with tempfile.TemporaryDirectory(prefix="zb-wrap-docker-") as host_dir:
            recipe_file = Path(host_dir) / "recipe.sh"
            script_file = Path(host_dir) / "test_wrap.py"
            recipe_file.write_text(recipe_template, encoding="utf-8")
            script_file.write_text(script, encoding="utf-8")
            proc = subprocess.run(
                [
                    "docker",
                    "run",
                    "--rm",
                    "--pull",
                    "never",
                    "--network",
                    "none",
                    "--platform",
                    "linux/amd64",
                    "-v",
                    f"{recipe_file}:/recipe.sh:ro",
                    "-v",
                    f"{script_file}:/test_wrap.py:ro",
                    "rust:1.99-bookworm",
                    "python3",
                    "-B",
                    "/test_wrap.py",
                ],
                capture_output=True,
                text=True,
                timeout=45,
            )
            assert proc.returncode == 0 and "wrapper-ok" in proc.stdout, (
                proc.returncode,
                proc.stdout,
                proc.stderr,
            )
        return

    # Native Linux path (runs directly inside isolated offline containers as well).
    def render(src, digest, recipe=recipe_template):
        r = recipe
        r = r.replace("/approved/private/path/sendaddresslist-probe", str(src))
        r = r.replace("<approved-sha256>", digest)
        r = r.replace("http://<approved-zhibang-host>:<port>", "http://127.0.0.1:1")
        r = r.replace("<approved-read-only-bridge-account>", "MOCK")
        r = r.replace("/approved/private/path/readonly-password", "/tmp/MOCK")
        return r

    with tempfile.TemporaryDirectory(prefix="zb-wrap-suite-") as root:
        root_p = Path(root)
        tmp_box = root_p / "tmpbox"
        tmp_box.mkdir(mode=0o700)
        stub = root_p / "stub-probe"
        ran_marker = root_p / "stub-ran"
        stub.write_text(
            "#!/bin/sh\n"
            f"echo ran > '{ran_marker}'\n"
            'if [ -n "${SYNTH_UNRELATED:-}" ]; then echo inherited >&2; fi\n'
            'if [ -n "${HTTP_PROXY:-}" ]; then echo proxy_inherited >&2; fi\n'
            'echo \'{"result":"empty","report":"redacted-ok"}\'\n'
            "exit 2\n",
            encoding="utf-8",
        )
        stub.chmod(0o700)
        good_digest = hashlib.sha256(stub.read_bytes()).hexdigest()

        base_env = {
            "PATH": "/usr/bin:/bin",
            "TMPDIR": str(tmp_box),
            "SYNTH_UNRELATED": "MOCK",
            "HTTP_PROXY": "http://127.0.0.1:9",
        }

        for mode in ("plain", "errexit"):
            ran_marker.unlink(missing_ok=True)
            cmd = ("set -e\n" if mode == "errexit" else "") + render(stub, good_digest)
            proc = subprocess.run(["/bin/bash", "-c", cmd], env=base_env, capture_output=True, text=True, timeout=15)
            assert proc.returncode == 2, (mode, proc.returncode, proc.stderr)
            assert "inherited" not in proc.stderr, (mode, proc.stderr)
            assert '"redacted-ok"' in proc.stdout, (mode, proc.stdout)
            assert ran_marker.exists(), mode
            assert list(tmp_box.iterdir()) == [], (mode, list(tmp_box.iterdir()))

        ran_marker.unlink(missing_ok=True)
        bad_digest = "0" * 64
        proc = subprocess.run(["/bin/bash", "-c", render(stub, bad_digest)], env=base_env, capture_output=True, text=True, timeout=15)
        assert proc.returncode != 0
        assert not ran_marker.exists(), "stub executed despite SHA-256 mismatch!"
        assert proc.stdout == ""
        assert list(tmp_box.iterdir()) == [], list(tmp_box.iterdir())

        ran_marker.unlink(missing_ok=True)
        missing_src = root_p / "does-not-exist"
        proc = subprocess.run(["/bin/bash", "-c", render(missing_src, good_digest)], env=base_env, capture_output=True, text=True, timeout=15)
        assert proc.returncode != 0
        assert not ran_marker.exists(), "stub executed despite install failure!"
        assert proc.stdout == ""
        assert list(tmp_box.iterdir()) == [], list(tmp_box.iterdir())

        sleep_stub = root_p / "sleep-probe"
        started_marker = root_p / "sleep-started"
        sleep_stub.write_text(
            "#!/bin/sh\n"
            f"echo $$ > '{started_marker}'\n"
            "exec /bin/sleep 30\n",
            encoding="utf-8",
        )
        sleep_stub.chmod(0o700)
        sleep_digest = hashlib.sha256(sleep_stub.read_bytes()).hexdigest()
        for sig, expected_rc in ((signal.SIGTERM, 143), (signal.SIGINT, 130)):
            started_marker.unlink(missing_ok=True)
            child = subprocess.Popen(
                ["/bin/bash", "-c", render(sleep_stub, sleep_digest)],
                env=base_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            stub_pid = read_positive_pid(started_marker)
            child.send_signal(sig)
            _, err = child.communicate(timeout=10)
            assert child.returncode == expected_rc, (sig, child.returncode, err)
            time.sleep(0.1)
            if Path("/proc").is_dir():
                assert not Path(f"/proc/{stub_pid}").exists(), f"stub pid {stub_pid} survived {sig}"
            assert list(tmp_box.iterdir()) == [], (sig, list(tmp_box.iterdir()))

        short_recipe = recipe_template.replace("timeout -k 5 45", "timeout -k 1 1")
        started_marker.unlink(missing_ok=True)
        proc = subprocess.run(
            ["/bin/bash", "-c", render(sleep_stub, sleep_digest, short_recipe)],
            env=base_env,
            capture_output=True,
            text=True,
            timeout=10,
        )
        assert proc.returncode == 124, (proc.returncode, proc.stderr)
        assert list(tmp_box.iterdir()) == [], list(tmp_box.iterdir())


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

    # 1. Success: one page, synthetic rows, fixed-whitelist redaction, no customer_id, no files.
    proc, report, records, _ = run_probe(binary, {"callback_payload": success_payload}, docker_mode=docker_mode)
    assert proc.returncode == 0, (proc.returncode, report)
    assert_request_shape(records, "success")
    assert "customer_id" not in report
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
        "id",
        "receiver",
        "mobile",
        "phone",
        "AllAddress",
        "zip",
        "DeliveryRemark",
    ]
    assert structure["headers"][0]["title_present"] is True
    assert structure["headers"][0]["title_length"] == len(HEADER_TITLE_SECRET)
    assert structure["top_level"]["key_count"] == 4
    assert structure["top_level"]["unknown_key_count"] == 1
    assert structure["top_level"]["unknown_key_type_counts"]["string"] == 1
    assert structure["page"]["key_count"] == 6
    assert structure["page"]["unknown_key_count"] == 0
    assert structure["row_count"] == 2
    assert structure["row_length_expected_count"] == 2
    assert structure["row_length_other_count"] == 0
    assert structure["row_cell_schemas"][1]["shape_counts"]["string_json_linkbox"] == 2
    assert structure["id_column"]["duplicate_id_count"] == 0
    assert structure["id_column"]["nonzero_number_count"] == 1
    assert structure["id_column"]["nonzero_text_numeric_count"] == 1
    assert structure["default_candidate_count"] == 0
    assert structure["customer_supplier_candidate_count"] == 0
    scenarios.append("success")

    # 2. Empty result (pagecount=1 and pagecount=0): stop immediately with exit 2.
    for pc in (1, 0):
        empty_payload = callback_json([], recordcount=0, pagecount=pc)
        proc, report, records, _ = run_probe(binary, {"callback_payload": empty_payload}, docker_mode=docker_mode)
        assert proc.returncode == 2, (pc, proc.returncode, report)
        assert_request_shape(records, f"empty_pc_{pc}")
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
    assert report["error"] == {"stage": "shell_get", "code": "unexpected_http_status", "http_status": 302}
    assert "REDIRECT_BODY_SECRET" not in json.dumps(report)
    scenarios.append("redirect_no_follow")

    # 5. P1-1: Step 1 complete unquoted-key format accepted; rejection/malformed/ambiguous stopped at 1 request.
    proc, report, records, _ = run_probe(
        binary,
        {
            "callback_payload": success_payload,
            "login_submit": (200, f'{{result:0,message:"{SIGN}"}}', [("Set-Cookie", COOKIE_FIRST + "; Path=/")]),
        },
        docker_mode=docker_mode,
    )
    assert proc.returncode == 0 and len(records) == 4, (proc.returncode, report)
    scenarios.append("login_submit_complete_unquoted_ok")

    for name, body, expected_code in [
        ("login_rejected_no_retry", '{"result":-1,"message":"LOGIN_REJECT_BODY_SECRET"}', "login_rejected"),
        ("login_submit_malformed_sign", '{result:0,message:"' + SIGN, "response_invalid"),
        ("login_submit_trailing_garbage", json.dumps({"result": 0, "message": SIGN}) + " trailing", "response_invalid"),
        ("login_submit_extra_field", json.dumps({"result": 0, "message": SIGN, "extra": 1}), "response_invalid"),
        ("login_submit_text_as_sign", json.dumps({"result": 0, "message": "未登录成功"}), "sign_invalid"),
    ]:
        proc, report, records, _ = run_probe(
            binary,
            {
                "callback_payload": success_payload,
                "login_submit": (200, body, [("Set-Cookie", COOKIE_FIRST + "; Path=/")]),
            },
            docker_mode=docker_mode,
        )
        assert proc.returncode == 7, (name, proc.returncode, report)
        assert len(records) == 1, (name, len(records))
        assert report["error"] == {"stage": "login_submit", "code": expected_code}, (name, report)
        assert "LOGIN_REJECT_BODY_SECRET" not in json.dumps(report)
        scenarios.append(name)

    # 6. P1-1: Step 2 rejection, negation substring, ambiguity, plaintext, missing/cleared/step1-only cookie.
    for name, step1_override, step2_override, expected_code in [
        (
            "checkin_expired_cookie_no_query",
            None,
            (200, '{"result":0,"message":"SYSA端登录成功"}', [("Set-Cookie", "ZBCCSN=mock; Expires=Wed, 09 Jun 2021 10:18:14 GMT; Path=/")]),
            "no_session_cookie",
        ),
        (
            "checkin_quoted_empty_cookie_no_query",
            None,
            (200, '{"result":0,"message":"SYSA端登录成功"}', [("Set-Cookie", 'ZBCCSN=""; Path=/')]),
            "cookie_invalid",
        ),
        (
            "checkin_quoted_whitespace_cookie_no_query",
            None,
            (200, '{"result":0,"message":"SYSA端登录成功"}', [("Set-Cookie", 'ZBCCSN="   "; Path=/')]),
            "cookie_invalid",
        ),
        (
            "checkin_max_age_overrides_past_expires_ok",
            None,
            (
                200,
                '{"result":0,"message":"SYSA端登录成功"}',
                [("Set-Cookie", "ZBCCSN=FRESH_MAXAGE; Expires=Wed, 09 Jun 2021 10:18:14 GMT; Max-Age=120; Path=/")],
            ),
            None,
        ),
        (
            "checkin_max_age_zero_overrides_future_expires_no_query",
            None,
            (
                200,
                '{"result":0,"message":"SYSA端登录成功"}',
                [("Set-Cookie", "ZBCCSN=DEAD_MAXAGE; Expires=Wed, 09 Jun 2099 10:18:14 GMT; Max-Age=0; Path=/")],
            ),
            "no_session_cookie",
        ),
        (
            "checkin_conflicting_same_response_delete_no_query",
            None,
            (
                200,
                '{"result":0,"message":"SYSA端登录成功"}',
                [
                    ("Set-Cookie", "ZBCCSN=TEMP; Path=/"),
                    ("Set-Cookie", "ZBCCSN=; Max-Age=0; Path=/"),
                ],
            ),
            "no_session_cookie",
        ),
        (
            "checkin_future_cookie_valid_query",
            None,
            (200, '{"result":0,"message":"SYSA端登录成功"}', [("Set-Cookie", "ZBCCSN=FRESH_FUTURE; Expires=Wed, 09 Jun 2099 10:18:14 GMT; Path=/")]),
            None,
        ),
        (
            "checkin_conflict_negation_no_query",
            None,
            (200, '{"result":-1,"message":"未登录成功"}', []),
            "login_not_confirmed",
        ),
        (
            "checkin_ambiguous_message_no_query",
            None,
            (200, '{"result":0,"message":"登录成功"}', [("Set-Cookie", COOKIE_SECOND + "; Path=/")]),
            "login_not_confirmed",
        ),
        (
            "checkin_plaintext_no_query",
            None,
            (200, "SYSA端登录成功", [("Set-Cookie", COOKIE_SECOND + "; Path=/")]),
            "response_invalid",
        ),
        (
            "checkin_no_cookie_step1_cannot_satisfy",
            (
                200,
                json.dumps({"result": 0, "message": SIGN}),
                [("Set-Cookie", COOKIE_FIRST + "; Path=/"), ("Set-Cookie", COOKIE_SECOND + "; Path=/")],
            ),
            (200, '{"result":0,"message":"SYSA端登录成功"}', []),
            "no_session_cookie",
        ),
        (
            "checkin_cleared_cookie_no_query",
            None,
            (200, '{"result":0,"message":"SYSA端登录成功"}', [("Set-Cookie", "ZBCCSN=; Path=/; Max-Age=0")]),
            "no_session_cookie",
        ),
        (
            "checkin_non_session_cookie_no_query",
            None,
            (200, '{"result":0,"message":"SYSA端登录成功"}', [("Set-Cookie", "OTHER=1; Path=/")]),
            "no_session_cookie",
        ),
    ]:
        scen = {"callback_payload": success_payload, "login_checkin": step2_override}
        if step1_override is not None:
            scen["login_submit"] = step1_override
        proc, report, records, _ = run_probe(binary, scen, docker_mode=docker_mode)
        if expected_code is None:
            assert proc.returncode == 0, (name, proc.returncode, report)
            assert len(records) == 4 and report["requests"]["shell_gets"] == 1, (name, len(records), report)
            assert "ZBCCSN=" in records[2]["headers"].get("cookie", ""), records[2]
        else:
            assert proc.returncode == 7, (name, proc.returncode, report)
            assert len(records) == 2 and report["requests"]["shell_gets"] == 0, (name, len(records), report)
            assert report["error"] == {"stage": "login_checkin", "code": expected_code}, (name, report)
        scenarios.append(name)

    # Session state is revalidated before every request and after every response.
    for name, scenario in [
        (
            "shell_short_cookie_expiry_no_callback",
            {
                "callback_payload": success_payload,
                "login_checkin": (200, '{"result":0,"message":"SYSA端登录成功"}', [("Set-Cookie", "ZBCCSN=mock; Max-Age=1")]),
                "shell_get_delay": 2,
            },
        ),
        (
            "shell_session_deletion_no_callback",
            {
                "callback_payload": success_payload,
                "shell_get": (200, shell_html(), [("Set-Cookie", "ZBCCSN=; Max-Age=0; Path=/")]),
            },
        ),
    ]:
        proc, report, records, _ = run_probe(binary, scenario, docker_mode=docker_mode)
        assert proc.returncode == 7, (name, proc.returncode, report)
        assert len(records) == 3 and report["requests"]["callback_posts"] == 0, (name, len(records), report)
        assert report["error"]["stage"] == "shell_get", (name, report)
        assert report["error"]["code"] == "session_invalid", (name, report)
        scenarios.append(name)

    # 7. P1-2: Fixed-whitelist redaction on success, anomaly, and config-error paths.
    leak_ok = callback_json(
        [[1, '__json:{"MOCK_ROW_KEY_13800000000":"MOCK_VALUE"}', "", "", "", "", ""]],
        recordcount=1,
    )
    leak_ok["MOCK_TOP_KEY"] = 1
    leak_ok["page"]["MOCK_PAGE_KEY"] = 2
    leak_ok["headers"][1]["MOCK_HEADER_KEY"] = "MOCK_VALUE"
    proc, report, records, _ = run_probe(binary, {"callback_payload": leak_ok}, docker_mode=docker_mode)
    assert proc.returncode == 0, (proc.returncode, report)
    assert report["structure"]["top_level"]["unknown_key_count"] == 2
    assert report["structure"]["page"]["unknown_key_count"] == 1
    assert report["structure"]["headers"][1]["unknown_attr_count"] == 1
    assert report["structure"]["row_cell_schemas"][1]["shape_counts"]["string_json_object"] == 1
    scenarios.append("redaction_dynamic_keys_ok")

    leak_anomaly = callback_json(
        [[1, '__json:{"MOCK_ROW_KEY_13800000000":"MOCK_VALUE"}', "", "", "", "", ""]],
        recordcount=1,
    )
    leak_anomaly["MOCK_TOP_KEY"] = 1
    leak_anomaly["page"]["MOCK_PAGE_KEY"] = 2
    leak_anomaly["headers"][1]["MOCK_HEADER_KEY"] = ""
    leak_anomaly["headers"][2]["dbname"] = "MOCK_DBNAME"
    proc, report, records, _ = run_probe(binary, {"callback_payload": leak_anomaly}, docker_mode=docker_mode)
    assert proc.returncode == 3, (proc.returncode, report)
    assert "unknown_header_dbname" in report["anomalies"]
    assert report["structure"]["headers"][2]["dbname"] == "<unknown>"
    scenarios.append("redaction_dynamic_keys_anomaly")

    proc, report, records, _ = run_probe(
        binary,
        {"callback_payload": success_payload},
        docker_mode=docker_mode,
        password_mode="missing",
    )
    assert proc.returncode == 5 and len(records) == 0, (proc.returncode, len(records), report)
    assert report["error"] == {"stage": "config", "code": "password_file_unreadable"}
    scenarios.append("redaction_config_error")

    # 8. P2-1: Strict shell control (MainList + keyfield=id), raw header, pagesize, and primary key checks.
    for name, html in [
        ("shell_wrong_list_otherlist", shell_html(list_id="OtherList")),
        ("shell_missing_list_id_fallback_blocked", shell_html(list_id=None)),
        ("shell_wrong_keyfield", shell_html(keyfield="ord")),
        ("shell_missing_keyfield", shell_html(keyfield=None)),
    ]:
        proc, report, records, _ = run_probe(
            binary,
            {"callback_payload": success_payload, "shell_get": (200, html, [])},
            docker_mode=docker_mode,
        )
        assert proc.returncode == 7, (name, proc.returncode, report)
        assert len(records) == 3 and report["requests"]["callback_posts"] == 0, (name, len(records), report)
        assert report["error"] == {"stage": "shell_get", "code": "page_state_invalid"}
        scenarios.append(name)

    empty_dbname = callback_json([[1, "a", "", "", "", "", ""]], recordcount=1)
    empty_dbname["headers"][2]["dbname"] = ""
    proc, report, _, _ = run_probe(binary, {"callback_payload": empty_dbname}, docker_mode=docker_mode)
    assert proc.returncode == 3 and "header_shape_invalid" in report["anomalies"], (proc.returncode, report)
    assert report["structure"]["headers"][2]["dbname"] == "<empty>"
    scenarios.append("header_empty_dbname")

    dup_dbname = callback_json([[1, "a", "", "", "", "", ""]], recordcount=1)
    dup_dbname["headers"][3]["dbname"] = "mobile"
    proc, report, _, _ = run_probe(binary, {"callback_payload": dup_dbname}, docker_mode=docker_mode)
    assert proc.returncode == 3 and "duplicate_header_dbname" in report["anomalies"], (proc.returncode, report)
    scenarios.append("header_duplicate_dbname")

    oversize = callback_json([[1, "a", "", "", "", "", ""], [2, "b", "", "", "", "", ""]], recordcount=2, pagesize=1)
    proc, report, _, _ = run_probe(binary, {"callback_payload": oversize}, docker_mode=docker_mode)
    assert proc.returncode == 3 and "row_count_exceeds_pagesize" in report["anomalies"], (proc.returncode, report)
    scenarios.append("page_oversize_rows")

    for bad_id in [-1, 0, 0.0, 1.0, 1.5, "0", "00", "01", " 1 ", "foo", None, ""]:
        payload = callback_json([[bad_id, "a", "", "", "", "", ""]], recordcount=1)
        proc, report, _, _ = run_probe(binary, {"callback_payload": payload}, docker_mode=docker_mode)
        assert proc.returncode == 3, (bad_id, proc.returncode, report)
        idc = report["structure"]["id_column"]
        assert idc["nonzero_number_count"] == 0 and idc["nonzero_text_numeric_count"] == 0, (bad_id, idc)
    dup_id_payload = callback_json([[101, "a", "", "", "", "", ""], ["101", "b", "", "", "", "", ""]], recordcount=2)
    proc, report, _, _ = run_probe(binary, {"callback_payload": dup_id_payload}, docker_mode=docker_mode)
    assert proc.returncode == 3 and "duplicate_id" in report["anomalies"], (proc.returncode, report)
    scenarios.append("id_strict_positive_integer")

    # 9. P2-2: Password file limited to readable regular file (FIFO does not hang!).
    proc, report, records, elapsed = run_probe(
        binary,
        {"callback_payload": success_payload},
        docker_mode=docker_mode,
        password_mode="fifo",
    )
    assert proc.returncode == 5 and len(records) == 0, (proc.returncode, len(records), report)
    assert elapsed < 5.0, f"FIFO password check blocked for {elapsed:.2f}s"
    assert report["error"] == {"stage": "config", "code": "password_file_not_regular"}
    scenarios.append("password_file_fifo_rejected")

    proc, report, records, _ = run_probe(
        binary,
        {"callback_payload": success_payload},
        docker_mode=docker_mode,
        password_mode="dir",
    )
    assert proc.returncode == 5 and len(records) == 0
    assert report["error"] == {"stage": "config", "code": "password_file_not_regular"}
    scenarios.append("password_file_dir_rejected")

    proc, report, records, _ = run_probe(
        binary,
        {"callback_payload": success_payload},
        docker_mode=docker_mode,
        password_bytes=b"x" * 5000,
    )
    assert proc.returncode == 5 and len(records) == 0
    assert report["error"] == {"stage": "config", "code": "password_file_too_large"}
    scenarios.append("password_file_too_large_rejected")

    # 10. Callback HTTP error & invalid JSON with secret body: fixed error only, no body echo.
    proc, report, records, _ = run_probe(
        binary,
        {"callback_payload": success_payload, "callback_post": (500, "CALLBACK_HTTP_ERROR_BODY_SECRET", [])},
        docker_mode=docker_mode,
    )
    assert proc.returncode == 6 and len(records) == 4
    assert report["error"] == {"stage": "callback_post", "code": "unexpected_http_status", "http_status": 500}
    assert "CALLBACK_HTTP_ERROR_BODY_SECRET" not in json.dumps(report)
    scenarios.append("callback_http_error_redaction")

    proc, report, records, _ = run_probe(
        binary,
        {"callback_payload": success_payload, "callback_post": (200, "CALLBACK_INVALID_JSON_SECRET", [])},
        docker_mode=docker_mode,
    )
    assert proc.returncode == 7 and len(records) == 4
    assert report["error"] == {"stage": "callback_post", "code": "response_not_json"}
    assert "CALLBACK_INVALID_JSON_SECRET" not in json.dumps(report)
    scenarios.append("callback_invalid_json_redaction")

    # 11. Internal timeout: fake upstream stalls login; 10s internal budget fires before outer 45s.
    proc, report, records, elapsed = run_probe(
        binary,
        {"callback_payload": success_payload, "login_submit_delay": 12},
        docker_mode=docker_mode,
    )
    assert proc.returncode == 4, (proc.returncode, report)
    assert 9.0 <= elapsed < 20.0, f"timeout elapsed unexpected: {elapsed:.2f}s"
    assert len(records) == 1
    assert report["result"] == "timeout"
    assert report["error"] == {"stage": "login_submit", "code": "timeout"}
    scenarios.append("timeout_internal")

    # 12. P1-3: README controlled execution command failure, minimal env, outer timeout, and signal cleanup.
    verify_readme_command(docker_mode=docker_mode)
    scenarios.append("readme_command_install_sha256_signal_cleanup")

    print(
        json.dumps(
            {"tool": "loopback-verification", "passed": scenarios, "count": len(scenarios)},
            ensure_ascii=False,
        )
    )
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except AssertionError as exc:
        print(f"VERIFY FAILED: {exc}", file=sys.stderr)
        sys.exit(1)
