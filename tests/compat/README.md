# Differential compatibility harness

One command compares the Rust Ferrobase server against the Go PocketBase
oracle over HTTP:

```bash
./scripts/compat/oracle.sh
```

The script builds both binaries, starts them on **separate temporary data
directories**, waits for `/api/health`, replays the cases in
[`cases/`](cases/), and prints a PASS/FAIL table. Exit code is `0` only when
every case is either identical or an explicitly tracked `xfail`.

Current M0 coverage: 7 cases, 6 exact matches, 1 tracked difference
(`POST /api/health`, see below).

```text
RESULT  CASE                             ORACLE/RUST FIRST DIFF
------- -------------------------------- ----------- ----------
PASS    health.get                       200/200     -
PASS    health.get_origin                200/200     -
PASS    health.head                      200/200     -
XFAIL   health.post_method               404/405     status: oracle=404 ferrobase=405
PASS    not_found.api_nope               404/404     -
PASS    not_found.api_root               404/404     -
PASS    cors.preflight                   204/204     -
```

## 1. Layout

| Path | Purpose |
|---|---|
| `scripts/compat/oracle.sh` | Build/start/stop both servers, run the diff, cleanup. |
| `tests/compat/diff_api.py` | Stdlib-only runner, normalizers and comparison logic. |
| `tests/compat/cases/*.json` | Case definitions (checked in; one file per feature area). |
| `tests/compat/golden/*.json` | Captured Go responses for offline drift checks. |
| `tests/compat/README.md` | This document. |
| `tests/playwright/` | Optional admin-UI smoke skeleton (see its README). |

## 2. Requirements

- `python3` (3.9+), `curl`, `bash`.
- Go toolchain only when `target/oracle/pocketbase-go` is missing.
- Rust toolchain (`cargo build -p ferrobase-cli`).
- No network access and **no pip installs**: the runner uses only the Python
  standard library.

## 3. Running

```bash
# Normal parity run
./scripts/compat/oracle.sh

# Show full unified body diffs / details for xfail cases
./scripts/compat/oracle.sh --verbose

# Only cases whose name contains a string
./scripts/compat/oracle.sh --only not_found

# Keep the temp data dirs and server logs
KEEP=1 ./scripts/compat/oracle.sh

# Refresh golden files from the live Go oracle
CAPTURE_GOLDEN=1 ./scripts/compat/oracle.sh

# Reuse already-built binaries
SKIP_BUILD=1 ./scripts/compat/oracle.sh
```

Everything after `oracle.sh` is forwarded to `diff_api.py`; run
`python3 tests/compat/diff_api.py --help` for the full flag list.

### Environment

| Variable | Default | Meaning |
|---|---|---|
| `PB_ROOT` | `../pocketbase` | PocketBase checkout (built via `examples/base`). |
| `GO_BIN` | `target/oracle/pocketbase-go` | Reuse an existing oracle, e.g. `/tmp/pb-oracle`. |
| `RUST_BIN` | `target/debug/ferrobase` | Ferrobase binary. |
| `GO_PORT` | `18090` | Go oracle port. |
| `RUST_PORT` | `18091` | Ferrobase port. |
| `HEALTH_TIMEOUT` | `30` | Seconds to wait for `/api/health` per server. |
| `KEEP` | `0` | `1` keeps the temp data dirs and logs. |
| `STRICT_PORTS` | `0` | `1` fails instead of shifting to the next free port. |
| `SKIP_BUILD` | `0` | `1` skips `cargo build` and the Go build. |
| `CAPTURE_GOLDEN` | `0` | `1` recaptures `tests/compat/golden` before diffing. |
| `RUST_DEV` | `0` | `1` starts Ferrobase with `--dev`. |
| `ORACLE_LABEL` | derived | Label stored in golden metadata. |

Relative `PB_ROOT`, `GO_BIN` and `RUST_BIN` overrides resolve against the
project root. The harness only kills processes it started. If a port is already in use
(for example a server left running by another agent), it logs a warning and
uses the next free port; `STRICT_PORTS=1` turns that into an error.

Logs are written to the temp dir. On a failed health check or failed run the
last 40 log lines are printed automatically. Use `KEEP=1` to inspect the full
data dirs and logs.

## 4. What is compared

For each case the runner executes the **same** request against the Go oracle
and Ferrobase and compares:

1. **Status code** — and, when `expected_status` is set, the oracle status is
   checked against it first. A mismatch is reported as `oracle` drift (the
   target PocketBase version changed, or the case is stale).
2. **Selected headers** — default set:
   `content-type`, `x-xss-protection`, `x-content-type-options`,
   `x-frame-options`, `cross-origin-opener-policy`, `vary`,
   `access-control-allow-origin`, `access-control-allow-methods`,
   `access-control-allow-headers`, `access-control-expose-headers`,
   `access-control-max-age`, `allow`.
   Header names are case-insensitive. `Vary` is compared as a sorted,
   lowercased set (Go emits three separate `Vary` headers, axum one combined
   header — semantically identical). Values of other headers are exact.
3. **Content-Length** — automatically compared when both responses carry a
   non-empty body and the method is not `HEAD`. It is skipped for `204`, for
   `HEAD`, and when only one side sent a body (the body diff reports that).
4. **Body** — parsed JSON when the body starts with `{`/`[`; otherwise raw
   text. `HEAD` cases normally use `"compare_body": "none"`.
5. **`Date`** is always ignored. Redirects are **not** followed: a `3xx`
   status (and its headers/body) is compared like any other response.
6. Expected M0 differences are **not** ignored: they are declared as `xfail`
   cases, which must still fail in the expected way (see §6).

## 5. Case format

Cases live in `tests/compat/cases/*.json` (sorted by filename) and are merged
with any file passed via repeatable `--case-file` (which replaces the
directory). A file is either a JSON array of cases or:

```json
{
  "schema": 1,
  "description": "Free-form notes shown in the file.",
  "defaults": {
    "compare_body": "json",
    "compare_headers": ["content-type", "vary", "allow"]
  },
  "cases": [ /* ... */ ]
}
```

`defaults` are **shallow-merged** into every case in that file (`headers` is
not deep-merged; restate the whole object). Duplicate case names across files
are rejected.

Minimal case:

```json
{
  "name": "health.get",
  "description": "Guest health response.",
  "method": "GET",
  "path": "/api/health",
  "expected_status": 200,
  "golden": "health.json"
}
```

### Fields

| Field | Default | Meaning |
|---|---|---|
| `name` | **required** | Unique stable id; used by `--only` and the table. |
| `description` | `""` | Human note printed with failures. |
| `method` | **required** | HTTP method, upper-cased. |
| `path` | **required** | Path beginning with `/` (query string included). |
| `headers` | `{}` | Request headers, string→string. |
| `body` | `null` | String body sent verbatim. Objects/arrays are JSON-encoded and get `Content-Type: application/json` unless already set. |
| `expected_status` | unset | Status the Go oracle is expected to return; drift fails the run. |
| `compare_headers` | default set above | Full override of the compared header list (lowercased). |
| `compare_body` | `"auto"` | `auto`, `json`, `text` or `none`. |
| `normalize_keys` | `id`, `created`, `updated`, `token`, `adminToken`, `refreshToken`, `accessToken` | JSON keys replaced with `<volatile>` recursively. Set to `[]` to disable. |
| `normalizers` | `mask_ids`, `mask_timestamps`, `mask_jwt` | Named string normalizers, applied in order (see below). |
| `xfail` | `null` | `true` or `{ "reason": "...", "expected_diff_kinds": [...] }`. |
| `golden` | derived from name | File name under `tests/compat/golden/`. |

### Normalization rules

- **Volatile JSON keys** (`normalize_keys`): value becomes `"<volatile>"` on
  both sides; a missing key on one side is still a difference.
- **Named normalizers** are applied to every string value:
  - `mask_ids` — 15-char lowercase alphanumeric PocketBase ids → `<id>`.
  - `mask_timestamps` — `YYYY-MM-DD HH:MM:SS.sssZ`, `...T...Z` → `<timestamp>`.
  - `mask_jwt` — three dot-separated segments → `<jwt>`.
  - `drop_keys:a,b` — removes the listed keys at any depth.
- Case-level normalizers replace the default list; include the masks
  explicitly if you still want them:

```json
"normalize_keys": ["id", "created", "updated"],
"normalizers": ["mask_ids", "mask_timestamps", "mask_jwt", "drop_keys:expand"]
```

- Request/response `Date` is never compared. `Content-Length` for body-bearing
  responses is compared as described in §4.
- Request bodies and status codes are never normalized: a case must be
  deterministic. Cases run against **fresh temp data dirs**; tests that need
  seeded records/auth will require a future seed hook (not implemented yet).

## 6. xfail: known differences stay visible

```json
"xfail": {
  "reason": "M0: axum MethodRouter answers 405 for POST /api/health; Go returns its 404 envelope.",
  "expected_diff_kinds": ["status", "header:content-type", "header:allow", "body"]
}
```

- Any real difference outside `expected_diff_kinds` is a **FAIL**, so an
  unrelated regression cannot hide behind the marker. Kind strings are
  `status`, `oracle`, `body`, `header:<lowercase-name>`.
- If the Rust response later matches the oracle, the case becomes **XPASS**
  and the run fails with "remove the xfail marker" (override with
  `--allow-xpass`). That is intentional: the tracked gap must be retired as
  soon as it is fixed.
- The known-difference reasons are printed at the end of every run.

## 7. Adding a case (for future routes)

1. Implement the route in Ferrobase (outside this lane).
2. Add a case to a new file such as `tests/compat/cases/30_collections.json`
   following §5. Prefer one small case per behavior: status/body, CORS, error
   envelope, auth-required, method handling.
3. Capture the oracle response:
   ```bash
   CAPTURE_GOLDEN=1 ./scripts/compat/oracle.sh
   ```
   This (re)writes every `golden` file. New cases without a `golden` field get
   a slug derived from the name.
4. Run `./scripts/compat/oracle.sh`, fix Ferrobase until the case passes.
5. If the difference is deliberate/known, add an `xfail` with the reason and
   the exact diff kinds. Never weaken header/body comparison to hide it.
6. Report the new case to the main agent so `docs/compat-matrix.md` can be
   updated (this lane does not touch `docs/`).

To iterate on one case:

```bash
./scripts/compat/oracle.sh --only records.list --verbose
```

To run against servers you started yourself:

```bash
python3 tests/compat/diff_api.py \
  --go http://127.0.0.1:8090 \
  --rust http://127.0.0.1:8091 \
  --verbose
```

## 8. Golden files (offline drift detection)

`tests/compat/golden/*.json` are captured from the live Go oracle and checked
in. They let future runs detect drift without Go installed, and give reviewers
a readable record of the expected wire response:

```json
{
  "schema": 1,
  "case": "health.get",
  "request": { "method": "GET", "path": "/api/health", "headers": {} },
  "response": {
    "status": 200,
    "headers": { "content-type": ["application/json"], "vary": ["Origin"] },
    "body_text": "{\"message\":\"API is healthy.\",\"code\":200,\"data\":{}}"
  },
  "captured_at": "2026-11-30T08:43:45Z",
  "oracle_label": "PocketBase v0.42.3-1-g022d53e",
  "generated_by": "tests/compat/diff_api.py --capture-golden"
}
```

Transport headers (`Date`, `Connection`, `Transfer-Encoding`, ...) are not
stored. To compare Ferrobase against the saved responses instead of a live
oracle:

```bash
target/debug/ferrobase serve --http 127.0.0.1:8091 --dir /tmp/fb-golden-data &
python3 tests/compat/diff_api.py \
  --golden tests/compat/golden \
  --rust http://127.0.0.1:8091
```

Cases without a golden file are reported as `SKIP` in this mode. Regenerate
goldens only when the target PocketBase version changes (or a new case is
added), and review the diff before committing.

## 9. Current M0 cases

| Case | Request | Oracle | Ferrobase | Result |
|---|---|---|---:|---|
| `health.get` | `GET /api/health` | 200 | 200 | PASS |
| `health.get_origin` | `GET /api/health` + `Origin` | 200 | 200 | PASS |
| `health.head` | `HEAD /api/health` | 200 | 200 | PASS |
| `health.post_method` | `POST /api/health` | 404 envelope | 405 + `Allow` | **XFAIL** |
| `not_found.api_nope` | `GET /api/nope` | 404 `File not found.` | same | PASS |
| `not_found.api_root` | `GET /api` | 404 `File not found.` | same | PASS |
| `cors.preflight` | `OPTIONS /api/health` + CORS headers | 204 | 204 | PASS |

Known M0 gaps not yet encoded as cases (they need M1 routes/auth):

- `/api/collections` is `404` in Ferrobase vs PocketBase's `401` (auth
  middleware not mounted until M1).
- Superuser-only health fields (`canBackup`, `realIP`, `possibleProxyHeader`)
  arrive with auth in M3.
- `/_/` (admin UI) is not mounted; the Playwright smoke test skips itself
  until M1.

## 10. Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `Go port ... is busy; using ...` | Another server owns the port. Use the shifted port or set `GO_PORT`/`RUST_PORT`; `STRICT_PORTS=1` to fail. |
| `Go oracle did not become healthy` | Check the printed log tail; stale `--dir` locks or a broken build are common. `KEEP=1` keeps logs. |
| `cargo build -p ferrobase-cli` failed | Another lane may be mid-edit. Re-run; the harness does not build the workspace. |
| `xfail ... unexpected difference` | The known difference changed. Fix the code or update `expected_diff_kinds` (do not delete the marker to hide a regression). |
| `XPASS` | The known gap is gone. Remove `xfail` from the case. |
| Golden drift (`oracle: expected status ...`) | The target PocketBase version or case expectations changed. Recapture goldens after reviewing. |