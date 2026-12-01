# T06c — Migrate schema sync DDL to dbx

- **Status:** done (2026-12-01)
- **Blocked by:** T05
- **Blocks:** T06b, T15

## Context

Split of T06. `ferrobase-schema/src/sync.rs` is the DDL-heavy table/column/index synchronizer; move it to the T05 helpers without changing emitted SQL semantics.

## Scope

- Replace hand-written CREATE/ALTER/DROP/INDEX SQL in `crates/ferrobase-schema/src/sync.rs` with `ferrobase-dbx` DDL helpers.
- Preserve byte-level schema names/constraints and the existing table-diff behavior.
- Add schema-sync tests covering create/alter/rename/drop/index.
- Run the Go-open/data-dir test after schema changes.

## Acceptance

- Schema sync uses dbx DDL helpers; generated SQL semantics unchanged.
- Schema-sync and data-dir tests pass.

## Tests

- Schema sync tests; Go-boot data-dir test.

## Files

- `crates/ferrobase-schema/src/sync.rs`
- `crates/ferrobase-schema/src/index.rs`
- `tests/*`

## Implementation notes

- `sync.rs` now renders table/column/index DDL through the T05 helpers:
  `create_table`, `rename_table`, `drop_table`, `truncate_table`,
  `add_column`, `drop_column`, `rename_column`, `create_unique_index` and
  `drop_index`. `index.rs` is unchanged: collection indexes are still parsed
  and rebuilt by `IndexExpr::build()` because they support `IF NOT EXISTS`,
  `COLLATE`, `WHERE` and expression columns that the simple `create_index`
  helper cannot express.
- **Quoting.** The helpers quote identifiers with `"..."`; PocketBase's `dbx`
  uses backticks, and that text is observable through `sqlite_master` and the
  raw SQLite errors forwarded to the collections API. `pocketbase_ddl` /
  `requote_identifiers` translate the helper output back to backtick
  identifiers, copying single-quoted literals verbatim (the GeoPoint
  `'{"lon":0,"lat":0}'` default keeps its embedded quotes). Statements are
  byte-identical to the pre-migration output.
- **`IF [NOT] EXISTS`.** The helpers have no `IF EXISTS` drop variant, so the
  clause is added to the helper-rendered quoted statement
  (`DROP TABLE IF EXISTS`, `DROP INDEX IF EXISTS`); `CREATE INDEX IF NOT
  EXISTS` still comes from `IndexExpr::build()`.
- **Documented raw-SQL exceptions.** Views (`CREATE VIEW` / `DROP VIEW`, view
  materialization) are outside the T05 surface. Empty/duplicate column
  definitions and dotted table names keep the previous hand-rendered
  statement: the builder refuses them before emitting SQL, while PocketBase
  executes the statement and lets SQLite report `near ")": syntax error`,
  `duplicate column name` or (for `pdot.`) `unknown database`. Names with
  surrounding whitespace also use the raw path because the helpers trim
  identifiers while PocketBase quotes the stored value verbatim.
- No schema names, constraints, column ordering, index definitions or
  `IF [NOT] EXISTS` clauses changed; records/collections APIs and other crates
  were not touched.

## Validation

- `cargo fmt --all` — clean.
- `cargo test -p ferrobase-schema` — 62 unit, 98 integration and 2 doctests
  pass. New coverage: `tests/sync.rs` runs create/alter/rename/drop/index
  against a temporary file-backed SQLite database (reopening it to prove the
  commit), asserts the `sqlite_master` text stays backtick-quoted, checks
  identifiers containing `"`/backtick and the GeoPoint default, and pins the
  dotted-name failure; `sync.rs` unit tests pin the emitted SQL for every
  migrated helper statement and the non-verbatim fallback.
- `cargo test -p ferrobase-core` — 93 tests pass.
- `cargo test -p ferrobase-api raw_error_matches_go_text` — 2 tests pass (the
  dotted-name `unknown database` import text and the reserved-table create
  error).
- `cargo clippy -p ferrobase-schema --all-targets -- -D warnings` — clean.
- `FERROBASE_BIN=target/debug/ferrobase GO_BIN=<pocketbase v0.42.3 oracle>
  node tools/compat/go-boot-rust-dir.mjs` — PASS: Go PocketBase booted the
  Ferrobase-created data dir, read the record/settings, restored the Ferrobase
  backup, and both servers saw the same 8 Go-compatible `_migrations` rows.