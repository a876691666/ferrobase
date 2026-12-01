# ADR 0006 — A shared dbx-style query layer

## Status

Accepted as design (2026-12-01). Implementation has not started; the phased
plan is in [`docs/specs/dbx-runtime-alignment.md`](../specs/dbx-runtime-alignment.md).

## Context

PocketBase's data access is built on `dbx v1.13.0` and its own
`core/db_builder.go` `dualDBBuilder`. Ferrobase has `ferrobase-db` (pool,
transactions, migrations) and `ferrobase-filter` (filter DSL), but no query
builder: record/collection code composes SQL with `format!` and `?N` binds.
There is no public query API for plugins, no single read/write routing path,
and no shared expression/parameter model.

The audit in
[`docs/audit/low-level-alignment.md`](../audit/low-level-alignment.md) also
found runtime gaps: only 2 of PocketBase's 88 hooks are wired, the `.notify/`
watcher is missing, SQLite's operating profile differs, MIME detection uses a
different signature database, the ACME cache is not interoperable, and
realtime drops slow clients where PocketBase blocks.

## Decision

1. Build a new `ferrobase-dbx` crate as the single query/execution path for
   core and plugins.
2. Expose a full dbx-style API with Rust `snake_case` names and Go names in the
   documentation: expressions, params, select/insert/upsert/update/delete,
   model queries, DDL, quoting, placeholder generation and read/write routing.
3. Replace Go reflection with an explicit `Model` trait plus an optional derive.
   DDL helpers are public, matching dbx.
4. Keep `ferrobase-filter` as the filter parser/renderer. It produces
   `SqlExpr { sql, params }`; dbx accepts that as a raw expression. This mirrors
   PocketBase's own `fexpr` → `dbx.Expression` split and avoids a cycle.
5. Default to strict PocketBase behaviour. Ferrobase extensions (TOTP,
   `:upper`, self-signed IP TLS, realtime drop policy, S3 retries) become
   opt-in and may not change default wire/data behaviour.
6. Match PocketBase's SQLite profile: 10 s busy timeout, query timeout as a
   context deadline, `SQLITE_BUSY` retry, 120/20 pool and the missing PRAGMAs.
7. Add `Query::with_context(CancellationToken)` via `tokio-util`; the query
   timeout remains in force.
8. Keep the deliberate no-JS boundary: no `pb_hooks`, no JS/TS migrations.

## Consequences

- One data-access path replaces ad-hoc SQL; plugin authors get a documented
  API instead of raw SQL.
- The public API becomes a compatibility commitment. The stable subset must be
  frozen before `ferrobase-plugin-api` re-exports it.
- The core record/collection migration is the riskiest part: query-plan drift
  and transaction/lifetime mistakes are possible, so every moved path needs
  tests and an `EXPLAIN QUERY PLAN` review where hot.
- Strict defaults may break users of the existing extensions until opt-in
  flags exist; the flags are part of the plan, not an afterthought.
- The runtime gaps are implemented in separate tickets, not hidden inside the
  query-layer work.

## Alternatives rejected

- **Keep raw SQL only.** Smallest diff, but leaves no public API and keeps the
  existing drift.
- **Port Go dbx literally, including reflection/`interface{}`.** Poor Rust
  ergonomics and a large macro/runtime cost; the `Model` trait covers the same
  use cases explicitly.
- **Let `ferrobase-filter` depend on dbx and emit expressions directly.**
  Creates a layering cycle and couples a parser to a query builder; the
  `SqlExpr` boundary is the same split PocketBase uses.
- **Fix only dbx and defer runtime gaps.** Leaves silent hook failures and
  operator-visible differences; the audit work is part of this decision.
