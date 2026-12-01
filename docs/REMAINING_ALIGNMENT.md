# Remaining alignment work — strict backlog

> Target: **PocketBase v0.42.3** (`022d53e`), assessed 2026-12-01.
> Structure follows the ask-matt main flow: spec → work items, with explicit
> blocking edges and acceptance tests. A work item is closed only by evidence,
> not by a ticket status.
>
> Baseline already passing: 1663 workspace tests, 283/283 differential cases,
> Go↔Ferrobase data-dir boot, 72/72 backup checks. That baseline does **not**
> cover the items below.

## Scope rule

Included: every observable, runtime, performance, verification or
non-intentional architecture gap.

Excluded as **intentional product boundaries** (not bugs, not work items unless
the product changes):

- JavaScript runtime, `pb_hooks`, goja and JS/TS migrations.
- Go plugin ABI and dynamic plugin loading.
- Record/list hook interception (`HookKind` is Bootstrap/Terminate only; ABI v2).
- Admin UI branding/assets being Ferrobase-specific.
- `ferrobase update` and `migrate down` for Go's built-in JS migrations
  (compile-time Rust migration model).
- `ferrobase_plugin_api::dbx` not re-exporting internal `BuildContext` helpers.

Everything else is a work item.

---

## P0 — runtime and failure semantics

| ID | Gap / current evidence | Acceptance | Blocked by |
|---|---|---|---|
| **W1** | Production writes never call `with_write_retry`; record/collection/auth/settings/OTP/MFA/OAuth2/email writes use `with_write`/`transaction`. PB retries busy/locked writes. **2026-12-01 (`w1-retry-work`):** record create/update (HTTP and internal) and delete now use `Database::with_write_transaction` / a retried standalone delete scope; core collection save/delete/truncate, settings save, OTP/MFA rows, `_authOrigins`/`_externalAuths` rows and auth-record updates use the single-statement or transaction retry helper. Residual: batch item writes execute once inside the batch scope (retried by the scope owner once batch retry lands), bootstrap/cron control-plane writes, and the `view_fields` probe stay on `with_write`. | Transient external write lock: create/update/delete succeeds within 12-attempt budget; persistent lock returns PB-compatible envelope; multi-statement unit retried atomically via transaction, not a partially retried statement. | — |
| **W2** | `Database::transaction` is outside the fair transaction gate; only `begin_transaction_scope` takes it. SQL endpoint and core collection writes can race a DELETE scope. | Concurrent `/api/sql` write + record DELETE + collection save serializes on one writer, no `SQLITE_BUSY` leak, no deadlock; rollback tests unchanged. | — |
| **W3** | `with_conn_retry` is only in `records.rs`; collection/auth/files/settings/OTP/MFA/OAuth2/email reads still use `with_conn`. **2026-12-01 (`w1-retry-work`):** collection list/filter/item probes, collection-cache load, auth lookups, files record/view-file lookups, OTP/MFA/OAuth2/email reads and settings load use `with_conn_retry`; moved-value closures now borrow/clone. Live non-record contention test: HTTP `auth-with-password` lookup + `_authOrigins` side-row write under an external writer. | Transient lock on collection list and auth lookup succeeds; at least one non-record live contention integration test. | — |
| **W4** | Auxiliary 20-reader pool is used only by logs API and retention. Still direct: request-log writer, backup `VACUUM INTO` aux snapshot, cron log cleanup/`PRAGMA optimize`. | All non-exclusive aux operations use `App::aux_db()`; exclusive `VACUUM`/one-shot maintenance documented; test asserts aux pool size/profile. | — |
| **W5** | Standalone DELETE opens/configures a new SQLite connection per request and starts its own transaction; benchmark Rust/Go = 0.54×/0.27×/0.32× (c=1/8/32). | Reuse writer/transaction connection or warm transaction pool; 3-round c=8/c=32 ≥0.8× Go, or residual gap accepted with profiling evidence. | W2 |

## P1 — observable contract items still 🟡 or unproven

| ID | Gap / current evidence | Acceptance | Blocked by |
|---|---|---|---|
| **W6** | Batch: JSON + multipart work; `application/x-www-form-urlencoded` batch bodies pending. Rust also rejects duplicate unique values inside one batch where Go permits them (uncommitted rows invisible to Go's app-level check). | Go-oracle differential cases for form batch with `@jsonPayload`, files, limits, and duplicate-unique semantics; 3/3 or explicit documented decision. | — |
| **W7** ✅ closed | Filter relation joins: a joined collection's non-empty `listRule` is now applied as Go's extra constraint in client filters and dotted sorts (`nil` still gates); SQL-function arguments may traverse relation paths; `:each` keeps Go's multi-value all-match guard and `:length` is ignored on non-multi fields. Evidence: 291/291 differential cases (8 new joined-rule filter/sort cases, 0 xfail) plus live-SQL schema and HTTP API tests. | Differential filter/sort cases for each item, including multi-valued relations and forbidden joins; no xfail. | — |
| **W8** | OAuth2: redirect/auth works; provider-specific user-info edge fields remain partial. | Provider fixture matrix comparing mapped fields and token envelope; remove 🟡 or document each unsupported provider field. | — |
| **W9** | MFA password flow is marked 🟡 in the contract matrix; exact delta is not proven. | Differential case for `401 {mfaId}` → second factor → token, including wrong/expired factors. | — |
| **W10** | `POST /api/sql` is marked 🟡; exact result/metadata/transaction behavior is not proven. | Differential cases for SELECT/INSERT/UPDATE/DELETE, multi-statement, transaction and error envelopes; remove 🟡 or document delta. | — |
| **W11** | View collection create/query/delete is marked 🟡. | Go/Rust cases for materialized fields, sample rows, dry-run and deletion; remove 🟡 or document delta. | — |
| **W12** | `PUT /api/collections/import` is marked 🟡; imported view fields are regenerated rather than following Go's exact import path. | Import fixture with view collection comparing fields, indexes, rules and `_collections` rows; exact match or documented delta. | — |
| **W13** | `POST .../meta/dry-run-view` is marked 🟡. | Differential dry-run response for fields/sample/errors. | — |
| **W14** | `settings/test/email`, `settings/test/s3`, Apple secret are marked 🟡. | Each response and side effect compared to Go, including failure modes. | — |
| **W15** | Rate limiting: expired tokens are rejected before the limiter; batch sub-requests skip inline CRUD checks. | Differential tests for token-expiry/limiter order and concurrent batch sub-requests. | — |
| **W16** | Go's internal OTP limiter is absent. | OTP resend windows and lockout behavior match Go, including concurrent requests. | — |
| **W17** | Cron expressions are evaluated in UTC, not PocketBase's schedule semantics. | Cron timezone/DST differential test. | — |
| **W18** | Backup restore does not expose an S3 download cap (20 GiB library default). | Go-compatible cap setting/behavior and test. | — |
| **W19** | Realtime default now blocks like PB, but Ferrobase has a 64-slot burst buffer and concurrent per-client fan-out where Go is unbuffered/sequential. | Slow-client differential test; prove buffer unobservable or remove it. | — |
| **W20** | MIME detection ports main `mimetype` signatures but exotic formats use documented `infer` fallbacks. | Fixture corpus comparing stored `Content-Type` for the documented format list. | — |
| **W21** | ACME Go `autocert.DirCache` interop warns/re-issues for a PocketBase cache with separate per-host certificates. | Migration test for normal and per-host caches; re-issuance explicitly reported. | — |

## P2 — extension/API and internal architecture

| ID | Gap / current evidence | Acceptance | Blocked by |
|---|---|---|---|
| **W22** | Public plugin record pipeline is partial: dbx `Model`/queries/DDL exist, but no `app.Save`-equivalent running validation, rules, files and realtime effects. | If scheduled: public record API with parity tests for validation/rules/files/realtime; otherwise move this row to intentional non-goals in `PARITY_STATUS.md`. | — |
| **W23** | No `Record` proxy/dynamic field access equivalent. | If scheduled: typed proxy with field/file/relation helpers and plugin migration note; otherwise classify as intentional. | W22 |
| **W24** | Internal record/cascade SQL still has structural skeletons: list page/count, `sort.join_sql()`, `COUNT(*)`/`SELECT 1` wrappers, `json_each EXISTS`, no-op update, two installer `_superusers` deletes. Values are bound. | Every site represented by a dbx expression/helper; no value interpolation; SQL/error-text tests unchanged. | — |

## P3 — verification gaps

| ID | Gap / current evidence | Acceptance | Blocked by |
|---|---|---|---|
| **W25** | Performance only covers loopback, defaults, 500 read records, 3 rounds. No 10k/100k records, file upload concurrency, TLS/remote hop, or sustained soak. | Add those scenarios, report memory/WAL growth and paired ratios. | W5 |
| **W26** | Retry evidence is policy/unit-level plus one read-lock test; no end-to-end HTTP write/read contention against an external SQLite writer. **2026-12-01 (`w1-retry-work`):** `crates/ferrobase-api/tests/write_retry_contention.rs` holds a real external `BEGIN IMMEDIATE` with a 20 ms app `busy_timeout`: transient lock → HTTP record create 200 and exactly one row; persistent lock → PocketBase `400 {"data":{},"message":"Failed to create record.","status":400}` with zero rows; a concurrent collection read and `auth-with-password` stay live. WAL does not block readers behind a writer, so the read half proves liveness (not a forced read `SQLITE_BUSY`); read retry remains covered by the db-layer busy-injection test. | HTTP contention tests for write and read, asserting retry success and PB-compatible failures. | W1, W3 |

## Suggested order

1. **W1–W3** — retry/fairness correctness under contention.
2. **W5** — DELETE connection reuse (largest measured performance gap).
3. **W4** — aux pool completion.
4. **W6–W21** — close each 🟡/unproven row with a differential test or an
   explicit unsupported decision.
5. **W24** — dbx structural completeness (architecture).
6. **W22–W23** — only if the plugin extension boundary expands.
7. **W25–W26** — broaden performance/concurrency evidence.

## Mapping to the contract matrix

Every remaining non-intentional row in
[`compat-matrix.md`](compat-matrix.md) maps to a work item: batch → W6; filter →
W7; OAuth2/MFA/SQL/view/import/dry-run/settings-test → W8–W14; rate limit/OTP/
cron → W15–W17; backup → W18; realtime → W19; MIME → W20; ACME → W21;
record/plugin API → W22–W23; internal SQL → W24. The excluded non-goals are
listed at the top.