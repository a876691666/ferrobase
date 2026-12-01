# T10 — Match PocketBase SQLite operating profile

- **Status:** done (2026-12-01) — aux pool, logs/retention, record read retry; direct-connection and write-path exceptions documented.
- **Blocked by:** none
- **Blocks:** T15

## Context

Audit: missing journal_size_limit/cache_size/_defensive; busy_timeout derived from queryTimeout; no SQLITE_BUSY retry; pool 8 vs PB 120/20.

## Scope

- Set `busy_timeout(10000)`, `journal_mode(WAL)`, `journal_size_limit(200000000)`, `synchronous(NORMAL)`, `foreign_keys(ON)`, `temp_store(MEMORY)`, `cache_size(-32000)`, `_defensive=1`.
- Use `--queryTimeout` as a context deadline, not the lock-wait budget.
- Add the PB-style retry loop (12 attempts) for busy/locked.
- Set data/aux pool defaults to 120/20; no override knob in the first cut.

## Acceptance

- Pragma values are asserted in tests.
- Busy retry is covered by a lock-contention test where feasible.
- Pool sizes match the ADR; docs updated.

## Tests

- Pragma/retry/pool tests; backup drill smoke.

## Files

- `crates/ferrobase-db/src/lib.rs`
- `crates/ferrobase-db/tests/sqlite_profile.rs`
- `crates/ferrobase-core/src/app.rs`
- `crates/ferrobase-cli/src/main.rs`

## Implementation record (database layer, done)

`crates/ferrobase-db/src/lib.rs` + `crates/ferrobase-db/tests/sqlite_profile.rs`.

### Pragmas — matches `core/db_connect.go`

`configure` now applies, on **every** connection (writer, pooled readers,
transaction scopes), in PocketBase's order:

1. `sqlite3_db_config(SQLITE_DBCONFIG_DEFENSIVE, on)` — Go's `_defensive=1`.
   rusqlite exposes the same entry point as
   `Connection::set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)`
   (`rusqlite::config`), so this is a real implementation, not a stubbed
   config: `PRAGMA writable_schema=ON` is silently ignored and
   `PRAGMA journal_mode=OFF` returns `wal`.
2. `busy_timeout` (first, because the connection must block on busy before the
   WAL switch, exactly like PB's DSN comment).
3. `journal_mode = WAL`, `journal_size_limit = 200000000`,
   `synchronous = NORMAL`, `foreign_keys = ON`, `temp_store = MEMORY`,
   `cache_size = -32000`.

`_defensive=1` is applied before the pragmas, matching modernc's
`applyDefensiveConfig` order. `PRAGMA writable_schema=ON` therefore cannot be
used by collection sync; no Ferrobase code depends on it.

### Lock wait vs query deadline — separated

New `DatabaseOptions { busy_timeout, query_timeout: Option<Duration>,
read_pool_size }` and `Database::open_with_options(path, options)`. The other
constructors delegate:

- `open` → defaults: 10 s busy, 30 s query, 120 readers.
- `open_with_busy_timeout` → caller value, defaults otherwise.
- `open_with_timeouts(path, busy, query)` → both, zero query disables only the
  deadline (unchanged contract).
- `DatabaseOptions::auxiliary()` → same profile with a 20-connection pool.
- `Database::read_pool_size()` exposes the configured size.
- A zero pool size is rejected with `Error::Build`.

The query deadline stays a SQLite progress-handler interrupt
(`Error::QueryTimeout`, "context deadline exceeded") and never influences the
`busy_timeout` pragma. `with_conn_retry` arms **one** deadline across all
attempts, like PB's single `context.WithTimeout` around `execLockRetry`.

### Busy/locked retry — matches `core/db_retry.go`

- `LOCK_RETRY_INTERVALS_MS = [50, 100, 150, 200, 300, 400, 500, 700, 1000]`
  and `LOCK_RETRY_MAX_ATTEMPTS = 12` (13 total executions).
- `lock_retry_delay(attempt)` reproduces Go's 1-based indexing quirk (first
  sleep is 100 ms; 50 ms is never reached) and clamps to 1 s.
- `is_locked_sqlite_error` / `Error::is_lock_error` match the primary
  `SQLITE_BUSY`/`SQLITE_LOCKED` codes **and** PB's `database is locked` /
  `table is locked` texts.
- `retry_on_lock(op)` is the public async helper (non-lock errors are terminal).
- `Database::with_conn_retry` retries a read, returning the pooled connection
  before each sleep.
- `Database::with_write_retry` retries a single-statement write, releasing the
  writer lock before each sleep.
- `Database::transaction` now takes `FnMut` and retries the whole unit after a
  rollback (a failed `COMMIT` is rolled back by rusqlite's drop handler), so a
  retry can never apply a partial transaction.
- Inside a `TransactionScope`, `with_write_retry` executes once: only the scope
  owner can retry a doomed batch transaction.

### Tests

`cargo test -p ferrobase-db` — 30 tests, all passing (17 unit + 4 migrations
parity + 9 `sqlite_profile`), including:

- exact pragma profile read back from the writer and a pooled reader;
- defensive mode enabled on both, with `writable_schema` / `journal_mode=OFF`
  suppression;
- default 120 pool, `DatabaseOptions::auxiliary()` = 20, custom size, zero-size
  rejection;
- 10 s `busy_timeout` with a 120 ms query deadline (long query interrupted
  fast);
- full retry schedule/policy (12 retries, 100 ms … 1 s);
- real `SQLITE_BUSY` contention from a second connection, for
  `with_write_retry` and `transaction`, asserting retry and exactly-once
  application.

`cargo fmt -p ferrobase-db` and
`cargo clippy -p ferrobase-db --all-targets -- -D warnings` are clean.
(`cargo fmt --all -- --check` still reports an unrelated pre-existing
formatting diff in `crates/ferrobase-files/src/mime.rs`, owned by T11; it was
not touched.)

## Core wiring (done)

`crates/ferrobase-core/src/app.rs::bootstrap` now opens the main database with:

```rust
let db = Database::open_with_options(
    db_path,
    DatabaseOptions::default() // fixed 10 s lock wait, 120 readers
        .with_query_timeout(self.config.query_timeout),
)
.await?;
```

Bootstrap tests assert the fixed 10-second `busy_timeout` and the independent
`--queryTimeout` query deadline.

## Deviations / follow-ups

1. **Auxiliary pool:** `App` now opens `auxiliary.db` at bootstrap with
   `DatabaseOptions::auxiliary()` (20 readers, fixed 10 s busy timeout) and
   exposes `App::aux_db()`. Logs list/stats/delete/item and settings-driven log
   retention use that pool; a bootstrap test asserts the 20-reader size and the
   same busy timeout as `data.db`.
2. **Request-log writer:** the background writer deliberately keeps one
   dedicated `rusqlite::Connection` open across batches on its blocking thread
   (same shape as PocketBase's batch logger). It is not a per-request
   connection and is documented in `request_log.rs`; moving it onto the pool
   would add contention without changing the observable log rows.
3. **Cron/auxiliary backup paths:** `cron.rs` and the backup upload path still
   open short-lived auxiliary connections for one-shot maintenance/VACUUM and
   file upload. These are control-plane operations, not request reads; they are
   documented as exceptions rather than pooled.
4. **Request-path retry:** record list/view/auth-column/existence/rule reads,
   plus collection/auth/files/OTP/MFA/OAuth2/email/settings reads, use
   `Database::with_conn_retry` (12-attempt PocketBase schedule). Writes use
   `Database::with_write_retry` for single statements and
   `Database::with_write_transaction` for multi-statement units (record
   create/update, collection save/delete, password/OTP clean-up pairs); the
   standalone record DELETE retries its `BEGIN IMMEDIATE` scope as a whole.
   Batch items still execute once inside the batch scope (the scope owner
   retries); bootstrap/cron control-plane writes and the `view_fields` schema
   probe stay on `with_write`.
5. **Live contention test:** retry policy is covered by unit tests, and
   `crates/ferrobase-api/tests/write_retry_contention.rs` now drives the real
   router against an external `BEGIN IMMEDIATE` writer (20 ms app
   `busy_timeout`): transient lock → HTTP record create succeeds with exactly
   one row; persistent lock → PocketBase's 400 failure envelope with no row;
   auth lookup/`_authOrigins` stay live. The `Config::with_db_busy_timeout`
   knob exists so tests can force the application-level retry loop.

These are recorded here rather than silently claimed as full parity.

## T10 completion notes

- `crates/ferrobase-db/src/lib.rs`: added `with_conn_result` bridge for the
  auxiliary/log store error type.
- `crates/ferrobase-core/src/app.rs`: pooled `aux_db`, bootstrap/shutdown,
  async retention through the pool.
- `crates/ferrobase-api/src/logs_api.rs`: all log handlers use the aux pool.
- `crates/ferrobase-api/src/records.rs`: production read paths use
  `with_conn_retry`; test-only closures stay on `with_conn`.
- Validation: `cargo test -p ferrobase-core --lib` 98 passed;
  `cargo test -p ferrobase-api --lib` 580 passed.
