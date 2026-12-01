# T02 — CRUD query builders and execution

- **Status:** todo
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

## Files

- `crates/ferrobase-dbx/src/query.rs`
- `crates/ferrobase-dbx/src/builder.rs`
- `crates/ferrobase-dbx/tests/crud.rs`
