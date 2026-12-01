# T06c — Migrate schema sync DDL to dbx

- **Status:** todo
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
