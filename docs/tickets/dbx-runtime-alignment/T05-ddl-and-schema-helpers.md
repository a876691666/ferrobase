# T05 — DDL and schema helpers

- **Status:** done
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

## Implementation notes

- `create_table` is a typed builder (`ColumnDef`, `ForeignKeyDef`,
  `ForeignKeyAction`) and quotes every identifier with T01's
  `quote_identifier`. Column types (`type_sql`) and defaults (`default_sql`)
  are raw SQL owned by the caller; SQLite rejects bind parameters in DDL, so
  defaults use a literal-expression API rather than bound values.
- SQLite cannot add or drop primary/foreign-key constraints, and cannot change
  an existing column's type, nullability or default in place. `add_primary_key`,
  `drop_primary_key`, `add_foreign_key`, `drop_foreign_key` and the non-rename
  `alter_column` variants return `DbxError::UnsupportedDdl` with the
  table-rebuild alternative instead of emitting SQL SQLite would reject.
  `create_table` still supports table-level primary and foreign keys.
- `add_column` validates SQLite's `ADD COLUMN` rules (no `PRIMARY KEY`/`UNIQUE`,
  `NOT NULL` needs a non-`NULL` default, no `CURRENT_*` or parenthesized
  default).
- `truncate_table` renders `DELETE FROM` as specified; the schema is kept.
- `alter_column` maps `ColumnAlteration::RenameTo` to
  `ALTER TABLE ... RENAME COLUMN` (the only SQLite-supported in-place alter).

## Validation

- `cargo fmt --all` — clean.
- `cargo test -p ferrobase-dbx` — 8 schema unit tests, 10 SQLite integration
  tests (`tests/ddl.rs`), 11 expression tests and 4 doctests pass.
- `cargo clippy -p ferrobase-dbx --all-targets -- -D warnings` — clean.
- `RUSTDOCFLAGS="-D warnings" cargo doc -p ferrobase-dbx --no-deps` — clean.
- The integration tests execute `create_table` (column and table primary keys,
  foreign key + `ON DELETE CASCADE`), `add_column`, `drop_column`,
  `rename_column`, `alter_column` rename, `create_index`,
  `create_unique_index`, `drop_index`, `rename_table`, `drop_table` and
  `truncate_table` against in-memory SQLite, then verify schema, constraints,
  indexes and row data.
