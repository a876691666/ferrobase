# Adversarial test-integrity audit — Ferrobase vs PocketBase v0.42.3

- **Worktree:** `/tmp/fb-audit-tests` (branch `lane/audit-integrity`, based on `f3155c8`)
- **Oracle:** PocketBase Go binary `target/oracle/pocketbase-go` (`v0.42.3-1-g022d53e`, sha256 `d4ed0280…`)
- **Candidate:** Ferrobase `target/debug/ferrobase` (sha256 `936367c2…`)
- **Date of runs:** 2026-11-30, macOS arm64
- **Constraints honoured:** no edits under `/Users/zhangjingshi/Documents/projects/ferrobase`, no product-code changes. All work is in the worktree and `/tmp`.

> **Post-branding note (2026-12-01):** this audit predates the Ferrobase
> dashboard rebrand. References below to a byte-identical `/_/` HTML/assets
> describe the pre-branding v0.42.3 copy; the shipped dashboard is now branded
> and intentionally not byte-identical. See [../branding.md](../branding.md).

---

## 0. Executive verdict

The advertised **140/140 differential** and **15/15 Playwright** results are *real test results*, not fabricated:

- `./scripts/compat/oracle.sh` (live Go oracle, fresh per-side data dirs, `SKIP_BUILD=1`) was run twice. Both runs: **140 passed, 0 failed, 0 xfail, 0 skipped**.
- The Playwright suite ran three clean times: **15/15 passed** each time (plus one 29/30 run when I accidentally duplicated the specs and doubled the load — a timing flake, see §3.9).
- Goldens are genuinely captured from the Go oracle (`tests/compat/diff_api.py:1213-1270`, requests sent to `go_base` at line 1248; `health.json` body equals the live Go body byte-for-byte).
- There are **zero `xfail` markers**, zero skips, and 127 of the 140 cases compare full JSON/text bodies. The comparator is a real one, not a status-only stub.

However, the headline is **score-gamed by selection, not by cheating the comparator**:

- The 140 cases are a curated feature checklist: happy paths plus a handful of hand-picked errors. Entire contract surfaces where Ferrobase demonstrably diverges are never exercised (see §3.5–3.7).
- An **independent, adversarial cross-module probe matrix** (92 compared requests, Go captured live, no reuse of the existing harness) scored **69/92 = 75.0 %**, i.e. **23 failing requests exposing 13 distinct contract defects** (6 high severity).
- The failures are not cosmetic: invalid collection rules are accepted and persisted, invalid settings are accepted, validation-error envelopes lack Go's per-field `params`, default record ordering is reversed, `perPage=0` changes meaning, and file-field schema values written to `pb_data` differ (`null` vs `[]`).
- Therefore `140/140` is true only as "140/140 selected requests". As evidence for "drop-in PocketBase compatibility" it **overstates a representative pass rate by roughly 10–15 percentage points**, and overstates **edge/error contract compatibility by ~25 points** (100 % vs 75 %).

**Corrected overall compatibility confidence: 72/100** (rationale in §7).

---

## 1. What the harness does well (verified, not assumed)

| Property | Evidence |
|---|---|
| Live Go oracle, not saved Rust output | `oracle.sh` starts both binaries on separate temp dirs and seeds both superusers; `diff_api.py:1213-1270` captures goldens from `go_base`. |
| Bodies compared structurally | `diff_api.py:1160-1193`: JSON type-strict recursive diff, missing/extra keys, list length, scalar equality; 117 JSON + 9 text + 1 auto cases (127/140). The 13 `compare_body: none` cases are all `HEAD`, `204`, or `304` responses (`10_health.json:43`, `20_routing_cors.json:47`, `90_file_serving.json:262,314,326,389`, `91_backups.json:64,127,228,270`, `92_superuser_ip.json:95`, `97_logs.json:243`, `99_health_cors.json:52`) — legitimate. |
| Status + oracle expectation checked | `diff_api.py:1100-1121` fails on oracle drift when `expected_status` disagrees; every one of the 140 cases sets it. |
| Headers compared | `diff_api.py:1123-1134` over the default set at `:86-101` (security + CORS + `Allow`), `Vary` normalised as a set, `Content-Disposition` filename masked (`:862-882`). |
| Content-Length checked when meaningful | `diff_api.py:1136-1158` (only when both sides sent a body, non-HEAD, not opted out). |
| No gamed xfails | `case.xfail` count is 0; the xfail machinery would verify `expected_diff_kinds` and turn an unexpected pass into `XPASS` failure (`diff_api.py:1396-1430`). |
| Fixtures replay identically per side | `FixtureRunner` + `oracle.sh` fresh data dirs; no shared DB. |
| Goldens are readable Go captures | `oracle_label: PocketBase v0.42.3-1-g022d53e`, `captured_at` 2026-11-30; verified `health.json` equals live Go response. |

So the problem is **what is tested**, not how it is compared.

---

## 2. Reproduced advertised results

### 2.1 Differential harness

```bash
cd /tmp/fb-audit-tests
SKIP_BUILD=1 GO_PORT=28090 RUST_PORT=28091 \
  GO_BIN=…/target/oracle/pocketbase-go \
  RUST_BIN=…/target/debug/ferrobase \
  ./scripts/compat/oracle.sh
# => 140 case(s): 140 passed, 0 failed, 0 xfail, 0 skipped   (run 1)
# => 140 case(s): 140 passed, 0 failed, 0 xfail, 0 skipped   (run 2, ports 28190/28191)
```

### 2.2 Playwright

The suite has 15 `test()` cases in 5 spec files (`admin-auth` 2, `admin-logs` 1, `admin-records` 3, `admin-settings-backups` 2, `admin-ui` 7), with no `test.skip`/`test.fixme`/`test.fail` markers. Running the specs from a `/tmp` copy (read-only `node_modules` symlink) against the Rust binary:

```bash
FERROBASE_BIN=…/target/debug/ferrobase ./run-local.sh
# => 15 passed (31.4 s)
# => 15 passed (25.4 s)   (rerun 1)
# => 15 passed (24.7 s)   (rerun 2)
```

One earlier run executed 30 tests because my copy had `tests/` nested twice; it reported 29/30 with a 15 s timeout polling for a request-log row (`admin-logs.spec.js:53`). That is a load/timing flake, not a failure of the advertised single-run suite.

---

## 3. Harness credibility findings (file:line)

### 3.1 The comparison code is sound (not a rubber stamp)

`compare_responses` (`tests/compat/diff_api.py:1094-1195`) checks, in order: oracle drift, status equality, each configured header, content-length, then body kind + deep JSON diff. `first_json_difference` (`:1033-1072`) is type-strict (`type(oracle) is not type(ferrobase)`), rejects missing/extra keys, and compares list lengths. Nothing in the runner short-circuits a body comparison for non-empty responses.

### 3.2 Normalisation collapses timestamp *format*

`_TIMESTAMP_RE` accepts both `YYYY-MM-DD HH:MM:SS.sssZ` and `...T...Z` and `_mask_timestamps` (`diff_api.py:800-801, 100-105`) replaces both with `<timestamp>`. A regression where Ferrobase emitted `T` while Go emits a space (or changed precision) would be invisible. In this audit the live formats happened to match (my probes normalise format separately and passed), so this is a latent blind spot, not a currently hidden defect.

### 3.3 `mask_ids` is broad

`_ID_RE = ^[a-z0-9]{15}$` and `_mask_ids` (`:796-797`) replace *any* 15-char lowercase-alphanumeric string, not only record ids. If a semantic value happens to have that shape it is masked on both sides. Low practical risk, but it is global normalisation rather than reason-scoped masking.

### 3.4 Per-case opt-outs (all defensible, but they hide transport differences)

- `compare_content_length: false` ×11: `91_backups.json:89,148`, `97_logs.json:87,105,123,141,159,177,195,213,264`. The logs cases opt out because Go streams chunked while Ferrobase sets `Content-Length`; the difference is real and simply not compared. Backups opt out because the temp data-dir path length leaks into the body.
- `compare_headers` narrowed ×4: `60_records_multipart.json:103`, `65_batch_multipart.json:129`, `90_file_serving.json:318,330` (two 304 cases compare no headers at all). Justified for file bytes, but it means those cases do not check security/CORS headers.
- No case is body-less for a body-bearing response; no case is skipped.

### 3.5 The real inflation vector: case selection

Inventory of the 140 cases (parsed from `tests/compat/cases/*.json`):

| Surface | Cases | Consequence |
|---|---:|---|
| `GET /api/collections` (collection list / schema read) | **0** | File-field schema divergence (`mimeTypes`/`thumbs`) never observed. |
| `POST /api/collections` (collection create) | **0** | Collection validation envelopes and file-field defaults never observed. |
| `DELETE /api/collections/{name}`, record `DELETE` (non-batch) | **0** | Delete semantics only touched indirectly via batch/backups/logs. |
| `POST …/auth-refresh` | **0** | Refresh error/success contract untested. |
| `POST …/impersonate/{id}` | **0** | Impersonation only listed in matrix prose. |
| `POST …/auth-with-otp`, OAuth2 code exchange, MFA challenge | **0** | Entire MFA/OTP/OAuth2 runtime flows untested. |
| `page=` / `perPage=0` / non-numeric paging | **0** | `perPage=0` and `page=abc` divergences never observed. |
| Malformed JSON / array body | **0** | Message and status-order divergence never observed. |
| Any `401` response | **0** (statuses: 85×200, 23×400, 12×404, 7×204, 5×403, 4×206, 2×304, 1×416, 1×412) | Missing security headers on auth-middleware 401s never observed. |
| Non-ASCII data | **0** non-ASCII lines in the case files | Unicode handling only covered by my probes (which passed). |
| Largest request body in any case | **191 bytes** | No large/huge inputs. |
| `rateLimits`, `/api/sql`, `/api/crons`, `/api/collections/meta/*`, `/api/collections/import`, realtime | **0 each** | Claimed features untested by the differential suite. |
| Cases that list records with an explicit `sort=` | **19 / 140** | Default listing order never tested. |

All 24 POST cases are auth/batch/backups/health/uploads; none creates a collection (`grep` over the parsed cases). These are exactly the branches where the independent probes found divergence, which is why the 140/140 number is not representative.

### 3.6 The single validation-error case is the one that happens to match

`tests/compat/cases/70_unique_email.json` asserts the only validation case in the suite: duplicate email. Its Go body is `{"data":{"email":{"code":"validation_not_unique","message":"Value must be unique."}},…}` — **no `params`**. That case passes, while every min/max/invalid-value validation error differs because Rust's `ValidationError` cannot carry `params` at all (`crates/ferrobase-schema/src/error.rs:12-46`, `to_json` at `:44-46` emits only `code` + `message`). The suite chose the one validation code whose shape is identical.

### 3.7 Goldens: provenance is genuine

`capture_goldens` (`diff_api.py:1213-1270`) sends each case to `go_base` (line 1248) and writes that response; `oracle.sh` only invokes it with `CAPTURE_GOLDEN=1`, otherwise the reference is the live Go response. `tests/compat/golden/health.json` matches the live Go body and headers (`50` bytes), and every golden carries `oracle_label: PocketBase v0.42.3-1-g022d53e`. There is no evidence of Rust-generated goldens.

### 3.8 Docs that overstate what was verified

- `README.md:11` — "Differential oracle: 140/140; Playwright admin suite: 15/15" presented next to "drop-in".
- `README.md:121-127` — compatibility contract claims "byte-level HTTP body parity for contract endpoints", "schema dump parity for the SQLite data directory", "the official `pocketbase` JS SDK running unchanged". The validation-envelope, ordering, pagination and `_collections.fields` divergences below contradict all three.
- `docs/compat-matrix.md:12` — "REST paths, status codes, JSON envelopes ✅ 140/140 differential cases". False as a general statement; true only for the 140 selected requests.
- `docs/compat-matrix.md:17` — admin assets "byte-identical; 15/15 Playwright". I verified `/_/` HTML is byte-identical (same SHA-1) and Playwright is 15/15; the "all assets byte-identical" part is untested.
- `docs/compat-matrix.md:41-42` and `tests/compat/README.md:16` restate 140/140 as coverage.
- `docs/compat-matrix.md:82` — "Duplicate unique value … identical ✅" is the one validation case that passes.
- `tests/compat/README.md:465-470` ("Remaining known gaps") lists only realtime, admin UI and backups-restore, omitting all 13 defects found here.
- `docs/progress.md:442` claims batch per-item validation errors include "ozzo length `params`", but the shared `ValidationError` has no `params` field, so that claim cannot hold generally for record validation (my batch probes were blocked by `batch.enabled=false` → 403, so this is documentation-vs-code suspicion, not a measured diff).

### 3.9 Playwright: real result, narrow scope, stale comments

- 15 real assertions, no `skip`/`fixme`/`fail` markers; 3/3 clean runs green.
- The suite covers login, dashboard, collections list/create, record create/edit/delete, file upload/download, settings save, backups list/create, logs page/filter, health. It does **not** cover permissions, field types beyond text/file, relations, realtime UI, error toasts, or concurrent editors.
- Two spec preambles are stale and now false: `admin-records.spec.js:1-10` says Ferrobase still rejects `"id": ""` with 400 (the code now generates an id: `crates/ferrobase-api/src/records.rs:527-535`, and my probe `record.create_empty_id` passes both sides); `admin-logs.spec.js:1-8` says the logs filter is ignored, yet the test passes (and the suite's own `logs.filter_and_parens` case passes against Go). These are documentation drift, not test cheating.
- One 29/30 run under doubled load shows the log-persistence poll is timing-sensitive, so "15/15" is reproducible but not load-robust.

### 3.10 Cargo tests: numerous, green, and partly self-referential

- **965** `#[test]`/`#[tokio::test]` functions; **0** `#[ignore]`, **0** `#[should_panic]`, no `unimplemented!()`/`todo!()` in product paths.
- But the tests frequently encode **Rust's current behaviour rather than Go's**:
  - `ValidationError` structurally cannot emit `params` (`crates/ferrobase-schema/src/error.rs:12-46`); no test asserts Go's `params` for record/collection validation.
  - Number/select validation messages omit Go's trailing period (`crates/ferrobase-schema/src/value.rs:384-390`; Go: "Must be greater or equal than 0.").
  - File-field defaults are `null` in Rust (`crates/ferrobase-schema/src/field.rs:1029-1031`) and are persisted that way (verified in `_collections.fields`), whereas Go emits `[]`.
  - The divergent "Missing or invalid auth collection context." string is asserted as expected in `crates/ferrobase-api/src/email_api.rs:1412` (and `:2218`, `otp_api.rs:803`), matching the product string at `auth_api.rs:458`, not Go's "Missing or invalid collection context.".
- Consequence: a green `cargo test --workspace` is evidence of internal consistency, not of PocketBase parity. That is exactly how a 965-test suite coexists with the 13 defects below.

---

## 4. Independent probe design

- **Not reused:** no `tests/compat` case, runner, normalizer, or golden. The probe script is `audit/probe/probe_matrix.py` (committed alongside this report).
- **Servers:** the script starts both binaries itself on fresh temp data dirs, seeds `audit@example.com` into each, and runs an ordered 98-step script per side.
- **Coverage (92 compared requests):** collections/schema (12), records/query (37), protocol/malformed (5), auth (17), files (6), batch (2), system (13). Deliberately different paths, fixtures, ids and scenarios from the existing 140 cases.
- **Comparison:** status exact; content-type/security/CORS/`Allow`/`ETag`/`Cache-Control`/`Last-Modified` (format only) exact; JSON type-strict deep diff; text exact; content-length compared when both bodies normalise identically. Normalisation is **only** for values this script created (per-side superuser id/token, auto-generated record id, upload-name random suffix) plus timestamp **format** (separator/precision kept in the normalised token, value discarded). No `mask_ids`-style global regex.
- **Raw captures:** Go responses are captured live per probe; raw bodies for all 23 failures are in Appendix A.

---

## 5. Probe matrix (Go vs Rust, live)


### Module: `schema/collections` — 5 pass / 7 fail

| # | probe | Go | Rust | result | first difference |
|---:|---|---:|---:|---|---|
| 1 | `setup.create_collection` | 200 | 200 | **FAIL** | body: $.fields[4].mimeTypes: go=[] rust=null (type list vs NoneType) |
| 4 | `collections.list` | 200 | 200 | **FAIL** | body: $.items[5].fields[4].mimeTypes: go=[] rust=null (type list vs NoneType) |
| 5 | `collections.create_invalid_name` | 400 | 400 | **FAIL** | body: $.data: missing_in_rust=['name'] extra_in_rust=[] |
| 6 | `collections.create_duplicate` | 400 | 400 | **FAIL** | body: $.data: missing_in_rust=['name'] extra_in_rust=[] |
| 7 | `collections.create_no_fields` | 200 | 200 | PASS |  |
| 8 | `collections.update_invalid_field_type` | 400 | 400 | PASS |  |
| 9 | `collections.delete_tmp` | 204 | 204 | PASS |  |
| 10 | `collections.get_deleted` | 404 | 404 | PASS |  |
| 40 | `collections.create_invalid_field_name` | 400 | 400 | **FAIL** | body: $.data: missing_in_rust=['fields'] extra_in_rust=[] |
| 61 | `collection.get_schema` | 200 | 200 | **FAIL** | body: $.fields[4].mimeTypes: go=[] rust=null (type list vs NoneType) |
| 62 | `collection.delete_missing` | 404 | 404 | PASS |  |
| 69 | `collection.update_invalid_rule` | 400 | 200 | **FAIL** | status: go=400 rust=200 |

### Module: `records/query` — 29 pass / 8 fail

| # | probe | Go | Rust | result | first difference |
|---:|---|---:|---:|---|---|
| 11 | `record.create_missing_required` | 400 | 400 | PASS |  |
| 12 | `record.create_number_below_min` | 400 | 400 | **FAIL** | body: $.data.score: missing_in_rust=['params'] extra_in_rust=[] |
| 13 | `record.create_select_invalid` | 400 | 400 | **FAIL** | body: $.data.status: missing_in_rust=['params'] extra_in_rust=[] |
| 14 | `record.create_unknown_field` | 200 | 200 | PASS |  |
| 15 | `record.create_empty_id` | 200 | 200 | PASS |  |
| 16 | `record.view` | 200 | 200 | PASS |  |
| 17 | `record.patch_partial` | 200 | 200 | PASS |  |
| 18 | `record.list_all` | 200 | 200 | PASS |  |
| 19 | `record.list_default_order` | 200 | 200 | **FAIL** | body: $.items[0].id: go="r00000000000001" rust="r00000000000003" |
| 20 | `filter.contains` | 200 | 200 | PASS |  |
| 21 | `filter.gte` | 200 | 200 | PASS |  |
| 22 | `filter.or_parens` | 200 | 200 | PASS |  |
| 23 | `filter.not_equal` | 200 | 200 | PASS |  |
| 24 | `filter.unicode_contains` | 200 | 200 | PASS |  |
| 25 | `filter.syntax_error` | 400 | 400 | PASS |  |
| 26 | `filter.unknown_field` | 400 | 400 | PASS |  |
| 27 | `sort.multi` | 200 | 200 | PASS |  |
| 28 | `sort.unknown_field` | 400 | 400 | PASS |  |
| 29 | `fields.projection` | 200 | 200 | PASS |  |
| 30 | `expand.invalid_relation` | 200 | 200 | PASS |  |
| 31 | `pagination.page2` | 200 | 200 | PASS |  |
| 32 | `pagination.beyond_last` | 200 | 200 | PASS |  |
| 33 | `pagination.perpage_zero` | 200 | 200 | **FAIL** | body: $.items: go_len=5 rust_len=1 |
| 34 | `pagination.skip_total` | 200 | 200 | PASS |  |
| 35 | `record.delete` | 204 | 204 | PASS |  |
| 36 | `record.view_deleted` | 404 | 404 | PASS |  |
| 63 | `record.create_invalid_explicit_id` | 400 | 400 | **FAIL** | body: $.data.id: missing_in_rust=['params'] extra_in_rust=[] |
| 64 | `record.create_null_required` | 400 | 400 | PASS |  |
| 65 | `record.view_unknown` | 404 | 404 | PASS |  |
| 66 | `record.patch_unknown` | 404 | 404 | PASS |  |
| 67 | `record.patch_null_field` | 200 | 200 | **FAIL** | body: $.status: go="" rust="[]" |
| 68 | `record.list_guest_nil_rule` | 403 | 403 | PASS |  |
| 70 | `record.create_guest_nil_rule` | 403 | 403 | PASS |  |
| 71 | `record.unknown_collection_list` | 404 | 404 | PASS |  |
| 72 | `pagination.page_not_a_number` | 400 | 200 | **FAIL** | status: go=400 rust=200 |
| 73 | `sort.empty_string` | 200 | 200 | **FAIL** | body: $.items[0].id: go="r00000000000001" rust="r00000000000002" |
| 74 | `fields.unknown_projection` | 200 | 200 | PASS |  |

### Module: `protocol/malformed` — 2 pass / 3 fail

| # | probe | Go | Rust | result | first difference |
|---:|---|---:|---:|---|---|
| 37 | `protocol.malformed_json` | 400 | 400 | **FAIL** | body: $.message: go="Something went wrong while processing your request." rust="Failed to load the submitted data due to invalid formatting." |
| 38 | `protocol.json_array_body` | 400 | 400 | **FAIL** | body: $.message: go="Something went wrong while processing your request." rust="Failed to load the submitted data due to invalid formatting." |
| 39 | `protocol.malformed_json_guest` | 400 | 403 | **FAIL** | status: go=400 rust=403 |
| 41 | `protocol.put_on_collection` | 404 | 404 | PASS |  |
| 42 | `protocol.trace_method` | 404 | 404 | PASS |  |

### Module: `auth` — 13 pass / 4 fail

| # | probe | Go | Rust | result | first difference |
|---:|---|---:|---:|---|---|
| 43 | `auth.invalid_token` | 401 | 401 | **FAIL** | header:x-xss-protection: go=['1; mode=block'] rust=None |
| 44 | `auth.wrong_password` | 400 | 400 | PASS |  |
| 45 | `auth.unknown_identity` | 400 | 400 | PASS |  |
| 46 | `auth.refresh_valid` | 200 | 200 | PASS |  |
| 47 | `auth.refresh_invalid` | 401 | 401 | **FAIL** | header:x-xss-protection: go=['1; mode=block'] rust=None |
| 48 | `auth.unknown_collection_methods` | 404 | 404 | **FAIL** | body: $.message: go="Missing or invalid collection context." rust="Missing or invalid auth collection context." |
| 49 | `auth.unknown_collection_login` | 404 | 404 | **FAIL** | body: $.message: go="Missing or invalid collection context." rust="Missing or invalid auth collection context." |
| 50 | `auth.request_password_reset_unknown` | 204 | 204 | PASS |  |
| 51 | `auth.confirm_password_reset_invalid` | 400 | 400 | PASS |  |
| 52 | `auth.request_otp_known_user` | 403 | 403 | PASS |  |
| 53 | `auth.impersonate_guest` | 401 | 401 | PASS |  |
| 54 | `auth.impersonate_superuser` | 200 | 200 | PASS |  |
| 55 | `auth.methods_users` | 200 | 200 | PASS |  |
| 75 | `auth.login_missing_identity` | 400 | 400 | PASS |  |
| 76 | `auth.login_unknown_identity` | 400 | 400 | PASS |  |
| 77 | `auth.impersonate_unknown_user` | 404 | 404 | PASS |  |
| 78 | `auth.otp_invalid` | 403 | 403 | PASS |  |

### Module: `files` — 6 pass / 0 fail

| # | probe | Go | Rust | result | first difference |
|---:|---|---:|---:|---|---|
| 56 | `files.path_traversal` | 404 | 404 | PASS |  |
| 57 | `files.thumb_on_missing` | 404 | 404 | PASS |  |
| 58 | `files.head_missing` | 404 | 404 | PASS |  |
| 59 | `files.token_guest` | 401 | 401 | PASS |  |
| 60 | `files.token_superuser` | 200 | 200 | PASS |  |
| 83 | `files.get_hostile` | 200 | 200 | PASS |  |

### Module: `batch` — 2 pass / 0 fail

| # | probe | Go | Rust | result | first difference |
|---:|---|---:|---:|---|---|
| 79 | `batch.subrequest_validation_error` | 403 | 403 | PASS |  |
| 80 | `batch.unknown_route` | 403 | 403 | PASS |  |

### Module: `system` — 12 pass / 1 fail

| # | probe | Go | Rust | result | first difference |
|---:|---|---:|---:|---|---|
| 2 | `setup.rec1` | 200 | 200 | PASS |  |
| 3 | `setup.user` | 200 | 200 | PASS |  |
| 81 | `logs.guest` | 401 | 401 | PASS |  |
| 82 | `backups.guest` | 401 | 401 | PASS |  |
| 84 | `settings.guest` | 401 | 401 | PASS |  |
| 85 | `settings.patch_unknown_key` | 200 | 200 | PASS |  |
| 86 | `settings.patch_invalid_sender` | 400 | 200 | **FAIL** | status: go=400 rust=200 |
| 87 | `crons.list` | 200 | 200 | PASS |  |
| 88 | `sql.invalid_superuser` | 400 | 400 | PASS |  |
| 89 | `sql.guest` | 401 | 401 | PASS |  |
| 90 | `cors.disallowed_origin_preflight` | 204 | 204 | PASS |  |
| 91 | `cors.unknown_path_preflight` | 204 | 204 | PASS |  |
| 92 | `health.head_unknown` | 404 | 404 | PASS |  |

---

## 6. Defects found (13 distinct, 23 failing requests)

| ID | Severity | Area | Go behaviour | Ferrobase behaviour | Failing probes |
|---|---|---|---|---|---|
| D1 | **High** | schema / `pb_data` values | File field options serialise `"mimeTypes":[]`, `"thumbs":[]` (API *and* `_collections.fields`) | `null` for both (API *and* SQLite) | 1, 4, 61 |
| D2 | **High** | collection validation | 400 `data.name` / `data.fields` carry `{code,message}` | 400 with `data:{}` (no field details) | 5, 6, 40 |
| D3 | **High** | record validation | `data.score.params={"min":0}`, `data.status.params={"value":"nope"}`, message ends `.` | `params` absent; message loses trailing `.` | 12, 13, 63 |
| D4 | **High** | list ordering | Default order = insertion/rowid (`r1,r2,r3,…`) | Default order = newest-first (`r3,r2,r1,…`) | 19, 73 |
| D5 | Medium | pagination | `perPage=0` → default 30 (all 5 rows, `perPage:30`) | `perPage=0` → clamp 1 (`perPage:1,totalPages:5`) | 33 |
| D6 | Medium | malformed body | 400 generic "Something went wrong…"; guest also 400 (body parsed first) | 400 specific message; guest 403 (rule checked first) | 37, 38, 39 |
| D7 | Low | 401 headers | 401 carries `X-XSS-Protection`/`X-Content-Type-Options`/`X-Frame-Options`/`Cross-Origin-Opener-Policy` | Those four headers absent on auth-middleware 401s | 43, 47 |
| D8 | Low | unknown collection | 404 "Missing or invalid collection context." | 404 "Missing or invalid **auth** collection context." | 48, 49 |
| D9 | Medium | null field semantics | PATCH select `null` → `""` | PATCH select `null` → `[]` (array) | 67 |
| D10 | **High** | rule validation | PATCH `listRule:"title ="` → 400 `validation_invalid_rule` | 200, invalid rule accepted and persisted (later list → 400) | 69 |
| D11 | Medium | paging validation | `page=abc&perPage=abc` → 400 generic | 200, silently defaults to page 1/perPage 30 | 72 |
| D12 | **High** | settings validation | PATCH `meta.senderAddress:"not-an-email"` → 400 `validation_is_email` | 200, invalid address accepted and persisted | 86 |
| D13 | Low | refresh error text | 401 "The request requires valid record authorization token." | 401 "Missing or invalid authentication." | 47 |

Severity: 6 High, 4 Medium, 3 Low.

### Evidence notes

- **D1** is a data-directory divergence, not just a response shape. The exact `doc` field object returned by `GET /api/collections/auditprobe`:
  - Go: `{"mimeTypes": [], …, "thumbs": []}`
  - Rust: `{"mimeTypes": null, …, "thumbs": null}`
  From the live data dirs after creating the same collection:
  - Go `_collections.fields`: `{"…","mimeTypes":[],"thumbs":[],"type":"file"}`
  - Rust `_collections.fields`: `{"…","mimeTypes":null,"thumbs":null,"type":"file"}`
  This contradicts `docs/compat-matrix.md:12` (values) and the "schema dump parity" claim in `README.md:126`.
- **D4** is reproducible with three records created in order alpha/beta/gamma: Go lists `alpha,beta,gamma`; Rust lists `gamma,beta,alpha`. No existing case lists multiple records without an explicit `sort=` (all multi-row fixtures such as `80_filter_relation_joins.json` pass `sort=id`; the macro/hidden fixtures hold one record), so the implicit Go order was never observed.
- **D10** is the most dangerous: after Rust accepts `listRule:"title ="`, a subsequent guest list of that collection returns `400 {"message":"Something went wrong…"}` instead of the prior `403` — i.e. an invalid rule can degrade the collection. Go rejects the PATCH atomically.
- **D12** persists an invalid sender address; subsequent settings reads return it (`senderAddress:"not-an-email"`), while Go keeps the old valid value.
- **D3** raw shapes:
  - Go: `{"data":{"score":{"code":"validation_min_number_constraint","message":"Must be greater or equal than 0.","params":{"min":0}}},…}`
  - Rust: `{"data":{"score":{"code":"validation_min_number_constraint","message":"Must be greater or equal than 0"}},…}`
- **D6** raw shapes:
  - Go superuser: 400 `{"data":{},"message":"Something went wrong while processing your request.","status":400}`
  - Rust superuser: 400 `{"data":{},"message":"Failed to load the submitted data due to invalid formatting.","status":400}`
  - Go guest: 400 generic; Rust guest: 403 `Only superusers can perform this action.`
- **D5** full meta: Go `perPage:30`, items length 5; Rust `perPage:1`, `totalPages:5`, items length 1.
- **D11**: Go 400 generic; Rust 200 with `page:1,perPage:30` and all rows.
- **D9**: after `PATCH {"status":null}`, Go returns `"status":""`, Rust returns `"status":"[]"`; later list responses keep the `[]`.

---

## 7. Inflation estimate and corrected confidence

### 7.1 Measured

| Metric | Advertised | Independently measured | Gap |
|---|---:|---:|---:|
| Differential cases | 140/140 = **100 %** | 92-probe adversarial matrix: **69/92 = 75.0 %** (67/89 = 75.3 % excluding the 3 compared setup probes) | **25 pp** |
| Playwright | 15/15 = 100 % | 15/15 in 3/3 clean runs (1 flake under doubled load) | **0 pp** |
| Distinct defects | 0 disclosed | 13 (6 High) | — |

### 7.2 Interpretation

The 25 pp figure is an **upper bound** because the probe set deliberately targets untested edges (validation-error details, malformed bodies, pagination edges, rule/settings validation, default ordering, 401 headers). Existing 140 cases mostly cover happy paths, which my probes show are largely correct (record CRUD, filters, files, CORS, SQL error envelope, rate limiting all matched where exercised).

For a **representative client mix** — SDK/UI traffic that includes validation failures, unpaginated lists, field-schema reads and settings saves — I estimate the honest pass rate at **85–90 %**, i.e. the advertised 100 % **overstates headline compatibility by 10–15 pp**, and overstates **error/edge-contract compatibility by ~25 pp**.

Do not read the 25 pp as "Ferrobase is 75 % compatible": the matrix is adversarially weighted. Read it as "the 140-case 100 % is a curated 100 %; 13 contract defects live directly outside the tested slice".

### 7.3 Corrected confidence

**Overall compatibility confidence: 72/100.**

Rationale:

- Core happy-path REST/auth/files/batch/logs/backups/CORS behaviour: strong (probes and 140 cases agree; rate-limit 429, CORS, file serving, batch rollback, logs filters, SQL envelope, impersonation and password flows all matched).
- Error/validation contract: weak (D2, D3, D6, D8, D10, D11, D12 all in error paths).
- Data-dir/schema interoperability: medium (D1; DDL may match but `_collections.fields` values differ; no cross-open test in the suite).
- Ordering/pagination semantics: weak (D4, D5, D11), directly visible in the admin UI and SDKs.
- Security posture: minor but real (D7) plus entirely untested areas (token expiry/refresh, OAuth2 state/PKCE, MFA, rate-limit excluded IPs, CSRF-style origin checks).
- Coverage confidence: low for realtime, S3, email delivery, restore, cron execution, concurrency, large/unicode payloads (see §8), all of which the docs mark as implemented.

72/100 reflects "usable drop-in for common BaaS flows, but not the 1:1 contract the docs claim, and not safe to assume parity on validation/ordering/settings/schema edges."

---

## 8. Untested high-risk areas (not covered by either the 140 cases or this probe set)

1. **Realtime/SSE**: connect, subscribe options, rule/filter enforcement, visibility, reconnect, 30 m sessions. Explicitly excluded from the differential runner (`tests/compat/README.md:308-310`).
2. **Backups restore**: actual restore, `busy` during active operations, restore re-exec; only validation-error paths are cased.
3. **S3 live operations**: put/get/list/delete, multipart ≥6 MiB, retries, signed probes; only settings validation is cased.
4. **Email delivery**: SMTP/sendmail, templates, verification/reset/email-change/OTP send side, 2-minute resend limiter. My probes only hit request endpoints (mostly 204/403), never delivery.
5. **OAuth2**: 32 providers, redirect/state/PKCE, code exchange, linking, avatar fetch. Only `auth-methods` JSON is cased.
6. **MFA**: password+second-factor challenge, `mfaId` flow. Only the provider list is cased.
7. **OTP login**: `auth-with-otp` success path (my invalid-OTP probe got 403 both; the real flow is untested).
8. **Rate limiting**: one rule/`*:auth` verified manually (429 on 3rd attempt both); `excludedIPs`, audiences, per-route rules, interaction with invalid tokens untested by the suite.
9. **Cron scheduler**: default jobs at startup, `POST /api/crons/{id}`, failure/overlap semantics.
10. **`/api/sql`**: only an invalid query (400) and guest 401 were probed; result shapes, multi-statement, row encoding untested.
11. **Collection schema lifecycle**: field add/rename/delete, indexes/unique, view collections, `meta/scaffolds`, `meta/dry-run-view`, import/export.
12. **Record delete + relation cascade**: `cascadeDelete`, file cleanup, delete rules (no non-batch record DELETE in the 140).
13. **Concurrency/transactions**: parallel creates with unique constraints, concurrent batch, SQLite lock/retry behaviour, `BEGIN IMMEDIATE` scope.
14. **Large inputs / limits**: max body size, multipart limits, 413, huge files/titles, thumbnails, Range/conditional on large files.
15. **Malformed and hostile traffic**: malformed multipart, duplicate JSON keys, wrong content types, path traversal in filenames (my probe passed one case), header injection.
16. **Unicode/emoji**: my probes passed create+filter on `Gamma 测试 🚀`; zero unicode in the existing cases, and collation/sort of unicode is untested.
17. **Security**: token expiry/refresh rotation, impersonation scope, superuser IP/trusted-proxy edge cases, CORS non-wildcard origins, security headers on all error classes (D7 shows the class is not uniform), SQL/filter injection.
18. **Admin UI depth**: 15 smoke flows only — permissions, relation/field-type rendering, error toasts, realtime UI, multi-user conflicts.
19. **CLI/ops**: flags, `serve --dev`, encryption env, TLS/ACME, graceful shutdown, `pb_data` opened by both servers.
20. **Performance/HA**: no benchmarks, no multi-instance behaviour, no long-running soak.

---

## 9. Reproduction

```bash
# 1. Advertised differential run (verified 140/140 twice)
cd /tmp/fb-audit-tests
SKIP_BUILD=1 GO_PORT=28090 RUST_PORT=28091 \
  GO_BIN=<repo>/target/oracle/pocketbase-go \
  RUST_BIN=<repo>/target/debug/ferrobase \
  ./scripts/compat/oracle.sh

# 2. Independent probe matrix (starts its own servers/data dirs)
python3 audit/probe/probe_matrix.py \
  --go-bin <repo>/target/oracle/pocketbase-go \
  --rust-bin <repo>/target/debug/ferrobase \
  --out-json /tmp/probe.json

# 3. Playwright (copy specs out of the product checkout; symlink node_modules read-only)
mkdir -p /tmp/pw-audit && cp -R tests/playwright/{tests,package.json,package-lock.json,playwright.config.js,run-local.sh} /tmp/pw-audit/
ln -s <repo>/tests/playwright/node_modules /tmp/pw-audit/node_modules
cd /tmp/pw-audit && FERROBASE_BIN=<repo>/target/debug/ferrobase ./run-local.sh
```

The probe script exits non-zero when any probe differs and writes the raw Go/Rust bodies to `--out-json`.

---

## Appendix A — raw Go/Rust responses for the 23 failing probes

### 1 — `setup.create_collection`

`POST /api/collections` — Go truncated. Rust truncated.

Go 200:
```json
{"id":"pbc_1382793637","listRule":null,"viewRule":null,"createRule":null,"updateRule":null,"deleteRule":null,"name":"auditprobe","type":"base","fields":[{"autogeneratePattern":"[a-z0-9]{15}","help":"","hidden":false,"id":"text3208210256","max":15,"min":15,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},{"autogeneratePattern":"","help":"","hidden":false,"id":"text724990059","max":0,"min":0,"name":"title","pattern":"","presentable":false,"primaryKey":false,"required":true,"system":false,"type":"text"},{"help":"","hidden":false,"id":"number848901969","max":10,"min":0,"name":"score","onlyInt":false,"presentable":false,"required":false,"system":false,"type":"number"},{"help":"","hidden":false,"id":"select2063623452","maxSelect":0,"name":"status","presentable":false,"required":false,"system":false,"type":"select","values":[ ...<truncated>
```

Rust 200:
```json
{"createRule":null,"created":"2026-11-30 12:32:48.107Z","deleteRule":null,"fields":[{"autogeneratePattern":"[a-z0-9]{15}","help":"","hidden":false,"id":"text3208210256","max":15,"min":15,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},{"autogeneratePattern":"","help":"","hidden":false,"id":"text724990059","max":0,"min":0,"name":"title","pattern":"","presentable":false,"primaryKey":false,"required":true,"system":false,"type":"text"},{"help":"","hidden":false,"id":"number848901969","max":10,"min":0,"name":"score","onlyInt":false,"presentable":false,"required":false,"system":false,"type":"number"},{"help":"","hidden":false,"id":"select2063623452","maxSelect":0,"name":"status","presentable":false,"required":false,"system":false,"type":"select","values":["open","closed"]},{"help":"","hidden":false,"id":"file2252471652","ma ...<truncated>
```

Differences:

- `body: $.fields[4].mimeTypes: go=[] rust=null (type list vs NoneType)`

### 4 — `collections.list`

`GET /api/collections?sort=name&perPage=100` — Go truncated. Rust truncated.

Go 200:
```json
{"items":[{"id":"pbc_4275539003","listRule":"@request.auth.id != '' && recordRef = @request.auth.id && collectionRef = @request.auth.collectionId","viewRule":"@request.auth.id != '' && recordRef = @request.auth.id && collectionRef = @request.auth.collectionId","createRule":null,"updateRule":null,"deleteRule":"@request.auth.id != '' && recordRef = @request.auth.id && collectionRef = @request.auth.collectionId","name":"_authOrigins","type":"base","fields":[{"autogeneratePattern":"[a-z0-9]{15}","help":"","hidden":false,"id":"text3208210256","max":15,"min":15,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},{"autogeneratePattern":"","help":"","hidden":false,"id":"text455797646","max":0,"min":0,"name":"collectionRef","pattern":"","presentable":false,"primaryKey":false,"required":true,"system":true,"type":"text"},{"autogener ...<truncated>
```

Rust 200:
```json
{"items":[{"createRule":null,"created":"2026-11-30 12:32:47.435Z","deleteRule":"@request.auth.id != '' && recordRef = @request.auth.id && collectionRef = @request.auth.collectionId","fields":[{"autogeneratePattern":"[a-z0-9]{15}","help":"","hidden":false,"id":"text3208210256","max":15,"min":15,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},{"autogeneratePattern":"","help":"","hidden":false,"id":"text455797646","max":0,"min":0,"name":"collectionRef","pattern":"","presentable":false,"primaryKey":false,"required":true,"system":true,"type":"text"},{"autogeneratePattern":"","help":"","hidden":false,"id":"text127846527","max":0,"min":0,"name":"recordRef","pattern":"","presentable":false,"primaryKey":false,"required":true,"system":true,"type":"text"},{"autogeneratePattern":"","help":"","hidden":false,"id":"text4228609354"," ...<truncated>
```

Differences:

- `body: $.items[5].fields[4].mimeTypes: go=[] rust=null (type list vs NoneType)`

### 5 — `collections.create_invalid_name`

`POST /api/collections`

Go 400:
```json
{"data":{"name":{"code":"validation_match_invalid","message":"Must be in a valid format."}},"message":"Failed to create collection.","status":400}
```

Rust 400:
```json
{"data":{},"message":"Failed to create collection.","status":400}
```

Differences:

- `body: $.data: missing_in_rust=['name'] extra_in_rust=[]`

### 6 — `collections.create_duplicate`

`POST /api/collections`

Go 400:
```json
{"data":{"name":{"code":"validation_collection_name_exists","message":"Collection name must be unique (case insensitive)."}},"message":"Failed to create collection.","status":400}
```

Rust 400:
```json
{"data":{},"message":"Failed to create collection.","status":400}
```

Differences:

- `body: $.data: missing_in_rust=['name'] extra_in_rust=[]`

### 12 — `record.create_number_below_min`

`POST /api/collections/auditprobe/records`

Go 400:
```json
{"data":{"score":{"code":"validation_min_number_constraint","message":"Must be greater or equal than 0.","params":{"min":0}}},"message":"Failed to create record.","status":400}
```

Rust 400:
```json
{"data":{"score":{"code":"validation_min_number_constraint","message":"Must be greater or equal than 0"}},"message":"Failed to create record.","status":400}
```

Differences:

- `body: $.data.score: missing_in_rust=['params'] extra_in_rust=[]`

### 13 — `record.create_select_invalid`

`POST /api/collections/auditprobe/records`

Go 400:
```json
{"data":{"status":{"code":"validation_invalid_value","message":"Invalid value nope.","params":{"value":"nope"}}},"message":"Failed to create record.","status":400}
```

Rust 400:
```json
{"data":{"status":{"code":"validation_invalid_value","message":"Invalid value nope"}},"message":"Failed to create record.","status":400}
```

Differences:

- `body: $.data.status: missing_in_rust=['params'] extra_in_rust=[]`

### 19 — `record.list_default_order`

`GET /api/collections/auditprobe/records?perPage=50`

Go 200:
```json
{"items":[{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000001","score":3,"status":"closed","title":"alpha"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000002","score":5,"status":"closed","title":"beta"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000003","score":9,"status":"open","title":"Gamma 测试 🚀"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"acp1lt14fkwgrkk","score":0,"status":"","title":"unknown"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"wajvs8lrl22n9ke","score":2,"status":"","title":"blank"}],"page":1,"perPage":50,"totalItems":5,"totalPages":1}
```

Rust 200:
```json
{"items":[{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000003","score":9,"status":"open","title":"Gamma 测试 🚀"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000002","score":5,"status":"closed","title":"beta"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000001","score":3,"status":"closed","title":"alpha"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"2pj8mzixmvdz03n","score":0,"status":"","title":"unknown"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"00fe1k29sztf3e6","score":2,"status":"","title":"blank"}],"page":1,"perPage":50,"totalItems":5,"totalPages":1}
```

Differences:

- `body: $.items[0].id: go="r00000000000001" rust="r00000000000003"`

### 33 — `pagination.perpage_zero`

`GET /api/collections/auditprobe/records?perPage=0&sort=score`

Go 200:
```json
{"items":[{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"acp1lt14fkwgrkk","score":0,"status":"","title":"unknown"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"wajvs8lrl22n9ke","score":2,"status":"","title":"blank"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000001","score":3,"status":"closed","title":"alpha"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000002","score":5,"status":"closed","title":"beta"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000003","score":9,"status":"open","title":"Gamma 测试 🚀"}],"page":1,"perPage":30,"totalItems":5,"totalPages":1}
```

Rust 200:
```json
{"items":[{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"2pj8mzixmvdz03n","score":0,"status":"","title":"unknown"}],"page":1,"perPage":1,"totalItems":5,"totalPages":5}
```

Differences:

- `body: $.items: go_len=5 rust_len=1`

### 37 — `protocol.malformed_json`

`POST /api/collections/auditprobe/records`

Go 400:
```json
{"data":{},"message":"Something went wrong while processing your request.","status":400}
```

Rust 400:
```json
{"data":{},"message":"Failed to load the submitted data due to invalid formatting.","status":400}
```

Differences:

- `body: $.message: go="Something went wrong while processing your request." rust="Failed to load the submitted data due to invalid formatting."`

### 38 — `protocol.json_array_body`

`POST /api/collections/auditprobe/records`

Go 400:
```json
{"data":{},"message":"Something went wrong while processing your request.","status":400}
```

Rust 400:
```json
{"data":{},"message":"Failed to load the submitted data due to invalid formatting.","status":400}
```

Differences:

- `body: $.message: go="Something went wrong while processing your request." rust="Failed to load the submitted data due to invalid formatting."`

### 39 — `protocol.malformed_json_guest`

`POST /api/collections/auditprobe/records`

Go 400:
```json
{"data":{},"message":"Something went wrong while processing your request.","status":400}
```

Rust 403:
```json
{"data":{},"message":"Only superusers can perform this action.","status":403}
```

Differences:

- `status: go=400 rust=403`
- `body: $.message: go="Something went wrong while processing your request." rust="Only superusers can perform this action."`

### 40 — `collections.create_invalid_field_name`

`POST /api/collections`

Go 400:
```json
{"data":{"fields":{"1":{"name":{"code":"validation_match_invalid","message":"Must be in a valid format."}}}},"message":"Failed to create collection.","status":400}
```

Rust 400:
```json
{"data":{},"message":"Failed to create collection.","status":400}
```

Differences:

- `body: $.data: missing_in_rust=['fields'] extra_in_rust=[]`

### 43 — `auth.invalid_token`

`GET /api/collections/auditprobe/records`

Go 401:
```json
{"data":{},"message":"Missing or invalid authentication.","status":401}
```

Rust 401:
```json
{"data":{},"message":"Missing or invalid authentication.","status":401}
```

Differences:

- `header:x-xss-protection: go=['1; mode=block'] rust=None`
- `header:x-content-type-options: go=['nosniff'] rust=None`
- `header:x-frame-options: go=['SAMEORIGIN'] rust=None`
- `header:cross-origin-opener-policy: go=['same-origin'] rust=None`

### 47 — `auth.refresh_invalid`

`POST /api/collections/_superusers/auth-refresh`

Go 401:
```json
{"data":{},"message":"The request requires valid record authorization token.","status":401}
```

Rust 401:
```json
{"data":{},"message":"Missing or invalid authentication.","status":401}
```

Differences:

- `header:x-xss-protection: go=['1; mode=block'] rust=None`
- `header:x-content-type-options: go=['nosniff'] rust=None`
- `header:x-frame-options: go=['SAMEORIGIN'] rust=None`
- `header:cross-origin-opener-policy: go=['same-origin'] rust=None`
- `body: $.message: go="The request requires valid record authorization token." rust="Missing or invalid authentication."`

### 48 — `auth.unknown_collection_methods`

`GET /api/collections/doesnotexist/auth-methods`

Go 404:
```json
{"data":{},"message":"Missing or invalid collection context.","status":404}
```

Rust 404:
```json
{"data":{},"message":"Missing or invalid auth collection context.","status":404}
```

Differences:

- `body: $.message: go="Missing or invalid collection context." rust="Missing or invalid auth collection context."`

### 49 — `auth.unknown_collection_login`

`POST /api/collections/doesnotexist/auth-with-password`

Go 404:
```json
{"data":{},"message":"Missing or invalid collection context.","status":404}
```

Rust 404:
```json
{"data":{},"message":"Missing or invalid auth collection context.","status":404}
```

Differences:

- `body: $.message: go="Missing or invalid collection context." rust="Missing or invalid auth collection context."`

### 61 — `collection.get_schema`

`GET /api/collections/auditprobe` — Go truncated. Rust truncated.

Go 200:
```json
{"id":"pbc_1382793637","listRule":null,"viewRule":null,"createRule":null,"updateRule":null,"deleteRule":null,"name":"auditprobe","type":"base","fields":[{"autogeneratePattern":"[a-z0-9]{15}","help":"","hidden":false,"id":"text3208210256","max":15,"min":15,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},{"autogeneratePattern":"","help":"","hidden":false,"id":"text724990059","max":0,"min":0,"name":"title","pattern":"","presentable":false,"primaryKey":false,"required":true,"system":false,"type":"text"},{"help":"","hidden":false,"id":"number848901969","max":10,"min":0,"name":"score","onlyInt":false,"presentable":false,"required":false,"system":false,"type":"number"},{"help":"","hidden":false,"id":"select2063623452","maxSelect":0,"name":"status","presentable":false,"required":false,"system":false,"type":"select","values":[ ...<truncated>
```

Rust 200:
```json
{"createRule":null,"created":"2026-11-30 12:32:48.107Z","deleteRule":null,"fields":[{"autogeneratePattern":"[a-z0-9]{15}","help":"","hidden":false,"id":"text3208210256","max":15,"min":15,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},{"autogeneratePattern":"","help":"","hidden":false,"id":"text724990059","max":0,"min":0,"name":"title","pattern":"","presentable":false,"primaryKey":false,"required":true,"system":false,"type":"text"},{"help":"","hidden":false,"id":"number848901969","max":10,"min":0,"name":"score","onlyInt":false,"presentable":false,"required":false,"system":false,"type":"number"},{"help":"","hidden":false,"id":"select2063623452","maxSelect":0,"name":"status","presentable":false,"required":false,"system":false,"type":"select","values":["open","closed"]},{"help":"","hidden":false,"id":"file2252471652","ma ...<truncated>
```

Differences:

- `body: $.fields[4].mimeTypes: go=[] rust=null (type list vs NoneType)`

### 63 — `record.create_invalid_explicit_id`

`POST /api/collections/auditprobe/records`

Go 400:
```json
{"data":{"id":{"code":"validation_min_text_constraint","message":"Must be at least 15 character(s).","params":{"min":15}}},"message":"Failed to create record.","status":400}
```

Rust 400:
```json
{"data":{"id":{"code":"validation_min_text_constraint","message":"Must be at least 15 character(s)."}},"message":"Failed to create record.","status":400}
```

Differences:

- `body: $.data.id: missing_in_rust=['params'] extra_in_rust=[]`

### 67 — `record.patch_null_field`

`PATCH /api/collections/auditprobe/records/r00000000000002`

Go 200:
```json
{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000002","score":5,"status":"","title":"beta"}
```

Rust 200:
```json
{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000002","score":5,"status":"[]","title":"beta"}
```

Differences:

- `body: $.status: go="" rust="[]"`

### 69 — `collection.update_invalid_rule`

`PATCH /api/collections/auditprobe` — Rust truncated.

Go 400:
```json
{"data":{"listRule":{"code":"validation_invalid_rule","message":"Invalid rule. Raw error: invalid or incomplete filter expression."}},"message":"Failed to update collection.","status":400}
```

Rust 200:
```json
{"createRule":null,"created":"2026-11-30 12:32:48.107Z","deleteRule":null,"fields":[{"autogeneratePattern":"[a-z0-9]{15}","help":"","hidden":false,"id":"text3208210256","max":15,"min":15,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},{"autogeneratePattern":"","help":"","hidden":false,"id":"text724990059","max":0,"min":0,"name":"title","pattern":"","presentable":false,"primaryKey":false,"required":true,"system":false,"type":"text"},{"help":"","hidden":false,"id":"number848901969","max":10,"min":0,"name":"score","onlyInt":false,"presentable":false,"required":false,"system":false,"type":"number"},{"help":"","hidden":false,"id":"select2063623452","maxSelect":0,"name":"status","presentable":false,"required":false,"system":false,"type":"select","values":["open","closed"]},{"help":"","hidden":false,"id":"file2252471652","ma ...<truncated>
```

Differences:

- `status: go=400 rust=200`
- `body: $: missing_in_rust=['data', 'message', 'status'] extra_in_rust=['createRule', 'created', 'deleteRule', 'fields', 'id', 'indexes', 'listRule', 'name', 'system', 'type', 'updateRule', 'updated', 'viewRule']`

### 72 — `pagination.page_not_a_number`

`GET /api/collections/auditprobe/records?page=abc&perPage=abc`

Go 400:
```json
{"data":{},"message":"Something went wrong while processing your request.","status":400}
```

Rust 200:
```json
{"items":[{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000002","score":5,"status":"[]","title":"beta"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000001","score":3,"status":"closed","title":"alpha"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"2pj8mzixmvdz03n","score":0,"status":"","title":"unknown"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"00fe1k29sztf3e6","score":2,"status":"","title":"blank"}],"page":1,"perPage":30,"totalItems":4,"totalPages":1}
```

Differences:

- `status: go=400 rust=200`
- `body: $: missing_in_rust=['data', 'message', 'status'] extra_in_rust=['items', 'page', 'perPage', 'totalItems', 'totalPages']`

### 73 — `sort.empty_string`

`GET /api/collections/auditprobe/records?sort=`

Go 200:
```json
{"items":[{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000001","score":3,"status":"closed","title":"alpha"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000002","score":5,"status":"","title":"beta"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"acp1lt14fkwgrkk","score":0,"status":"","title":"unknown"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"wajvs8lrl22n9ke","score":2,"status":"","title":"blank"}],"page":1,"perPage":30,"totalItems":4,"totalPages":1}
```

Rust 200:
```json
{"items":[{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000002","score":5,"status":"[]","title":"beta"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"r00000000000001","score":3,"status":"closed","title":"alpha"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"2pj8mzixmvdz03n","score":0,"status":"","title":"unknown"},{"collectionId":"pbc_1382793637","collectionName":"auditprobe","doc":"","id":"00fe1k29sztf3e6","score":2,"status":"","title":"blank"}],"page":1,"perPage":30,"totalItems":4,"totalPages":1}
```

Differences:

- `body: $.items[0].id: go="r00000000000001" rust="r00000000000002"`

### 86 — `settings.patch_invalid_sender`

`PATCH /api/settings` — Rust truncated.

Go 400:
```json
{"data":{"meta":{"senderAddress":{"code":"validation_is_email","message":"Must be a valid email address."}}},"message":"An error occurred while saving the new settings.","status":400}
```

Rust 200:
```json
{"backups":{"cron":"","cronMaxKeep":3,"s3":{"accessKey":"","bucket":"","enabled":false,"endpoint":"","forcePathStyle":false,"region":""}},"batch":{"enabled":false,"maxBodySize":0,"maxRequests":50,"timeout":3},"logs":{"logAuthId":false,"logIP":true,"maxDataSize":0,"maxDays":5,"minLevel":0},"meta":{"accentColor":"#1055c9","appName":"Acme","appURL":"http://localhost:8090","hideControls":false,"senderAddress":"not-an-email","senderName":"Support"},"rateLimits":{"enabled":false,"excludedIPs":[],"rules":[{"audience":"","duration":3,"label":"*:auth","maxRequests":2},{"audience":"","duration":5,"label":"*:create","maxRequests":20},{"audience":"","duration":1,"label":"/api/batch","maxRequests":3},{"audience":"","duration":10,"label":"/api/","maxRequests":300}]},"s3":{"accessKey":"","bucket":"","enabled":false,"endpoint":"","forcePathStyle":false,"region":""},"smtp":{"authMethod":"","enabled":fals ...<truncated>
```

Differences:

- `status: go=400 rust=200`
- `body: $: missing_in_rust=['data', 'message', 'status'] extra_in_rust=['backups', 'batch', 'logs', 'meta', 'rateLimits', 's3', 'smtp', 'superuserIPs', 'trustedProxy']`


## Appendix B — case-inventory method

Counts in §3.5 were produced by parsing every `tests/compat/cases/*.json` with Python (`json.load`), then counting `method`, `expected_status`, `path`, body length, and the presence of `page=`, `sort=`, non-ASCII characters, auth-refresh/impersonate/OTP/OAuth2/MFA/rateLimits/sql/crons/meta/import/realtime substrings. The 13 `compare_body:none` and 11 `compare_content_length:false` entries were cross-checked against status/method to confirm they are HEAD/204/304 responses and transport/chunking exceptions rather than body-comparison opt-outs.

## Appendix C — files and lines cited

| File | Lines | Use |
|---|---|---|
| `tests/compat/diff_api.py` | 63-105 | default keys/normalizers/headers, mask regexes |
| `tests/compat/diff_api.py` | 796-801 | `mask_ids`, `mask_timestamps` |
| `tests/compat/diff_api.py` | 862-882 | header normalisation (`Vary`, `Content-Disposition`) |
| `tests/compat/diff_api.py` | 1094-1195 | comparison logic |
| `tests/compat/diff_api.py` | 1213-1270 | golden capture from `go_base` (line 1248) |
| `tests/compat/diff_api.py` | 1396-1430 | xfail/XPASS enforcement |
| `tests/compat/cases/70_unique_email.json` | all | the only validation case |
| `tests/compat/cases/91_backups.json` | 89, 148 | content-length opt-outs |
| `tests/compat/cases/97_logs.json` | 87, 105, 123, 141, 159, 177, 195, 213, 264 | content-length opt-outs |
| `tests/compat/cases/60_records_multipart.json` | 103 | narrowed header set |
| `tests/compat/cases/65_batch_multipart.json` | 129 | narrowed header set |
| `tests/compat/cases/90_file_serving.json` | 318, 330 | empty header set (304 cases) |
| `tests/compat/README.md` | 16, 308-310, 465-470 | coverage and gap claims |
| `README.md` | 11, 121-127 | advertised results and contract |
| `docs/compat-matrix.md` | 12, 17, 41-42, 82 | parity claims |
| `docs/progress.md` | 442 | batch `params` claim |
| `crates/ferrobase-schema/src/error.rs` | 12-46 | `ValidationError` has no `params` |
| `crates/ferrobase-schema/src/value.rs` | 384-390 | messages without Go's trailing period |
| `crates/ferrobase-schema/src/field.rs` | 1029-1031 | `mimeTypes`/`thumbs` default `null` |
| `crates/ferrobase-api/src/auth_api.rs` | 458 | divergent "auth collection context" message |
| `crates/ferrobase-api/src/email_api.rs` | 1412, 2218 | tests asserting the divergent message |
| `crates/ferrobase-api/src/records.rs` | 527-535 | empty-id fix (stale Playwright comment) |
| `tests/playwright/tests/admin-records.spec.js` | 1-10 | stale empty-id comment |
| `tests/playwright/tests/admin-logs.spec.js` | 1-8 | stale logs-filter comment |
