# sendaddresslist read-only probe

This is a standalone, one-shot Linux tool for the pending read-only evidence collection of the fixed test customer. It is not part of the bridge binary, Docker image, release package, or runtime configuration. It must not be copied to a production host or run against production until operations explicitly authorizes the maintenance window, the execution method, and the single additional Web login performed by this tool.

## Scope

The binary is deliberately fixed to this sequence:

1. Read only `ZB_BASE_URL`, `ZB_WEB_USER`, and `ZB_WEB_PASSWORD_FILE` (must be a readable regular file up to 4096 bytes; FIFOs, directories, devices, and oversized files fail closed with exit code `5` and zero requests).
2. Perform one Web login sequence: the two required login POSTs. Both responses must match a complete known auth object format (`{"result":...,"message":"..."}` or `{result:...,message:"..."}`). Any non-zero `result`, malformed/truncated response, invalid step-1 sign, ambiguous step-2 message (anything other than exact `"SYSA端登录成功"`), or missing/empty/expired step-2 `ZBCCSN` session cookie stops immediately with exit code `7`.
3. Perform exactly one `GET /SYSN/view/store/sent/sendaddresslist.ashx?company=5890`. The shell page must identify `listview.id == "MainList"` and `listview.keyfield == "id"` with a valid `GZ$` viewstate; otherwise stop immediately with exit code `7`.
4. Perform exactly one `POST /SYSN/view/store/sent/sendaddresslist.ashx?company=5890&jax=zb` for page 1 with page size `500`.
5. Stop. It never follows redirects, retries, re-logs in, fetches another page, requests another customer, writes to the ERP, listens on a socket, or persists a response.

The output is a fixed-whitelist JSON structural report only. All JSON keys and string values come from compile-time whitelists:

- Never emits the customer ID (`customer_id` / `5890`) in normal, empty, anomaly, error, timeout, or config-failure reports.
- Never emits dynamic top-level keys, page keys, header attribute keys, unknown `dbname` values, column titles, `__json:` cell keys, row values, raw HTML/JSON, cookies, ViewState, credentials, or upstream error bodies.
- Unknown top-level/page/header keys are reported only as counts and fixed JSON-type counts; unknown column `dbname` values are emitted as `"<unknown>"` and flagged as anomalies.
- Headers are validated on raw fields before redaction; page capacity (`rows.len() <= pagesize`, `recordcount <= pagesize`, `1 <= pagesize <= 500`) and primary keys (strict positive integers only; `0`, `0.0`, `1.5`, `-1`, `"00"`, `"01"`, non-numeric, blank, and duplicate IDs are flagged as anomalies) are strictly checked.

The process has a 30-second internal deadline starting at process entry (including config/file checks) and a 10-second per-request deadline. The external command must additionally keep `timeout -k 5 45`. Exit codes are `0` for a non-empty structurally valid one-page result, `2` for an empty result, `3` for a structural anomaly, `4` for timeout, `5` for local configuration, `6` for HTTP/request failure, and `7` for an invalid or rejected response.

## Build

The directory is a separate Cargo workspace and has its own locked dependency file. It is intentionally outside the root Cargo workspace and is not referenced by the bridge package.

Native check, unit test, and build:

```bash
cd tools/sendaddresslist-probe
cargo fmt --check
cargo test --locked --offline
cargo clippy --all-targets --locked --offline -- -D warnings
cargo build --release --locked --offline
```

Build a static Linux/amd64 binary from the repository root with Docker Buildx:

```bash
docker buildx build \
  --platform linux/amd64 \
  --output type=local,dest=/tmp/sendaddresslist-build \
  -f tools/sendaddresslist-probe/Dockerfile.linux-amd64 \
  .

file /tmp/sendaddresslist-build/sendaddresslist-probe
sha256sum /tmp/sendaddresslist-build/sendaddresslist-probe
```

The expected result is an `ELF 64-bit LSB pie executable, x86-64` that is `static-pie linked`. The Docker builder uses `rust:1.99-bookworm`, `musl-tools`, and the locked dependencies. The `scratch` stage contains only the executable.

## Offline verification

The verifier starts a synthetic HTTP server on loopback and never contacts the ERP. It checks exact request paths and counts, callback form fields, strict two-step auth rejection/ambiguity/malformed/cookie-isolation negative cases, fixed-whitelist output redaction across success/anomaly/config-error paths, strict `MainList`/header/pagesize/primary-key/FIFO/regular-file checks, redirect non-following, internal timeout, and the controlled execution command's install/digest failure, minimal environment, report review, outer timeout, and signal cleanup behavior:

```bash
python3 tools/sendaddresslist-probe/verify-loopback.py \
  /tmp/sendaddresslist-build/sendaddresslist-probe
```

On a non-Linux development host, run the same binary in an amd64 container:

```bash
python3 tools/sendaddresslist-probe/verify-loopback.py \
  /tmp/sendaddresslist-build/sendaddresslist-probe \
  --docker
```

The verifier uses only synthetic credentials, cookies, ViewState, row values, and response bodies.

## Controlled execution command

Only after operations grants a window (explicitly covering the single read-only Web login performed by this tool), confirms the approved SHA-256 digest of the artifact, and confirms the host-side path to the existing readable regular password file, run on the approved Linux/amd64 host:

```bash
set -euo pipefail
umask 077

PROBE_SRC='/approved/private/path/sendaddresslist-probe'
EXPECTED_SHA256='<approved-sha256>'
ZB_BASE_URL='http://<approved-zhibang-host>:<port>'
ZB_WEB_USER='<approved-read-only-bridge-account>'
ZB_WEB_PASSWORD_FILE='/approved/private/path/readonly-password'

workdir=""
probe=""
report=""
child=""
cleaned=0

cleanup() {
  if [ "$cleaned" -eq 1 ]; then
    return
  fi
  cleaned=1
  if [ -n "$child" ]; then
    kill -TERM "$child" 2>/dev/null || true
    wait "$child" 2>/dev/null || true
    child=""
  fi
  if [ -n "$workdir" ] && [ -d "$workdir" ]; then
    shred -u -- "$probe" "$report" 2>/dev/null || true
    rm -rf -- "$workdir"
  fi
}

on_signal() {
  local code="$1"
  trap - EXIT HUP INT QUIT TERM
  cleanup
  exit "$code"
}

trap cleanup EXIT
trap 'on_signal 129' HUP
trap 'on_signal 130' INT
trap 'on_signal 131' QUIT
trap 'on_signal 143' TERM

workdir="$(mktemp -d "${TMPDIR:-/tmp}/sendaddresslist-probe.XXXXXX")"
probe="${workdir}/sendaddresslist-probe"
report="${workdir}/report.json"

install -m 0700 -- "$PROBE_SRC" "$probe"
printf '%s  %s\n' "$EXPECTED_SHA256" "$probe" | sha256sum -c - >/dev/null

status=0
timeout -k 5 45 env -i \
  LC_ALL=C \
  ZB_BASE_URL="$ZB_BASE_URL" \
  ZB_WEB_USER="$ZB_WEB_USER" \
  ZB_WEB_PASSWORD_FILE="$ZB_WEB_PASSWORD_FILE" \
  "$probe" > "$report" &
child=$!
wait "$child" || status=$?
child=""

if [ -s "$report" ]; then
  cat -- "$report"
fi
exit "$status"
```

Key properties of this command:

- Creates a private `0700` unique directory via `mktemp -d` under `umask 077`; never writes to fixed `/tmp` paths.
- Installs with `0700` and verifies the SHA-256 digest of the installed copy before execution; any `install` or digest failure aborts immediately without executing any binary and cleans up the private directory.
- Runs the probe under `timeout -k 5 45` and `env -i` with only `LC_ALL=C`, `ZB_BASE_URL`, `ZB_WEB_USER`, and `ZB_WEB_PASSWORD_FILE` (no inherited proxy, save/api credentials, or unrelated host variables).
- Preserves the probe's exit status, prints the fixed-whitelist redacted report to stdout for controlled review, and reliably cleans up the child process, binary copy, report file, and private directory on normal exit, non-zero exit (with or without outer `set -e`), or `HUP`/`INT`/`QUIT`/`TERM` signals.

Do not substitute a normal customer ID, do not use this tool for contract reads/writes, and do not repeat after timeout or an ambiguous result without a new authorization decision.

## Not established by this tool

This one-customer, one-page probe cannot establish server-side `company` isolation, default-address semantics, non-empty contract snapshots, contract ownership, lock release, approval impact, write safety, or any safe restore path. An empty result is not evidence of isolation. It also does not validate the callback's real pagination beyond observing the first-page metadata. The production bridge therefore remains hard-disabled for these shipping-address operations.
