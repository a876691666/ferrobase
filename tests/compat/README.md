# Differential compatibility harness

One command compares the Rust Ferrobase server against the Go PocketBase
oracle over HTTP:

```bash
npm run compat:oracle
```

The script builds both binaries, starts them on **separate temporary data
directories**, seeds the same superuser into both, waits for `/api/health`,
replays the cases in [`cases/`](cases/), and prints a PASS/FAIL table. Exit
code is `0` only when every case is either identical or an explicitly tracked
`xfail`.

Current coverage: **537 cases / 537 exact matches / 0 tracked `xfail`
differences**. The previously tracked malformed-provider OAuth2 payloads (a
non-string OIDC `sub` and a missing provider id) now match Go exactly, so every
provider payload in the matrix is compared without exemptions. The newest files
add the OAuth2 redirect and provider matrix (`109_*.json`, `110_*.json`, backed
by [`fake-oauth2-provider.mjs`](fake-oauth2-provider.mjs)), the MFA two-step
flow (`111_*.json`) and the collection create/update body-binding matrix
(`zz_125_collection_bind.json`: JSON case rules, urlencoded/multipart forms,
`@jsonPayload`, duplicate/ambiguous members and content-type dispatch).


The stateful cases (auth, relation expansion/joins, multipart upload, batch,
file serving, backups, hidden fields, request macros, logs) seed their own
fixtures twice — once per server — and do not depend on manually created data.
The suite also covers the file-serving/backup/settings/log surfaces added
after the initial 33 cases (`88_view_files.json`, `90_*.json` … `99_*.json`,
`91_backups.json`, `100_upload_bodies.json`).

```text
RESULT  CASE                             ORACLE/RUST FIRST DIFF
------- -------------------------------- ----------- ----------
PASS    health.get                       200/200     -
PASS    health.get_origin                200/200     -
PASS    health.head                      200/200     -
PASS    health.post_method               404/404     -
PASS    not_found.api_nope               404/404     -
PASS    not_found.api_root               404/404     -
PASS    cors.preflight                   204/204     -
PASS    auth_methods.superusers          200/200     -
PASS    auth_methods.users               200/200     -
PASS    auth_password.user_success       200/200     -
PASS    auth_password.invalid_credentials 400/400     -
PASS    records.expand_author_list       200/200     -
PASS    records.expand_author_view       200/200     -
PASS    records.multipart_upload         200/200     -
PASS    records.multipart_file_get       200/200     -
PASS    batch.multipart_create_with_files 200/200     -
PASS    batch.multipart_file_get         200/200     -
PASS    batch.multipart_invalid_payload  400/400     -
PASS    batch.multipart_max_requests     400/400     -

PASS    users.duplicate_email            400/400     -
PASS    filters.relation_eq              200/200     -
PASS    filters.relation_neq_empty_relation 200/200     -
PASS    filters.relation_multi_value_field 200/200     -
PASS    filters.multi_relation_all_values 200/200     -
PASS    filters.multi_relation_any_value 200/200     -
PASS    filters.back_relation_any        200/200     -
PASS    filters.back_relation_all_values 200/200     -
PASS    filters.collection_macro_superuser 200/200     -
PASS    filters.collection_macro_guest_forbidden 403/403     -
PASS    filters.request_macro_guest_forbidden 403/403     -
PASS    filters.relation_rule_setup      200/200     -
PASS    filters.relation_rule_applies    200/200     -
PASS    filters.relation_rule_restore    200/200     -
```

## 1. Layout

| Path | Purpose |
|---|---|
| `tools/compat/oracle.mjs` | Build/start/stop both servers, run the diff, cleanup (`npm run compat:oracle`). |
| `tools/compat/go-boot-rust-dir.mjs` | Reverse check: Go PocketBase boots, authenticates and restores a Ferrobase-created data dir (`npm run compat:go-boot`). |
| `tests/compat/diff-api.mjs` | Dependency-free Node runner (built-in modules only), normalizers and comparison logic (`npm run compat:diff`). |
| `tests/compat/cases/*.json` | Case definitions plus optional per-file `fixtures` (checked in; one file per feature area). |
| `tests/compat/fake-oauth2-provider.mjs` | In-process loopback OAuth2/OIDC provider used by the provider matrix. It is started on an ephemeral port only when a loaded case references `${oauth2_base}`; no external network is used. |
| `tests/compat/golden/*.json` | Captured Go responses for offline drift checks. |
| `tests/compat/README.md` | This document. |
| `tests/playwright/` | Optional admin-UI smoke skeleton (see its README). |

## 2. Requirements

- Node.js 22 or newer (the repo's `package.json` pins `engines.node >= 22`).
- Go toolchain only when `target/oracle/pocketbase-go` is missing.
- Rust toolchain (`cargo build -p ferrobase-cli`).
- No network access and **no npm installs**: the runner uses only Node's
  built-in modules (`node:http`, `node:sqlite`, `node:fs`, ...).
- `tools/compat/oracle.mjs` seeds a superuser (default `compat@example.com` /
  `compat-pass-123`) into both fresh data dirs with `superuser upsert`, because
  the fixture setup creates collections and records through the API. Override
  the credentials with `COMPAT_SU_EMAIL` / `COMPAT_SU_PASSWORD`.

## 3. Running

```bash
# Normal parity run
npm run compat:oracle

# Show full unified body diffs / details for xfail cases
npm run compat:oracle -- --verbose

# Only cases whose name contains a string
npm run compat:oracle -- --only not_found

# Keep the temp data dirs and server logs
KEEP=1 npm run compat:oracle

# Refresh golden files from the live Go oracle, then diff Ferrobase against
# the freshly captured responses (a single process, so fixtures run once per side)
CAPTURE_GOLDEN=1 npm run compat:oracle

# Reuse already-built binaries
SKIP_BUILD=1 npm run compat:oracle

# Same harness without npm (arguments are passed through as-is)
node tools/compat/oracle.mjs --only not_found --verbose
```

Everything after `--` is forwarded to `tests/compat/diff-api.mjs`; run
`node tests/compat/diff-api.mjs --help` for the full flag list (or
`npm run compat:diff -- --help`), and `node tools/compat/oracle.mjs --help` for
the orchestrator's environment variables.

### Reverse data-dir check (Go on a Ferrobase dir)

`tools/compat/oracle.mjs` always starts each server on its own fresh data dir, so
it cannot catch a regression where the Go binary refuses to open a
Ferrobase-created `pb_data`. Run the dedicated check separately:

```bash
npm run compat:go-boot
# reuse binaries / keep the data dirs and logs
SKIP_BUILD=1 KEEP=1 npm run compat:go-boot
# or run the script directly
node tools/compat/go-boot-rust-dir.mjs
```

It creates a Ferrobase data dir with a superuser, collection, record, changed
setting and a backup, asserts `_migrations` holds exactly the eight v0.42.3
built-ins in order, then boots Go PocketBase on that directory (health,
superuser auth, record and setting reads) and restores the Ferrobase backup
into a second Go instance. A pre-fix directory dies with
`failed to apply migration 1640988000_init.go: ... table '_params' already
exists`. Environment: `FERROBASE_BIN`, `GO_BIN`, `SKIP_BUILD`, `KEEP`,
`TIMEOUT`.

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
| `COMPAT_SU_EMAIL` | `compat@example.com` | Superuser seeded into both data dirs and used as `${su_email}` by fixtures. |
| `COMPAT_SU_PASSWORD` | `compat-pass-123` | Password for the seeded superuser (`${su_password}`). |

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
   header — semantically identical). `Content-Disposition` keeps its
   disposition type but the volatile `filename="..."` parameter is masked.
   Values of other headers are exact.
3. **Content-Length** — automatically compared when both responses carry a
   non-empty body and the method is not `HEAD`. It is skipped for `204`, for
   `HEAD`, and when only one side sent a body (the body diff reports that).
4. **Body** — parsed JSON when the body starts with `{`/`[`; otherwise raw
   text. `HEAD` cases normally use `"compare_body": "none"`.
5. **`Date`** is always ignored. Redirects are **not** followed: a `3xx`
   status (and its headers/body) is compared like any other response.
6. Expected differences are **not** ignored: they are declared as `xfail`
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
  "fixtures": [ /* optional setup requests, see below */ ],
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
| `body` | `null` | String body sent verbatim. Objects/arrays are JSON-encoded and get `Content-Type: application/json` unless already set. Mutually exclusive with `multipart`. |
| `multipart` | `null` | Declarative `multipart/form-data` body: `{ "fields": {...}, "files": [{ "field", "filename", "content", "content_type"? }] }`. A deterministic boundary and the content-type header are added automatically. |
| `extract` | `{}` | Map of variable name → dotted JSON path (`id`, `record.id`, `items.0.id`) captured from the response for later cases; resolved per server. |
| `expected_status` | unset | Status the Go oracle is expected to return; drift fails the run. |
| `compare_headers` | default set above | Full override of the compared header list (lowercased). |
| `compare_body` | `"auto"` | `auto`, `json`, `text` or `none`. |
| `compare_content_length` | `true` | Set to `false` when the body is legitimately normalized by masking (e.g. a different data-dir length) or when Go streams the response chunked (the logs endpoints). |
| `assert_body_contains` | `[]` | Substrings that must appear in **both** response bodies (raw text or any parsed-JSON string value). Use it to pin the semantic part of a message when a normalizer masks a documented nondeterministic fragment. |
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
  - `mask_oauth2` — per-call `state=`, `code_challenge=` and `code_verifier=`
    query values inside OAuth2 provider URLs → `<state>`/`<challenge>`/
    `<verifier>`. The bare JSON fields are still masked with
    `normalize_keys: ["state", "codeVerifier", "codeChallenge", ...]`.
  - `mask_file_names` — PocketBase-normalized upload names
    (`<stem>_<10 [a-z0-9]>.<ext>`) → `<file>`.
  - `mask_embedded_file_names` — the same upload-name pattern wherever it is
    embedded inside a larger string (e.g. the `"<name>" mime type must be one
    of: ...` upload error) → `<file>`.
  - `mask_upload_suffix` — the random `_<10 [a-z0-9]>` part before `.zip` in
    backup-upload validation messages → `_<random>`.
  - `mask_backup_paths` — absolute `.../backups/` prefixes in local blob errors
    → `<data>/backups/`.
  - `mask_go_json_modal_verb` — the `json: cannot|unable to unmarshal`
    modal verb → `json: <modal> unmarshal`. Go 1.27's `encoding/json/v2`
    deliberately randomizes this verb once per process (`errorModalVerb` in
    `$GOROOT/src/encoding/json/v2/errors.go`); both renderings are the same
    error for the same payload. Only the verb is masked — pair it with
    `assert_body_contains` so the type, pointer and underlying message stay
    asserted, and set `compare_content_length: false` because the two verbs
    differ by three bytes.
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
  deterministic. Stateful tests use fixtures (next section) against **fresh
  temp data dirs**; they must not depend on manually created data.

### Fixtures and variables

A file may declare `fixtures`: setup requests that are executed **once per
server** before that file's cases. Fixture responses can populate variables,
and later fixtures/cases reference them as `${name}` in `path`, `headers` and
`body` (strings are substituted recursively; `multipart` parts too). Each
server resolves its own variables, so record ids and tokens differ per side
while the compared responses stay identical. Two builtin variables are always
available: `${su_email}` and `${su_password}` for the superuser seeded by
`tools/compat/oracle.mjs`. When any loaded case references `${oauth2_base}`,
the runner also starts the loopback fake OAuth2 provider and exposes its
`http://127.0.0.1:<port>` URL as a third builtin variable, so OAuth2 provider
cases never reach the public network.

```json
"fixtures": [
  {
    "name": "login_superuser",
    "method": "POST",
    "path": "/api/collections/_superusers/auth-with-password",
    "body": { "identity": "${su_email}", "password": "${su_password}" },
    "expect_status": 200,
    "extract": { "su_token": "token" }
  },
  {
    "name": "cleanup_authors",
    "method": "DELETE",
    "path": "/api/collections/compat_expand_authors",
    "headers": { "Authorization": "Bearer ${su_token}" },
    "expect_status": [204, 404]
  }
]
```

Fixture fields are the request fields above plus:

| Field | Default | Meaning |
|---|---|---|
| `name` | **required** | Stable step name shown in failure notes. |
| `expect_status` | any `2xx` | Accepted status, as an integer or a list. |
| `extract` | `{}` | Variables captured from the JSON response. |
| `pause_ms` | `0` | Sleep before the request; with no `method`/`path` it is a sleep-only step (e.g. wait for PocketBase's 3s batched log writer). |

```json
{
  "name": "wait_for_log_writer",
  "pause_ms": 3500
}
```

Fixtures are intentionally strict: a wrong status or a missing extraction
value fails every case in the file with a `fixture '...'` note (the runner
does not continue with a half-seeded database). Cases that extract variables
fail the same way if the value is absent. Fixture steps should be idempotent
when cheap (the examples delete fixed-name collections first); creating a
fixed-email user is not, so the harness always starts from fresh data dirs.

**Realtime/SSE is not covered by this runner.** It is a request/response
differ and never holds a streaming connection open; realtime parity is
covered by the `crates/ferrobase-realtime` tests instead.

## 6. xfail: known differences stay visible

```json
"xfail": {
  "reason": "Ferrobase serves text/plain without PocketBase's charset=utf-8 parameter for text/* files.",
  "expected_diff_kinds": ["header:content-type"]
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
2. Add a case to the matching file (or a new one such as
   `tests/compat/cases/80_my_feature.json`) following §5. Prefer one small case
   per behavior: status/body, CORS, error envelope, auth-required, method
   handling.
3. If the request needs authentication or seeded data, describe the setup as
   `fixtures` in the same file (§5). Use only deterministic values
   (`compat_*` names/emails) and clean up fixed-name collections first.
4. Capture the oracle response:
   ```bash
   CAPTURE_GOLDEN=1 npm run compat:oracle
   ```
   This (re)writes every `golden` file and immediately diffs Ferrobase against
   the captured responses. New cases without a `golden` field get a slug
   derived from the name.
5. Run `npm run compat:oracle`, fix Ferrobase until the case passes.
6. If the difference is deliberate/known, add an `xfail` with the reason and
   the exact diff kinds. Never weaken header/body comparison to hide it.
7. Report the new case to the main agent so `docs/compat-matrix.md` can be
   updated (this lane does not touch `docs/`).

To iterate on one case:

```bash
npm run compat:oracle -- --only records.list --verbose
```

To run against servers you started yourself:

```bash
node tests/compat/diff-api.mjs \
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
  "generated_by": "tests/compat/diff-api.mjs --capture-golden"
}
```

Transport headers (`Date`, `Connection`, `Transfer-Encoding`, ...) are not
stored, and the request block keeps the case template (including `${...}`
placeholders) so no fixture token or per-run id is written to disk. Golden
capture and the comparison run in the same process when
`CAPTURE_GOLDEN=1`: the freshly captured oracle responses are reused as the
reference, so stateful fixtures are executed only once per server.

`generated_by` names the Node runner. The checked-in goldens were updated once
when the harness moved to Node, and re-capturing a case only rewrites the file
when the request, response, description or oracle label actually changed, so
unchanged goldens stay byte-for-byte identical.

To compare Ferrobase against the saved responses instead of a live oracle:

```bash
rm -rf /tmp/fb-golden-data
target/debug/ferrobase superuser --dir /tmp/fb-golden-data \
  upsert compat@example.com compat-pass-123
target/debug/ferrobase serve --http 127.0.0.1:8091 --dir /tmp/fb-golden-data &
node tests/compat/diff-api.mjs \
  --golden tests/compat/golden \
  --rust http://127.0.0.1:8091
```

Stateful cases still run their Rust-side fixtures in this mode, so the server
needs the seeded superuser (as above); no live Go oracle is required.

Cases without a golden file are reported as `SKIP` in this mode. Regenerate
goldens only when the target PocketBase version changes (or a new case is
added), and review the diff before committing.

## 9. Current cases

| Case | Request | Oracle | Ferrobase | Result |
|---|---|---|---:|---|
| `health.get` | `GET /api/health` | 200 | 200 | PASS |
| `health.get_origin` | `GET /api/health` + `Origin` | 200 | 200 | PASS |
| `health.head` | `HEAD /api/health` | 200 | 200 | PASS |
| `health.post_method` | `POST /api/health` | 404 envelope | same | PASS |
| `not_found.api_nope` | `GET /api/nope` | 404 `File not found.` | same | PASS |
| `not_found.api_root` | `GET /api` | 404 `File not found.` | same | PASS |
| `cors.preflight` | `OPTIONS /api/health` + CORS headers | 204 | 204 | PASS |
| `auth_methods.superusers` | `GET /api/collections/_superusers/auth-methods` | deep JSON | same | PASS |
| `auth_methods.users` | `GET /api/collections/users/auth-methods` | deep JSON | same | PASS |
| `auth_password.user_success` | `POST /api/collections/users/auth-with-password` (fixtures) | 200 token+record | same (ids/JWT/timestamps normalized) | PASS |
| `auth_password.invalid_credentials` | same, wrong password | 400 `Failed to authenticate.` | same | PASS |
| `records.expand_author_list` | `GET .../compat_expand_posts/records?expand=author&perPage=1` | 200 expanded | same | PASS |
| `records.expand_author_view` | `GET .../records/{id}?expand=author` (per-side id) | 200 expanded | same | PASS |
| `records.multipart_upload` | `POST .../compat_files/records` multipart file | 200 record | same (generated file name normalized) | PASS |
| `records.multipart_file_get` | `GET /api/files/compat_files/{id}/{file}` | 200 bytes | same bytes + `text/plain` charset | PASS |
| `filters.relation_eq` | `GET .../records?filter=author.name%20%3D%20%22Alice%22` | 200 one post | same | PASS |
| `filters.relation_neq_empty_relation` | same with `!=` (empty relation) | 200 two posts | same | PASS |
| `filters.relation_multi_value_field` | `author.roles ~ "admin"` | 200 two posts | same | PASS |
| `filters.multi_relation_all_values` | `reviewers.name = "Alice"` | 200 empty | same | PASS |
| `filters.multi_relation_any_value` | `reviewers.name ?= "Alice"` | 200 one post | same | PASS |
| `filters.back_relation_any` | `compat_filters_comments_via_post.text ?= "hello"` | 200 one post | same | PASS |
| `filters.back_relation_all_values` | same without `?` | 200 empty | same | PASS |
| `filters.collection_macro_superuser` | `@collection.compat_filters_comments.text ?= "hello"` (superuser) | 200 all posts | same | PASS |
| `filters.collection_macro_guest_forbidden` | same as guest | 403 `Only superusers can filter by @collection.` | same | PASS |
| `filters.request_macro_guest_forbidden` | `@request.auth.id != ""` as guest | 403 `Only superusers can filter by @request.` | same | PASS |
| `filters.relation_rule_setup` | PATCH `listRule: author.name = "Alice"` | 200 | same | PASS |
| `filters.relation_rule_applies` | guest list under that rule | 200 one post | same | PASS |
| `filters.relation_rule_restore` | PATCH `listRule: ""` | 200 | same | PASS |
| `users.duplicate_email` | `POST /api/collections/users/records` duplicate email | 400 `validation_not_unique` | same | PASS |

Feature coverage added after the first 33 cases:

| File | Cases | Area |
|---|---:|---|
| `90_file_serving.json` | 17 | Full/HEAD/Range (prefix, open, suffix, 416), 304/412 conditionals, generic 404s, protected files via `POST /api/files/token` + viewRule (allowed and denied). |
| `91_backups.json` | 15 | List/create/delete, duplicate + invalid names, delete-missing raw local-blob error, restore validation, upload mime/name validation and a deterministic zip round trip. |
| `92_superuser_ip.json` | 7 | `superuserIPs` + `trustedProxy` real-IP resolution, 403 default message, guest health, whitelist reset. |
| `93_settings_validation.json` | 11 | Invalid cron, both S3 configs (required fields + URL even when disabled), redacted reads, `/api/settings/test/s3` validation and disabled error. |
| `94_record_modifiers.json` | 10 | `field+`/`field-` for select/number/file, plain replacement, ignored text modifiers, multipart file add/remove. |
| `95_hidden_fields.json` | 10 | Hidden fields + `emailVisibility` shaping for guest/superuser, hidden filter rejection, owner partial update preserving the password. |
| `96_request_macros.json` | 13 | `@request` client-filter superuser restriction, `@request.method/headers/query/auth` list rules. |
| `97_logs.json` | 12 | Batched writer flush, full request log entries (`error`/`details`), full filter DSL with `||`/nesting/`data.*`, level sort, stats, truncate. |
| `98_batch_rollback.json` | 6 | Transactional rollback of a failing sub-request and atomic commits, verified through reads. |
| `99_health_cors.json` | 6 | Superuser health fields, CORS preflight echo/simple origin, `/api/version` and `POST /api/health` 404s. |

Remaining known gaps not yet encoded as cases:

- Realtime/SSE (see §5: the runner is not a streaming client).
- `/_/` (admin UI) smoke coverage lives in `tests/playwright/`.
- Backups restore while an operation is active (`busy`) and actual restore are
  intentionally not exercised: a restore replaces the live data dir.

## 10. Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `Go port ... is busy; using ...` | Another server owns the port. Use the shifted port or set `GO_PORT`/`RUST_PORT`; `STRICT_PORTS=1` to fail. |
| `Go oracle did not become healthy` | Check the printed log tail; stale `--dir` locks or a broken build are common. `KEEP=1` keeps logs. |
| `cargo build -p ferrobase-cli` failed | Another lane may be mid-edit. Re-run; the harness does not build the workspace. |
| `xfail ... unexpected difference` | The known difference changed. Fix the code or update `expected_diff_kinds` (do not delete the marker to hide a regression). |
| `XPASS` | The known gap is gone. Remove `xfail` from the case. |
| Golden drift (`oracle: expected status ...`) | The target PocketBase version or case expectations changed. Recapture goldens after reviewing. |
| `fixture '...': expected status ... got ...` | Setup failed (dirty data dir, missing seeded superuser, or a Ferrobase gap). Use a fresh run; check `COMPAT_SU_EMAIL`/`COMPAT_SU_PASSWORD` if the login fixture fails. |
| `undefined variable ${...}` | A fixture/case `extract` did not run, or the previous case failed before extracting it. Fix the failing setup step first. |
| `could not capture ...: fixture ...` | `CAPTURE_GOLDEN=1` could not seed the oracle. The goldens for that file were not written. |