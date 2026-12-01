# T06a — Migrate record API paths to dbx

- **Status:** todo
- **Blocked by:** T03, T04, T05
- **Blocks:** T08, T15

## Context

Split of T06. The record endpoints are the largest raw-SQL surface; migrate them after the query layer and Model exist.

## Scope

- Move create/update/delete/list/view/aggregate/file-record SQL in `ferrobase-api/src/records.rs` to `ferrobase-dbx`.
- Keep `ferrobase-filter` as `SqlExpr` input; no raw value interpolation.
- Review hot-path query plans (`EXPLAIN QUERY PLAN`) and record them.
- Add/extend compat cases for any observable change.

## Acceptance

- No raw `format!` SQL remains in the migrated record paths.
- Workspace tests and the existing compat suite pass.

## Tests

- Workspace tests; compat suite; query-plan review.

## Files

- `crates/ferrobase-api/src/records.rs`
- `crates/ferrobase-api/src/view_query.rs`
- `crates/ferrobase-api/src/pick_fields.rs`
- `tests/compat/*`
