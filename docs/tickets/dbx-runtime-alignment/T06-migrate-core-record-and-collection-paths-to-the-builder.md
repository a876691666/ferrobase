# T06 — Migrate core record and collection paths to the builder

- **Status:** todo
- **Blocked by:** T03, T04, T05
- **Blocks:** T08, T15

## Context

Move production data access from raw format! SQL to ferrobase-dbx without changing the HTTP contract. Keep ferrobase-filter as the filter renderer.

## Scope

- Replace record CRUD/list/aggregate SQL in `ferrobase-api/src/records.rs` and collection/schema paths in `ferrobase-core` with builder queries.
- Keep `ferrobase-filter::Expr::to_sql` output via `SqlExpr`; no filter dependency on dbx.
- Review hot-path query plans with `EXPLAIN QUERY PLAN`.
- Run the full compat suite; add cases for any changed behavior.

## Acceptance

- No raw `format!` SQL remains in the migrated record/collection paths.
- All existing tests and 272 compat cases pass.
- Hot-path plans are recorded in the ticket notes.

## Tests

- Workspace tests, compat suite, query-plan review.

## Files

- `crates/ferrobase-api/src/records.rs`
- `crates/ferrobase-api/src/collections.rs`
- `crates/ferrobase-core/src/*`
- `tests/compat/*`
