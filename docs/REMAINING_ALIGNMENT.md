# Remaining alignment work

> Strict assessment against **PocketBase v0.42.3** (`022d53e`), 2026-12-01.
> This is a work backlog, not a claim of complete parity. A `🟡` or missing
> row is unfinished until the stated acceptance test passes.

## Baseline already verified

- `cargo test --workspace`: **1663 passed / 0 failed**
- `npm run compat:oracle`: **283/283 cases**, 0 xfail
- `npm run compat:go-boot`: Go boots/authenticates/restores a Ferrobase dir
- `npm run drill:backup`: **72/72**
- `cargo clippy --workspace --all-targets -- -D warnings`: clean

This baseline does not cover the items below.

---

## P0 — runtime/failure semantics

### R1. Production writes do not use PocketBase's busy retry

**Current:** `with_write_retry` is called only from a test. Record create/
update/delete, collection save/delete, auth side tables, settings, OTP/MFA,
OAuth2 and email writes use plain `with_write` or `transaction`.
**PocketBase:** `execLockRetry` retries `SQLITE_BUSY`/`LOCKED` on writes too
(12 attempts, 100 ms → 1 s).
**Acceptance:**
- A transient external write lock makes record create/update/delete succeed
  within the retry budget.
- A persistent lock returns the PB-compatible error envelope, not a generic 500.
- The write unit is retried atomically; multi-statement writes use a retried
  transaction, not a partially retried statement.
**Effort:** L. **Files:** `records.rs`, `collections.rs`, `core/collections.rs`,
auth APIs, `ferrobase-db`.

### R2. `Database::transaction` is outside the fair transaction gate

**Current:** only `begin_transaction_scope` takes the async transaction gate.
`Database::transaction` (SQL endpoint, core collection operations) uses the
shared write connection and can contend with a standalone DELETE scope.
**PocketBase:** one serialized writer/pool; a transaction does not race an
independent write.
**Acceptance:** concurrent `/api/sql` write + record DELETE + collection save
shows one serialized writer, no `SQLITE_BUSY` leak, no deadlock; transaction
semantics and rollback tests unchanged.
**Effort:** M. **Files:** `crates/ferrobase-db/src/lib.rs`, `sql_api.rs`,
`core/collections.rs`.

### R3. Read retry only covers `records.rs`

**Current:** `with_conn_retry` appears only in `records.rs`. Collection
list/view, auth lookups, files, settings, OTP/MFA/OAuth2/email reads still use
`with_conn`.
**PocketBase:** retry applies to all DB executions.
**Acceptance:** a transient lock during collection list/auth lookup succeeds
(not a generic error); add a live contention test for at least one non-record
read.
**Effort:** M. **Files:** `collections.rs`, `auth*.rs`, `files.rs`,
`settings.rs`, `otp_api.rs`, `oauth2_api.rs`, `email_api.rs`, `mfa_api.rs`.

### R4. Auxiliary pool is only used by logs API + retention

**Current:** `App::aux_db()` (20 readers) is used by logs handlers and
settings retention. These still open direct connections:
- request-log writer (`request_log.rs`, one long-lived connection),
- backup `VACUUM INTO` aux snapshot (`ops_api.rs` / cron),
- cron log cleanup and `PRAGMA optimize` (`cron.rs`).
**PocketBase:** auxiliary DB is opened through the same 20-connection profile.
**Acceptance:** all non-exclusive aux operations use the pooled handle; only
explicit exclusive `VACUUM INTO`/one-shot maintenance may open a direct
connection, and a test asserts the aux pool size/profile.
**Effort:** M. **Files:** `request_log.rs`, `ops_api.rs`, `cron.rs`.

### R5. Standalone DELETE opens a fresh SQLite connection per request

**Current:** each standalone delete calls `Connection::open` +
`configure_transaction` + `BEGIN IMMEDIATE`, then closes it. Benchmark:
Rust/Go DELETE is **0.54× / 0.27× / 0.32×** at c=1/8/32.
**PocketBase:** pooled writer, no per-delete connection setup.
**Acceptance:** reuse the writer/transaction connection or a warm transaction
pool; 3-round benchmark reaches ≥0.8× Go at c=8 and c=32, or the residual gap
is explicitly accepted with profiling evidence.
**Effort:** L. **Files:** `ferrobase-db`, `records.rs`, `cascade.rs`.

---

## P1 — observable contract items still marked 🟡

These are already listed as deviations in
[`compat-matrix.md`](compat-matrix.md); they need either a differential test
that closes them or an explicit "not supported" decision.

### R6. Batch urlencoded forms

**Gap:** JSON and multipart batch work; `application/x-www-form-urlencoded`
batch bodies are pending.
**Acceptance:** Go-oracle differential cases for form-encoded batch with
`@jsonPayload`, files and limits; pass 3/3.
**Effort:** M. **Files:** `batch.rs`.

### R7. Filter relation semantics

**Gap:** a joined collection's non-empty `listRule` is only gated, not applied
as an extra constraint; SQL functions with relation-path arguments are rejected;
`:each` keeps any-value semantics instead of Go's multi-value all-match guard;
`:length` keeps `LENGTH()` on non-multi fields where Go ignores it.
**Acceptance:** differential filter/sort cases covering each item, including
multi-valued relations and forbidden joins; pass with no xfail.
**Effort:** L. **Files:** `ferrobase-filter`, `ferrobase-schema`,
`ferrobase-api` filter compiler.

### R8. OAuth2 / MFA / SQL / view / import / settings-test evidence

The matrix marks these 🟡 but does not prove the exact remaining delta:
`OAuth2 redirect + auth`, provider-specific user-info edge fields,
`MFA password flow`, `POST /api/sql`, view collection create/query/delete,
`PUT /api/collections/import`, `POST .../meta/dry-run-view`,
`settings/test/email|s3|apple`.
**Acceptance:** for each row, add a Go/Rust differential case or a fixture
test; either remove 🟡 or document the exact unsupported sub-behavior.
**Effort:** L (split into per-row items).

### R9. Rate limiting / OTP / cron semantics

**Gap:** expired tokens are rejected before the limiter; batch sub-requests
skip inline CRUD checks; Go's internal OTP limiter is absent; cron expressions
are evaluated in UTC rather than the PocketBase schedule's semantics.
**Acceptance:** differential tests for token-expiry order, concurrent batch
sub-requests, OTP resend windows and cron timezone behavior.
**Effort:** M. **Files:** `rate_limit.rs`, `batch.rs`, `otp_api.rs`, `cron.rs`.

### R10. Backup and import edge behavior

**Gap:** backup restore does not expose an S3 download cap (20 GiB library
default); imported view fields are regenerated rather than following Go's
exact import path.
**Acceptance:** Go-compatible cap behavior/config and an import fixture with a
view collection comparing fields and metadata.
**Effort:** M. **Files:** `ferrobase-jobs/backup`, `collections.rs`.

### R11. Realtime slow-client buffer/fan-out

**Gap:** default backpressure now blocks like PB, but Ferrobase has a 64-slot
burst buffer and concurrent per-client fan-out where Go's channel is
unbuffered/sequential. This is a documented deliberate deviation (T13).
**Acceptance:** either prove the buffer is unobservable under the supported
load, or remove it; add a slow-client differential test.
**Effort:** M. **Files:** `ferrobase-realtime/broker.rs`.

### R12. MIME exotic formats and ACME per-host cache edge

**Gap:** MIME detection ports the main `mimetype` signatures with documented
`infer`-only fallbacks; a PocketBase `autocert.DirCache` with separate per-host
certificates cannot be merged without re-issuance (startup warns).
**Acceptance:** fixture corpus comparing stored `Content-Type` for the
documented format list; ACME migration test for normal and per-host caches,
with re-issuance explicitly reported.
**Effort:** M. **Files:** `ferrobase-files/mime.rs`,
`ferrobase-cli/tls.rs`.

---

## P2 — extension/API differences (product decisions)

These are not bugs by the current product boundary; schedule only if the
product goal changes.

### R13. Public plugin record pipeline

**Gap:** `ferrobase_plugin_api::dbx` provides typed `Model`/queries/DDL, but
there is no public `app.Save`-equivalent that runs validation, rules, file
handling and realtime effects. Plugins must use dbx or the HTTP API.
**Acceptance (if scheduled):** a public record API with parity tests for
validation/rules/files/realtime, or keep the documented boundary.

### R14. Record proxy

**Gap:** no `Record` proxy object / dynamic field access equivalent.
**Acceptance (if scheduled):** typed record proxy with field, file and
relation helpers, plus a migration note for plugins.

### R15. Record hooks / JS runtime / Go plugin ABI

**Gap:** only `Bootstrap`/`Terminate` hooks exist; record hook variants were
removed in ABI v2. No `pb_hooks`, goja, JS migrations or Go plugin loading.
**Status:** intentional non-goals (ADR 0005, plugin ABI v2). Do not list as a
bug; revisit only with an explicit product decision.

### R16. Internal raw SQL skeletons

**Gap:** record/cascade still build trusted structural SQL for list pages,
`sort.join_sql()`, `COUNT(*)`/`SELECT 1` wrappers, `json_each` EXISTS, no-op
update and two installer `_superusers` deletes. All values are bound.
**Acceptance (architecture goal):** every such site is represented by a dbx
expression/helper; no string interpolation of values.
**Status:** internal architecture, no observable difference today.

---

## P3 — verification gaps

### R17. Large-data and multi-host performance

Current benchmark: loopback, default settings, 500 read records, 3 rounds.
**Acceptance:** 10k/100k-record runs, file upload concurrency, TLS/remote hop,
and a sustained soak; compare memory/WAL growth.

### R18. Real lock-contention integration tests

Current retry tests are policy/unit-level plus one read-lock test.
**Acceptance:** end-to-end HTTP tests for write and read contention against an
external SQLite writer, asserting retry success and PB-compatible failures.

---

## Suggested order

1. **R1/R2/R3** — write/read retry and transaction fairness (correctness under
   contention).
2. **R5** — DELETE connection reuse (biggest measured performance gap).
3. **R4** — aux pool completion.
4. **R6–R12** — close each 🟡 row with a differential test or an explicit
   unsupported decision.
5. **R17/R18** — broaden performance/concurrency evidence.
6. **R13–R16** only if the product boundary changes.