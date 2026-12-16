# sendaddresslist read-only probe

This is a standalone, one-shot Linux tool for the pending read-only evidence collection of customer `5890`. It is not part of the bridge binary, Docker image, release package, or runtime configuration. It must not be copied to a production host or run against production until operations explicitly authorizes the maintenance window and execution method.

## Scope

The binary is deliberately fixed to this sequence:

1. Read only `ZB_BASE_URL`, `ZB_WEB_USER`, and `ZB_WEB_PASSWORD_FILE`.
2. Perform one Web login sequence: the two required login POSTs.
3. Perform exactly one `GET /SYSN/view/store/sent/sendaddresslist.ashx?company=5890`.
4. Perform exactly one `POST /SYSN/view/store/sent/sendaddresslist.ashx?company=5890&jax=zb` for page 1 with the page size `500`.
5. Stop. It never follows redirects, retries, re-logs in, fetches another page, requests another customer, writes to the ERP, listens on a socket, or persists a response.

The output is a JSON structural report only. It contains request counts, response key/type shapes, column `dbname` values, column title presence/length, cell shape classes, page counters, and primary-key counts. It does not contain row values, raw HTML/JSON, cookies, ViewState, credentials, or upstream error bodies. Errors are fixed stage/code/status values.

The process has a 30-second internal deadline and a 10-second per-request deadline. The external command must additionally use `timeout -k 5 45`. Exit codes are `0` for a non-empty structurally valid one-page result, `2` for an empty result, `3` for a structural anomaly, `4` for timeout, `5` for local configuration, `6` for HTTP/request failure, and `7` for an invalid or rejected response.

## Build

The directory is a separate Cargo workspace and has its own locked dependency file. It is intentionally outside the root Cargo workspace and is not referenced by the bridge package.

Native check and build:

```bash
cd tools/sendaddresslist-probe
cargo check --locked --offline
cargo clippy --locked --offline -- -D warnings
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

The verifier starts a synthetic HTTP server on loopback and never contacts the ERP. It checks exact request paths and counts, callback form fields, no redirect following, no retry after rejection, fixed error output, no response-value leakage, no files in the working or temporary directories, empty/anomaly stop behavior, and the internal timeout:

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

The verifier uses only synthetic credentials, cookies, ViewState, row values, and response bodies. A successful run reports 8 passed scenarios.

## Controlled execution command

Only after operations grants a window and confirms the host-side path to the existing read-only password file, run from a private temporary directory on the approved Linux/amd64 host:

```bash
umask 077
install -m 0755 /approved/private/path/sendaddresslist-probe /tmp/sendaddresslist-probe
export ZB_BASE_URL='http://<approved-zhibang-host>:<port>'
export ZB_WEB_USER='<approved-read-only-bridge-account>'
export ZB_WEB_PASSWORD_FILE='/approved/private/path/readonly-password'
timeout -k 5 45 /tmp/sendaddresslist-probe > /tmp/sendaddresslist-report.json
status=$?
shred -u /tmp/sendaddresslist-probe /tmp/sendaddresslist-report.json 2>/dev/null || rm -f /tmp/sendaddresslist-probe /tmp/sendaddresslist-report.json
unset ZB_BASE_URL ZB_WEB_USER ZB_WEB_PASSWORD_FILE
exit "$status"
```

The command must be run once, with no `ZB_SAVE_*`, `ZB_API_*`, gateway session extraction, env-file sourcing, parallel login, or other ERP request. Review the report in memory or through an approved controlled channel; do not send raw response data to the bridge or repository. If the host does not provide `shred`, remove both files with `rm -f` immediately. The probe itself does not create files, but the shell redirection does, which is why cleanup is explicit.

Do not substitute a normal customer ID, do not use this tool for contract reads/writes, and do not repeat after timeout or an ambiguous result without a new authorization decision.

## Not established by this tool

This one-customer, one-page probe cannot establish server-side `company` isolation, default-address semantics, non-empty contract snapshots, contract ownership, lock release, approval impact, write safety, or any safe restore path. An empty result is not evidence of isolation. It also does not validate the callback's real pagination beyond observing the first-page metadata. The production bridge therefore remains hard-disabled for these shipping-address operations.
