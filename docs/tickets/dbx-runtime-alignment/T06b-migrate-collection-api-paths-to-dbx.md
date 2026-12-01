# T06b — Migrate collection API paths to dbx

- **Status:** todo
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
