# T05 — DDL and schema helpers

- **Status:** todo
- **Blocked by:** T01
- **Blocks:** T06, T07

## Context

dbx exposes CreateTable/AddColumn/CreateIndex etc. The audit shows Ferrobase hand-writes DDL in schema sync. Add a public DDL builder; do not rewrite sync yet.

## Scope

- Add `create_table`, `rename_table`, `drop_table`, `truncate_table`, `add_column`, `drop_column`, `rename_column`, `alter_column`, primary/foreign keys, `create_index`, `create_unique_index`, `drop_index`.
- Use the quoting/placeholder layer; no values interpolated.
- Tests compare generated DDL for representative schema changes and execute it on SQLite.

## Acceptance

- Every DDL helper produces valid SQLite SQL and executes in a test.
- Identifiers are quoted; constraints/columns are not string-concatenated from values.

## Tests

- DDL unit + SQLite integration tests.

## Files

- `crates/ferrobase-dbx/src/schema.rs`
- `crates/ferrobase-dbx/tests/ddl.rs`
