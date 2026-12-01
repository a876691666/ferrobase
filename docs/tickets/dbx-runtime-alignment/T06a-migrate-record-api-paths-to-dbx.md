# T06a — Migrate record API paths to dbx

- **Status:** in progress — list/read/delete slice done; remaining production categories being migrated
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

## Partial migration inventory

This slice (branch `t06a-records`) migrates the list and point-read paths. Row
hydration stays in `records.rs`: dbx renders the statement and numbers the
placeholders, then the existing `rusqlite` decoder (`row_to_record`: geoPoint
text, auth column hiding, multi-value JSON) runs unchanged. Rendered values are
converted back with `json_to_sql`, the same conversion that produced the
filter's `SqlValue`s.

Migrated:

| Path | Before | After |
| --- | --- | --- |
| List records (`GET /api/collections/{c}/records`) | `format!` SELECT/COUNT, `LIMIT {per_page} OFFSET {offset}` interpolated, values pushed to a `Vec<SqlValue>` | rule/client-filter fragments are `RawExpr` (`?` placeholders), composed with `And` and rendered once into `?1..?N`; paging is bound as `?N+1/?N+2`; the SELECT and `COUNT(DISTINCT table.id)` are `Query`s executed on the existing read connection. Filter semantics, ordering, pagination and count are unchanged. |
| View record with rule | `format!("SELECT * FROM {table} WHERE id = ?1 AND ({rule})")` | `SelectQuery::new(&["*"]).from_table(name).where_(HashExp{id}).and_where(RawExpr(rule))` |
| Update / delete / `update_record_internal` point reads | `format!("SELECT * FROM {table} WHERE id = ?1")` + manual `SqlValue` | `SelectQuery` point read rendered to `SqlExpr`, executed with the existing `query_one` |
| `query_one_by_id` (cascade, batch, hooks) | raw `SELECT * ... WHERE id = ?1` | same `SelectQuery` builder |

Not migrated (raw SQL remains in `records.rs`):

- **Create path**: `insert_sql`/`sql_values` still build the `INSERT` with
  `format!` (2 production callers plus test helpers). Deferred: `Params` is a
  sorted `BTreeMap` and `field_to_sql` normalizes geoPoint storage text, so the
  conversion needs its own exact-bytes test before switching.
- **Update path**: `update_sql` still builds the `UPDATE` with `format!`
  (2 production callers) and keeps the no-op `SET id = id` fallback that
  `Builder::update` rejects with `EmptyParams`.
- **Rule/aggregate probes**: create-rule dummy-row `SELECT COUNT(*)`
  (~line 1776), `record_satisfies_rule` id probe, relation/`IN` existence scans.
- **Auxiliary tables**: installer `DELETE FROM _superusers` (2), plus
  `_mfas`/`_otps`/`_authOrigins`/`_externalAuths`, `revoke_members`, file
  `secret`/`location` lookups.
- **Other point reads**: `SELECT password, tokenKey, email`, `SELECT 1 ...
  LIMIT 1`, `SELECT location`, `SELECT secret`, `SELECT {column}`.
- **Test/seed helpers** in `records.rs` that intentionally issue raw SQL.

Remaining raw statement builders in `records.rs`: roughly 18 SQL literals before
the test modules (24 `SELECT`, 7 `INSERT`, 4 `UPDATE`, 4 `DELETE` literals in
total including tests), `insert_sql` (1), `update_sql` (1 + no-op fallback), and
2 installer `DELETE`s. The list path still uses `format!` for the structural
skeleton (`DISTINCT`, base-table qualifier, relation `LEFT JOIN`s, `ORDER BY`
expressions such as `RANDOM()`/`"_rowid_" ASC`); those pieces are not
expressible in `SelectQuery`, so only the value-bearing filters and paging were
moved to bound parameters.

## Implementation notes

Migrated in this slice:

- **List filter/select/count**: rule/client filter fragments are wrapped in
  `ferrobase_dbx::RawExpr` (anonymous `?` rebased to `?N`), combined with
  `And`, rendered once, and bound through `Query`. `LIMIT`/`OFFSET` are now
  bound parameters instead of interpolated integers. The count query shares
  the same where fragment/params.
- **Point view/update/delete**: `SelectQuery` + `HashExp`/`RawExpr` render
  `SELECT * ... WHERE id = ?` and the rule predicate; values stay bound.
- The existing rusqlite execution and `row_to_record` hydration are retained
  deliberately: dbx `Row` is JSON-shaped while record hydration needs
  rusqlite's typed decoding (geoPoint text, hidden auth columns, BLOB rules).
  dbx is the SQL/param renderer here, not the row decoder.
- Raw structural SQL (table/joins/DISTINCT/ORDER BY) remains as text built
  from trusted identifiers; it never interpolates user values.

Remaining raw SQL (documented, not silently claimed as migrated):

- aggregate endpoints, auth-record flows, file-field/expand hydration,
  auxiliary `_logs`/`_mfa`/`_otp` tables, batch/cascade helpers and test
  fixtures in `records.rs` (`view_query.rs` is separate).
- `sort.join_sql()` relation joins still append SQL built by the sort
  resolver; the where/paging values are bound.
- `EXPLAIN QUERY PLAN`: the list/count structural SQL is unchanged apart from
  bound paging, so the plan is identical; no new plan is claimed.

## Validation

- `cargo check -p ferrobase-api` — clean.
- `cargo test -p ferrobase-api --lib` — 574 passed.
- `cargo test -p ferrobase-api records::` — 79 passed.
- `cargo fmt --all` — applied.

## Follow-up

Finish the remaining categories above as a separate migration slice; do not
change record hydration or HTTP envelopes.
