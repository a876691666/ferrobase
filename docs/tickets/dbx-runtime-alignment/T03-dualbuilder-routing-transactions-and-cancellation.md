# T03 — DualBuilder routing, transactions and cancellation

- **Status:** done (2026-12-01)
- **Blocked by:** T02
- **Blocks:** T06, T07

## Context

PocketBase routes SELECT/WITH to the concurrent reader and writes/DDL to the writer. Ferrobase must do the same through one builder, with transaction-scope override and the existing query timeout plus a cancellation token.

## Scope

- Add `DualBuilder` over `ferrobase_db::Database` read/write handles and a transaction-scoped builder.
- Route `select`/`new_query` (SELECT/WITH) and model reads to the read pool; writes and DDL to the writer.
- Add `with_context(CancellationToken)` (tokio-util) while keeping `--queryTimeout` as a deadline.
- Map SQLITE_BUSY/timeout into `DbxError`; add retry tests where practical.

## Acceptance

- Routing tests prove SELECT uses the reader and INSERT/UPDATE/DELETE use the writer.
- A transaction scope sends every query to the transaction connection.
- Cancellation and timeout both abort a long query with a typed error.

## Tests

- Routing/tx/cancel integration tests; existing db tests.

## Implementation notes

- `DualBuilder` implements T02's `Builder`, so it reuses the existing SQL
  rendering (identical `?N` output), and adds `execute`, `all`, `one`, `row`,
  `column` and `count`. Read helpers call `Database::with_conn` through
  `with_conn_until`; `execute` calls `Database::with_write` through
  `with_write_until`. Both `ferrobase_db` entry points already consult
  `SCOPED_CONNECTION`, so an active `TransactionScope` overrides the routing
  without a second builder type. `Ddl` implements the new `Executable` trait,
  so DDL goes through the writer route too.
- `Executable` (`Query`, `SelectQuery`, `Ddl`) exposes only the rendered
  `SqlExpr`, its count form and an optional token. `DualBuilder` execution and
  the statements' own execution methods share the same private helpers, so no
  SQL is rendered twice. `Query`'s count keeps the
  `SELECT COUNT(*) FROM (<sql>)` wrapper; `SelectQuery`'s count keeps ignoring
  paging.
- `Query::with_context`/`SelectQuery::with_context` attach a
  `tokio_util::sync::CancellationToken` builder-style. `ferrobase_db` checks the
  token inside the SQLite progress handler used for `--queryTimeout`
  (`with_query_deadline`), so a CPU-bound recursive CTE is interrupted with
  `SQLITE_INTERRUPT` instead of only dropping a future. A pre-cancelled token
  fails before the statement runs (and before the writer lock is taken).
  `ferrobase_db::Error` gained `Cancelled` and `is_cancelled`; the query
  deadline still applies and the first of deadline/token wins.
- `DbxError` gained typed `Cancelled`, `Busy` (SQLITE_BUSY/SQLITE_LOCKED) and
  `QueryTimeout { timeout }` variants. `From<ferrobase_db::Error>` maps
  `Cancelled`, `QueryTimeout` and the rusqlite busy/locked error codes before
  falling back to `Database(String)`, so callers never match on messages.

## Validation

- `cargo fmt --all` — clean (`cargo fmt --all --check` passes).
- `cargo test -p ferrobase-dbx` — 60 tests pass: 14 lib unit tests, 9
  `tests/crud.rs`, 10 `tests/ddl.rs`, 7 `tests/dual.rs`, 11
  `tests/expressions.rs` and 9 doctests.
- `cargo test -p ferrobase-db` — 16 unit tests and 4
  `tests/migrations_parity.rs` tests pass, including the new cancellation
  tests.
- `cargo clippy -p ferrobase-dbx -p ferrobase-db --all-targets -- -D warnings`
  — clean.
- `tests/dual.rs` proves: a SELECT (structured and raw `WITH`) completes while
  the writer lock is held, while `execute` waits for it; a transaction scope
  makes reads see uncommitted writes and the pool does not until commit; a
  rolled-back scope discards both; DDL executes on the writer; a pre-cancelled
  token returns `DbxError::Cancelled` without touching the connection;
  cancelling during a 100M-row recursive CTE interrupts it promptly and leaves
  the connection reusable; the `--queryTimeout` deadline maps to
  `DbxError::QueryTimeout { timeout }`; a write against a locked database maps
  to `DbxError::Busy`.
- `ferrobase-db` tests cover `with_conn_until`/`with_write_until`
  pre-cancellation and progress-handler interruption of a long read.

## Files

- `crates/ferrobase-dbx/src/dual.rs`
- `crates/ferrobase-dbx/src/query.rs`
- `crates/ferrobase-dbx/src/error.rs`
- `crates/ferrobase-dbx/src/lib.rs`
- `crates/ferrobase-dbx/tests/dual.rs`
- `crates/ferrobase-dbx/Cargo.toml`
- `crates/ferrobase-db/src/lib.rs`
- `crates/ferrobase-db/Cargo.toml`
- `Cargo.toml`
- `Cargo.lock`