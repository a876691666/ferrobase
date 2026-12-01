# T03 — DualBuilder routing, transactions and cancellation

- **Status:** todo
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

## Files

- `crates/ferrobase-dbx/src/dual.rs`
- `crates/ferrobase-dbx/src/error.rs`
- `Cargo.toml`
- `Cargo.lock`
