# dbx migration inventory (T06)

Raw SQL hotspots that the dbx migration has to cover, measured at commit
`541d6b3`. Counts are `format!` + `prepare(` + `execute_batch(` occurrences,
not lines of SQL.

| File | Count | Main categories |
|---|---:|---|
| `crates/ferrobase-api/src/records.rs` | 172 | list/count/filter/sort, view/create/update/delete, auth-record flows, file fields, expand, batch, aggregates |
| `crates/ferrobase-api/src/collections.rs` | 48 | list/view/create/update/delete/import/truncate, system collections |
| `crates/ferrobase-schema/src/sync.rs` | 70 | CREATE/ALTER/DROP TABLE, column add/drop/rename, indexes, view materialization |
| `crates/ferrobase-api/src/view_query.rs` | 10 | view query validation/materialization |
| `crates/ferrobase-core/src/collections.rs` | 0 | no raw SQL; uses schema/core helpers |

## Migration order

1. **T06c** schema sync first: DDL is mechanical and gives T06b a smaller
   surface.
2. **T06a** record paths: start with list/count and simple CRUD, then
   auth-record and file paths; keep complex expand/view queries on
   `new_query` with bound params until the builder grows the needed joins.
3. **T06b** collections API after T06c: create/update/delete/import use the
   DDL helpers and `Query`.

## Guardrails

- A raw SQL string is acceptable only through `new_query` with bound params
  for a query the builder cannot express; it must not interpolate values.
- `ferrobase-filter` keeps producing `SqlExpr { sql, params }`; no filter
  dependency on dbx.
- Every moved hot path gets an `EXPLAIN QUERY PLAN` comparison and a compat
  case if behavior could change.
- Do not change HTTP envelopes or rule semantics in a migration ticket.
