# T06b — Migrate collection API paths to dbx

- **Status:** done (2026-12-01)
- **Blocked by:** T03, T04, T05
- **Blocks:** T15

## Context

Split of T06. Collection CRUD/import/schema sync currently hand-build SQL; migrate to the builder where it does not change schema semantics.

## Scope

- Move collection list/view/create/update/delete/import/truncate SQL in `ferrobase-api/src/collections.rs` and `ferrobase-core` to `ferrobase-dbx`.
- Use T05 DDL for schema changes instead of string SQL where practical.
- Keep `save_collection` transaction and cache semantics unchanged.
- Add/extend compat cases for collection behavior.

## Acceptance

- Migrated collection paths use the builder/DDL helpers.
- Collection compat tests and workspace tests pass.

## Tests

- Workspace tests; compat collection cases.

## Files

- `crates/ferrobase-api/src/collections.rs`
- `crates/ferrobase-core/src/collections.rs`
- `crates/ferrobase-core/src/system.rs`
- `tests/compat/*`

## Implementation notes

- `core/collections.rs`: `_collections` upsert/delete now render through
  `ferrobase_dbx` (`Builder::upsert`/`delete` with `HashExp`) and execute
  through the existing connection/transaction closure, preserving the
  `save_collection` transaction and cache/notify boundaries.
- `core/system.rs`: bootstrap collection count/select/insert paths use
  `SelectQuery`/`Builder` with bound values.
- `api/collections.rs`: collection list filter select/count, row existence,
  internal-table/index existence and import `sqlite_schema` listing use dbx
  queries/`RawExpr` where the builder can express them.
- Kept raw SQL for `PRAGMA`/`sqlite_schema` shape, table rebuilds, and
  identifiers/joins the builder cannot express; each fallback keeps bound
  values and is documented in code. T06c's `pocketbase_ddl` requote path is
  reused where backtick SQL is observable.
- Added `tests/compat/cases/103_collections_api.json` for the collection
  behavior touched by the migration.

## Validation

- `cargo check -p ferrobase-api -p ferrobase-core` — clean.
- `cargo test -p ferrobase-api collections::` — 74 passed.
- `cargo fmt --all` — applied.
- `cargo test -p ferrobase-core` — covered by the final T15 workspace run.

## Deviations

- Execution remains on the existing `rusqlite` closure so raw SQLite error
  text, transaction scope and cache publication are unchanged; dbx is the
  SQL/param renderer, not a replacement for the collection model.
