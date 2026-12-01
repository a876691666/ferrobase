# T02 — CRUD query builders and execution

- **Status:** done (2026-12-01)
- **Blocked by:** T01
- **Blocks:** T03, T04

## Context

With expressions and params in place, add the dbx surface for SELECT/INSERT/UPSERT/UPDATE/DELETE and low-level queries. Routing comes in T03, so this ticket uses an explicit connection/builder handle.

## Scope

- Add `Builder` trait with `select`, `insert`, `upsert`, `update`, `delete`, `new_query`, `generate_placeholder`, `quote`, `query_builder`.
- Add `Query`/`SelectQuery` with `where_`, `and_where`, `or_where`, `order_by`, `limit`, `offset`, `one`, `all`, `execute`, `row`, `column`, `count`.
- SQLite dialect: `INSERT ... ON CONFLICT (...) DO UPDATE SET ...` for upsert.
- Integration tests against a temporary SQLite database for each statement and for parameter binding.

## Acceptance

- CRUD works against SQLite with bound params only.
- `execute` returns affected rows; `one`/`all` scan rows without panics.
- `cargo test -p ferrobase-dbx` passes.

## Tests

- SQLite integration tests; SQL shape assertions.

## Validation

- `cargo test -p ferrobase-dbx`: 6 raw-expression unit tests, 9
  `tests/crud.rs` SQLite integration tests, 11 T01 expression tests and 5
  doctests pass (31 total).
- `cargo clippy -p ferrobase-dbx --all-targets -- -D warnings` passes.
- `cargo fmt --all` applied.
- Public API: `Builder`, `QueryBuilder`, `SqliteBuilder`, `Query`,
  `SelectQuery`, `Row`, `FromRow`, `FromValue`, `RawExpr`; new `DbxError`
  variants for database, row and raw-expression failures.
- Bind semantics regression: queries bind `serde_json::Value` through an
  explicit SQLite conversion (`TEXT` without JSON quotes, booleans as
  `INTEGER` 0/1), asserted against the raw database columns.
- `RawExpr` was added during integration review so `ferrobase-filter`'s
  `SqlExpr { sql, params }` boundary can compose with `NewExp`/`And`/`Or` and
  `SelectQuery::where_` with rebased `?N` placeholders (needed by T06).

## Files

- `crates/ferrobase-dbx/src/query.rs`
- `crates/ferrobase-dbx/src/builder.rs`
- `crates/ferrobase-dbx/src/raw.rs`
- `crates/ferrobase-dbx/src/error.rs`
- `crates/ferrobase-dbx/src/lib.rs`
- `crates/ferrobase-dbx/tests/crud.rs`