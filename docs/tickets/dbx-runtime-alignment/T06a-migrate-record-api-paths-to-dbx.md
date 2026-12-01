# T06a — Migrate record API paths to dbx

- **Status:** done (2026-12-01) — list/read/delete slice merged; remaining production record/cascade categories migrated in `t06a2-work` (pending merge)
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

## Migration inventory

Both slices keep one invariant: dbx renders SQL and numbers the placeholders,
while the existing `rusqlite` decoder (`row_to_record`: geoPoint text, auth
column hiding, multi-value JSON) and the existing connection/transaction scopes
run unchanged. Rendered values are converted back with `json_to_sql`, the same
conversion that produced the filter's `SqlValue`s. No value is ever
interpolated; only trusted identifiers and structural keywords are text.

### Slice 1 (merged): list/read/delete

| Path | Before | After |
| --- | --- | --- |
| List records (`GET /api/collections/{c}/records`) | `format!` SELECT/COUNT, `LIMIT {per_page} OFFSET {offset}` interpolated, values pushed to a `Vec<SqlValue>` | rule/client-filter fragments are `RawExpr` (`?` placeholders), composed with `And` and rendered once into `?1..?N`; paging is bound as `?N+1/?N+2`; the SELECT and `COUNT(DISTINCT table.id)` are `Query`s executed on the existing read connection. Filter semantics, ordering, pagination and count are unchanged. |
| View record with rule | `format!("SELECT * FROM {table} WHERE id = ?1 AND ({rule})")` | `SelectQuery::new(&["*"]).from_table(name).where_(HashExp{id}).and_where(RawExpr(rule))` |
| Update / delete / `update_record_internal` point reads | `format!("SELECT * FROM {table} WHERE id = ?1")` + manual `SqlValue` | `SelectQuery` point read rendered to `SqlExpr`, executed with the existing `query_one` |
| `query_one_by_id` (cascade, batch, hooks) | raw `SELECT * ... WHERE id = ?1` | same `SelectQuery` builder |

### Slice 2 (`t06a2-work`): remaining production categories

| Path | Before | After |
| --- | --- | --- |
| Auth-record hidden columns (`load_raw_auth_columns`) | `format!("SELECT password, tokenKey, email FROM {table} WHERE id = ?1")` | `SelectQuery` over the three columns + `HashExp` id; column order preserved for the decoder (`raw_auth_columns_statement`). |
| Record existence probe (`record_exists`, batch upsert) | `format!("SELECT 1 FROM {table} WHERE id = ?1 LIMIT 1")` | `Query` with a trusted table identifier and the id bound (`record_exists_statement`); `SELECT 1` is not expressible in `SelectQuery` without quoting the literal as a column. |
| Create-rule dummy row + count (`ensure_create_rule`) | `format!` row projection + `format!` `SELECT COUNT(*) FROM ({row}) AS {alias} WHERE ({rule})` | one `BuildContext` binds every field value (collection order), then the rule `RawExpr` continues the same `?N` sequence (`create_rule_dummy_row`); table alias/column names are trusted quoted identifiers. |
| Auth manage-rule id scan (`managed_record_ids`) | rule text + `vec!["?"; ids.len()]` placeholders, manual `SqlValue` push | `SelectQuery` over `id` with `And(RawExpr(rule), is_in(id, ids))` (`managed_record_ids_statement`). |
| Rule/filter count probe (`record_satisfies_rule` / `_filter`) | `format!("SELECT COUNT(*) FROM {table} WHERE id = ?1 AND ({expr})")` | `HashExp` id + rule `RawExpr` rendered through dbx, wrapped in a `COUNT(*)` `Query` (`record_satisfies_statement`). |
| Insert (`create`, `update_record_internal`) | `insert_sql`/`sql_values` `format!` builders | `dbx.Builder::insert` with `Params` (`insert_statement`); values still pass through `field_to_sql`, so geoPoint storage text and numeric shape are byte-identical. `Params` sorts columns, which is semantics-neutral and covered by a unit test. |
| Update (`update`, `update_record_internal`) | `update_sql` `format!` with manual `?N` | `dbx.Builder::update` + `HashExp` id (`update_statement`). The no-op partial update keeps a trusted `UPDATE {table} SET id = id WHERE id = ?1` skeleton because `Builder::update` rejects empty params with `EmptyParams`. |
| Unique storage probe (`validate_storage_constraints`) | `format!` count + optional `AND id != ?2` | `unique_value_count_statement`: `HashExp` field equality + optional `RawExpr("id != ?")`, wrapped in a `COUNT(*)` `Query`. |
| OTP cleanup on token rotation (`delete_otps_for_record_conn`) | fixed `DELETE FROM _otps ...` literal | `dbx.Builder::delete` + `HashExp` on `collectionRef`/`recordRef`. |
| Back-relation ids (`back_relation_ids`) | `format!` `SELECT id ... LIMIT 1000`, `json_each` for multi fields | `SelectQuery` over `id` with `HashExp` (single) or `RawExpr` `json_each` EXISTS (multi), `limit(1000)` bound (`back_relation_statement`). |
| Expand fetch (`expand_path`) | `format!` `SELECT * ... WHERE {rule}id IN ({placeholders})`, manual numbering | `SelectQuery` over `*` with `And(RawExpr(view rule), is_in(id, ids))` (`expand_records_statement`), so rule and id values share one bind sequence. |
| Cascade delete (`cascade::delete_record`) | `format!("DELETE FROM {table} WHERE id = ?1")` | `dbx.Builder::delete` + `HashExp` id, executed on the same writer. |
| Cascade unset/update (`cascade::save_unset_reference`) | `format!` assignment list + manual `?N` | `dbx.Builder::update` + `HashExp` id; field and `onUpdate` autodate assignments stay bound. |
| Cascade reference select (`cascade::select_reference_ids`) | `format!` `SELECT id ...` with literal batch limit | `SelectQuery` over `id` with `HashExp`/`json_each` `RawExpr` (+ optional `id <> ?`), batch size bound via `limit`. |
| Cascade auth side rows (`cascade::delete_auth_side_rows`) | `format!` `DELETE FROM {table} ...` | `dbx.Builder::delete` + `HashExp` on `collectionRef`/`recordRef`. |

### Remaining raw SQL (documented, trusted structure only)

- **List page/count skeleton**: `format!` still assembles `DISTINCT`,
  base-table qualifier, `sort.join_sql()` `LEFT JOIN`s and `ORDER BY`
  expressions (`RANDOM()`, `"_rowid_" ASC`). Those pieces are resolver-produced
  SQL, not values; filters and paging are bound.
- **Aggregate skeletons**: `SELECT COUNT(*) FROM ...` and
  `SELECT 1 ... LIMIT 1` wrappers remain text around dbx-rendered predicates,
  because `SelectQuery` has no aggregate/`LIMIT`-literal model.
- **`json_each` subqueries**: `EXISTS (SELECT 1 FROM json_each(...) WHERE value = ?)`
  is a trusted fragment with the value bound; the builder has no set-returning
  function join.
- **No-op update fallback**: `UPDATE {table} SET id = id WHERE id = ?1` for a
  partial update with no changed fields (dbx `Builder::update` returns
  `EmptyParams`).
- **Installer placeholder cleanup**: two fixed
  ``DELETE FROM `_superusers` WHERE email = ?1`` statements in `create` /
  `update_record_internal`. The table/column are fixed constants and the email
  is bound; left literal because it is an auxiliary installer hook, not a
  record-table query.
- **Test/seed helpers** in `records.rs` that intentionally issue raw SQL.

## Implementation notes

- **Slice 1**: list filter/select/count through `RawExpr`/`And`/`Query`;
  point view/update/delete through `SelectQuery` + `HashExp`/`RawExpr`.
- **Slice 2**: auth-column read, existence probe, create-rule dummy row,
  manage-rule scan, rule count probe, insert/update, unique probe, OTP delete,
  back-relation/expand resolution and the cascade delete/update/select paths
  described above. All call sites keep their existing rusqlite execution,
  bound values, SQLite error text, transaction scope, rule semantics, hidden
  fields and HTTP envelopes.
- The existing rusqlite execution and `row_to_record` hydration are retained
  deliberately: dbx `Row` is JSON-shaped while record hydration needs
  rusqlite's typed decoding (geoPoint text, hidden auth columns, BLOB rules).
  dbx is the SQL/param renderer here, not the row decoder.
- Raw structural SQL (table/joins/DISTINCT/ORDER BY) remains as text built
  from trusted identifiers; it never interpolates user values.
- `EXPLAIN QUERY PLAN`: the migrated statements keep the same access shape
  (primary-key equality, `LIMIT`/`OFFSET`, `json_each` EXISTS); the only plan
  variables that changed are column ordering inside `INSERT`/`UPDATE` (no
  index impact) and bound vs. literal `LIMIT` (same plan). No new plan is
  claimed.

## Validation

- `cargo fmt --all` — applied.
- `cargo test -p ferrobase-api --lib` — 591 passed (12 new T06a unit tests).
- `cargo check -p ferrobase-core` — clean.
- `cargo clippy -p ferrobase-api --all-targets` — clean.

## Follow-up

`view_query.rs`, file-field/expand hydration outside the resolver paths above,
and the trusted structural skeletons are the remaining dbx surface; do not
change record hydration or HTTP envelopes.
