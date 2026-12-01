# RFC 0001 — A shared dbx-style query layer for Ferrobase

- **Status:** Proposed; phase 1 (design) only, no implementation started.
- **Date:** 2026-12-01.
- **Baseline:** Ferrobase `9e75405`, PocketBase `022d53e` (v0.42.3).
- **Related:** [`docs/audit/low-level-alignment.md`](../audit/low-level-alignment.md),
  [`docs/DOCS_PARITY.md`](../DOCS_PARITY.md).

## Decision summary

Build a new `ferrobase-dbx` crate that is the single data-access path for
Ferrobase core and plugins, exposing a full **dbx-style** API with Rust
conventions:

- internal query execution and public plugin API share the same builder;
- Rust `snake_case` naming (`select`, `new_query`, `insert`, `upsert`, `update`,
  `delete`), with the Go dbx name documented next to each item;
- Rust equivalents for Go's dynamic `Model`/reflection (a `Model` trait plus an
  optional derive), not a literal port of `interface{}`;
- read/write routing equivalent to PocketBase's `dualDBBuilder`;
- schema/DDL helpers and expression helpers included;
- **default behaviour is strict PocketBase**; Ferrobase extensions become
  explicit opt-ins;
- JS hooks, `pb_hooks`, JS/TS migrations remain intentionally unsupported.

This RFC does not implement the layer. It fixes the API boundary, semantics and
migration/test plan so the implementation can proceed without re-litigating the
design.

## Decisions from the review

| Topic | Decision |
|---|---|
| dbx scope | Internal execution path **and** public dbx-style plugin API |
| Public API level | As much of dbx as practical; core query + expressions + Model/DDL |
| Go-specific features | Rust equivalents (trait/derive); no reflection |
| Audit scope | All functional dependencies, UI/tooling recorded separately |
| Runtime gaps | All aligned, with strict PocketBase defaults |
| JS hooks/migrations | Still unsupported (no JS runtime) |
| Self-implementation | Port PocketBase-authored parts; keep Rust equivalents for PocketBase's third-party deps |
| API naming | Rust `snake_case`, Go names documented |
| Crate | New `ferrobase-dbx`, stable subset re-exported by `ferrobase-plugin-api` |
| Strictness | Default strict PocketBase; existing improvements become opt-in |
| Docs | Docs-first; missing-capability pages added before implementation |
| Missing pages | 5 pages: routing, templates, console, record operations, record proxy |
| Phase 1 | Audit matrix + this RFC; no source changes |
| Acceptance | Unit + integration + compat/golden |
| Model derive | P2, together with the trait and ModelQuery |
| DDL | Public plugin API, matching dbx |
| SQLite profile | Strict PB defaults: 10 s busy timeout, queryTimeout deadline, SQLITE_BUSY retry, 120/20 pool, journal_size_limit/cache_size/_defensive |
| Query cancellation | Public `with_context(CancellationToken)` via `tokio-util`; timeout still applies |
| Filter boundary | Keep `ferrobase-filter` as parser/renderer; dbx accepts a raw SQL+params expression (same split as PB's fexpr → dbx.Expression) |

## Context

PocketBase's data access is built on `dbx v1.13.0` and its own
`core/db*.go`/`db_builder.go` wrapper. `dbx` provides:

- a `Builder` interface (`Select`, `Model`, `Insert`, `Upsert`, `Update`,
  `Delete`, `NewQuery`, DDL methods);
- expressions (`NewExp`, `HashExp`, `Not`/`And`/`Or`, `In`/`Like`/`Between`,
  `Exists`);
- a `Params` map and named placeholders;
- query builders for selects/models and a low-level `Query`.

`core/db_builder.go` adds `dualDBBuilder`, which routes `Select`/`NewQuery` to
the concurrent reader and writes/DDL to the non-concurrent writer.

Ferrobase currently has:

- `ferrobase-db`: `deadpool` read pool, one serialized writer, transactions,
  migrations, PRAGMAs — but no query builder;
- `ferrobase-filter`: PocketBase filter DSL → SQL + params;
- raw `format!` SQL with `?N` binds in the API/record layer.

Consequences:

- data-access code is repetitive and easy to drift between API and plugins;
- there is no public query API for plugin authors;
- read/write routing and transaction scope are conventions rather than one
  enforced path;
- the audit found a public-plugin temptation to write raw SQL that bypasses
  record validation/hooks.

`dbx` itself is internal, not an HTTP contract. The goal is a Rust layer with
equivalent query semantics and a public API that feels close to Go dbx, not a
byte-for-byte port of Go source.

## Goals

1. One query/execution path for core and plugins.
2. A public `ferrobase-dbx` API covering the full dbx concept surface:
   expressions, params, select/insert/upsert/update/delete, model queries,
   DDL, quoting, placeholder generation, read/write dual routing.
3. Rust-idiomatic types and names, with Go dbx names documented as aliases.
4. Strict PocketBase observable behaviour by default.
5. A clear migration path for existing `ferrobase-db` call sites and plugin
   code.
6. Tests that prove SQL/param semantics and observable API behaviour, not just
   type-checking.

## Non-goals

- No JavaScript runtime, `pb_hooks`, JS migrations, or goja-equivalent (ADR
  0002/0005).
- No attempt to reproduce Go reflection. Dynamic `Model` is replaced by a
  `Model` trait + optional derive.
- No change to the HTTP contract in this RFC.
- No new database engine: `rusqlite`/SQLite remains the engine, as `modernc.org/sqlite`
  is PocketBase's third-party engine.
- No UI/dashboard work.

## Crate and public boundary

```text
ferrobase-dbx/
  src/
    lib.rs            re-exports; docs and feature flags
    builder.rs        Builder trait, DualBuilder (read/write routing)
    params.rs         Params, named/positional placeholder handling
    expression.rs     Expression trait, HashExp, NewExp, And/Or/Not, In/Like/...
    query.rs          Query/SelectQuery, execution and row scanning
    model.rs          Model trait, ModelQuery, optional derive
    schema.rs         CreateTable/AddColumn/... DDL queries
    error.rs          DbxError over ferrobase_db::Error
```

`ferrobase-plugin-api` re-exports only the stable subset:

- `Params`, `Expression`, `HashExp`, `NewExp`, `And`, `Or`, `Not`, `In`,
  `Like`, `Between`, `Exists`;
- `Builder`, `Query`, `SelectQuery`, `Model`, `ModelQuery`;
- the error type.

`ferrobase-dbx` depends on `ferrobase-db` (pool/transaction/connection) and
`rusqlite`; it does **not** depend on `ferrobase-core` or `ferrobase-api`.
`ferrobase-core`/`ferrobase-api` depend on it, not the reverse.

## API mapping

Go names are shown for compatibility documentation; the Rust public names are
`snake_case`.

| Go dbx | Rust `ferrobase-dbx` | Notes |
|---|---|---|
| `dbx.Builder` | `Builder` trait | held by `App::db()`/`DualBuilder` |
| `Select(cols...)` | `select(&[&str]) -> SelectQuery` | reader |
| `Model(data)` | `model<M: Model>(&M) -> ModelQuery` | writer by default |
| `NewQuery(str)` | `new_query(&str) -> Query` | SELECT/WITH → reader, else writer |
| `Insert(table, Params)` | `insert(&str, Params) -> Query` | writer |
| `Upsert(table, Params, constraints...)` | `upsert(&str, Params, &[&str]) -> Query` | writer |
| `Update(table, Params, Expression)` | `update(&str, Params, Expr) -> Query` | writer |
| `Delete(table, Expression)` | `delete(&str, Expr) -> Query` | writer |
| `CreateTable` | `create_table(...)` | DDL |
| `RenameTable` | `rename_table(...)` | DDL |
| `DropTable` | `drop_table(...)` | DDL |
| `TruncateTable` | `truncate_table(...)` | DDL |
| `AddColumn` / `DropColumn` / `RenameColumn` / `AlterColumn` | same snake_case | DDL |
| `AddPrimaryKey` / `DropPrimaryKey` | same | DDL |
| `AddForeignKey` / `DropForeignKey` | same | DDL |
| `CreateIndex` / `CreateUniqueIndex` / `DropIndex` | same | DDL |
| `GeneratePlaceholder(i)` | `generate_placeholder(i)` | `?N` for SQLite |
| `Quote` / `QuoteSimpleTableName` / `QuoteSimpleColumnName` | same | identifier quoting |
| `QueryBuilder()` | `query_builder()` | SQLite dialect |
| `Params` | `Params` | ordered key/value map; values `serde_json::Value` |
| `HashExp` | `HashExp` | equality map |
| `NewExp(sql, Params)` | `NewExp` | named `{:name}` placeholders |
| `Not/And/Or` | `not/and/or` | expression combinators |
| `In/NotIn` | `in_/not_in` (or `is_in`) | avoid Rust keyword |
| `Like/OrLike/NotLike/OrNotLike` | `like/or_like/not_like/or_not_like` | pattern helpers |
| `Exists/NotExists` | `exists/not_exists` | subquery expressions |
| `Between/NotBetween` | `between/not_between` | inclusive |
| `fexpr` → `dbx.Expression` (PB `tools/search`) | `SqlExpr { sql, params }` / `raw_expr` | `ferrobase-filter` renders, dbx binds; no circular dependency |
| `Query.WithContext` | `with_context(CancellationToken)` | `tokio-util`; cancel + timeout |
| `Query.WithBuildHook` / `WithExecHook` | `with_build_hook` / `with_exec_hook` | internal hooks, not required for plugins |
| `Query.One` / `All` | `one(&mut M)` / `all()` | typed row scan |
| `Query.Execute` | `execute()` | returns affected rows |
| `Query.Row` / `Column` / `Count` | `row()`, `column()`, `count()` | scan helpers |

The exact set of `Query` conveniences will be finalized against dbx's public
method set during implementation; the table is the contract for the first
implementation.

### Model trait

Rust cannot reproduce Go's reflection-based `Model`. The replacement:

```rust
pub trait Model {
    fn table_name(&self) -> &str;
    fn primary_key(&self) -> String;
    fn db_export(&self) -> Result<Params>;
    fn db_load(&mut self, row: &Row<'_>) -> Result<()>;
}
```

- `ModelQuery::one(&mut model)` calls `db_load`; `all` returns `Vec<M>` with a
  factory/`FromRow` bound.
- An optional `#[derive(Model)]` generates `table_name`/`db_export`/`db_load`
  from field attributes; no runtime reflection.
- The trait is deliberately explicit: no hidden schema inference, no
  `interface{}`-style dynamic map.

### Params and placeholders

- `Params` is an ordered map to keep generated SQL deterministic.
- `NewExp("name = {:name}", Params{"name": ...})` parses named placeholders,
  binds values once and renders `?N` through the builder's placeholder
  generator; repeated names reuse one bind.
- Values are `serde_json::Value` and converted through a single `to_sql_value`
  path; no `format!` interpolation of values.
- Filters from `ferrobase-filter` continue to render `?` + ordered params; the
  dbx layer accepts pre-rendered SQL/params for those call sites.

### Read/write routing and transactions

- `DualBuilder` mirrors `dualDBBuilder`:
  - `select`, `new_query` on SELECT/WITH, `model`/`model_query` for reads →
    concurrent read pool;
  - `insert`, `upsert`, `update`, `delete`, all DDL → single writer.
- A transaction-scoped builder overrides both to the scope connection
  (`transaction_scope`), so all queries inside a scope share the transaction.
- `Query` owns a builder handle and is `Send` but not `Sync`; execution is
  `async` and maps `SQLITE_BUSY`/timeout into `DbxError`.
- `with_context(CancellationToken)` cancels execution; the existing
  `--queryTimeout` deadline still applies. `tokio-util` is the only new
  runtime dependency this RFC adds; if that is unacceptable, a crate-local
  token type can replace it without changing the public shape.

## Strictness policy

Default = PocketBase behaviour. Ferrobase extensions/improvements are opt-in
and must not change default wire/data behaviour:

| Extension / improvement | Default | Opt-in |
|---|---|---|
| `:upper` filter modifier | off (PB rejects) | feature/config |
| `:excerpt` in filters | off (PB rejects) | feature/config |
| TOTP authenticator | off | collection/feature |
| Self-signed IP/localhost TLS | off (PB fails) | `--tls-self-signed` |
| Realtime `Drop` slow-client policy | off (PB blocks) | config |
| S3 retry policy | off (PB no retry) | `FERROBASE_S3_MAX_ATTEMPTS` |
| Streamed 413 vs 400 | strict PB where feasible | n/a |

The audit's observable differences (pragmas, pool sizing, busy timeout, MIME,
ACME cache, notify watcher, realtime policy) are in scope for implementation
after this RFC, but each must preserve the default PB contract.

## Implementation phases

1. **P0 — this RFC + audit docs.** No code.
2. **P1 — crate skeleton.** `Params`, `Expression`, `HashExp`, `NewExp`,
   quoting/placeholder, select/insert/upsert/update/delete; unit tests.
3. **P2 — builder routing + model/schema.** `DualBuilder`, `Model` trait and
   derive, DDL queries; integration tests against SQLite.
4. **P3 — core migration.** Move `ferrobase-api`/`ferrobase-core` record and
   collection paths to the builder; keep `ferrobase-filter` for filters; add
   compat cases for any observable change.
5. **P4 — plugin API.** Re-export the stable subset; document every Go name
   and Rust name; examples.
6. **P5 — runtime gap closure.** Hooks wiring, notify watcher, SQLite profile,
   MIME/ACME/realtime/console decisions from the audit.
7. **P6 — docs.** Update `rust-database`, add dbx mapping/limitations, update
   `DOCS_PARITY`.

## Test plan

- **Unit:** table-driven cases for every expression builder, placeholder
  numbering, identifier quoting, `HashExp` ordering, upsert constraints,
  DDL SQL shape.
- **Integration:** SQLite in-memory/temp DB for select/insert/upsert/update/
  delete/DDL, read/write routing, transaction scope, busy/timeout mapping.
- **Model:** derive + manual implementations, NULL handling, JSON fields,
  unknown columns.
- **Parity:** port dbx unit-test cases where semantics are observable; add
  `tests/compat/cases` entries for any HTTP/data behaviour changed by moving
  core paths.
- **Regression:** existing 272-case differential suite, query/schema fuzz,
  Go-boot data-dir test, backup drill.
- **Docs:** examples compile as doctests or are exercised by a small example
  binary.

## Risks

1. **Scope:** full dbx is large; DDL + model + expression surface can take
   multiple iterations. The RFC keeps P1/P2 shippable independently.
2. **Reflection gap:** `Model` derive must stay explicit; macros can become a
   second schema definition. Mitigate with a single-source test that compares
   derive output to `Collection` fields.
3. **Lifetimes/async:** `Query` holding a pooled connection across await can
   deadlock the 8-connection pool. Prefer short-lived query execution and
   document transaction scopes.
4. **SQL drift:** moving existing hand-written SQL to the builder can change
   query plans. Every migration needs `EXPLAIN QUERY PLAN` review for hot
   paths.
5. **Public API stability:** once re-exported from `ferrobase-plugin-api`,
   changing method names is breaking. Freeze the subset before P4.
6. **Strictness conflicts:** removing existing improvements may break users.
   The opt-in table must be implemented before changing defaults.

## Acceptance criteria

- A plugin can build a select/insert/upsert/update/delete, a model query and a
  DDL query without writing raw SQL.
- Core record/collection paths use the same builder for production queries.
- All new builder unit/integration tests pass; existing compat suite remains
  green.
- Observable defaults match PocketBase; every retained Ferrobase extension is
  documented and opt-in.
- No JS runtime is introduced; no JS hooks/migrations claim is made.
- Docs map every Go dbx name to the Rust name and mark unsupported gaps.

## Open questions

1. ~~Should `Model` derive be in P2 or deferred to P4?~~ Decided: P2.
2. Should `Query::with_context` expose `CancellationToken` or reuse the
   existing timeout only?
3. ~~Does DDL belong in the public plugin API, or is it internal-only?~~
   Decided: public, matching dbx.
4. ~~How many read connections should be configurable?~~ Decided: strict PB
   defaults (120/20), no override knob in the first implementation.
5. ~~Should `ferrobase-filter` render directly through `ferrobase-dbx`, or keep
   the current `Expr::to_sql` + params boundary?~~ Decided: keep the boundary.
   PocketBase itself has fexpr parse into a `dbx.Expression`; the Rust
   equivalent is `ferrobase-filter` producing `SqlExpr { sql, params }` and
   `ferrobase-dbx` accepting it as a raw expression.

## Public plugin subset (T07, frozen)

`ferrobase-plugin-api::dbx` re-exports the stable subset below. It is the
contract plugins may rely on; additions are fine, removals/re-signatures are
breaking. Internal rendering helpers (`BuildContext`, `quote_identifier`,
`generate_placeholder`) stay private.

| Area | Re-exported items |
|---|---|
| Builder | `Builder`, `SqliteBuilder`, `QueryBuilder`, `DualBuilder` |
| SQL | `Query`, `SelectQuery`, `Executable`, `RawExpr`, `SqlExpr` |
| Expressions | `Expression`, `HashExp`, `NewExp`, `And`, `Or`, `Not`, `like`, `not_like`, `is_in`, `not_in`, `between`, `not_between`, `exists`, `not_exists` |
| Values | `Params`, `params`, `Value` |
| Rows | `Row`, `FromRow`, `FromValue`, `ToValue`, `Json` |
| Models | `Model`, `ModelQuery`, `#[derive(Model)]` |
| DDL | `Ddl`, `CreateTable`, `ColumnDef`, `ForeignKeyDef`, `ForeignKeyAction`, `ColumnAlteration`, `create_table`, `add_column`, `drop_column`, `rename_column`, `alter_column`, `rename_table`, `drop_table`, `truncate_table`, `create_index`, `create_unique_index`, `drop_index`, `add_primary_key`, `drop_primary_key`, `add_foreign_key`, `drop_foreign_key` |
| Lifecycle | `CancellationToken` |
| Errors | `DbxError`, `Result` |

Go-name mapping lives in the rustdoc for `ferrobase_plugin_api::dbx`. A
compiling end-to-end example is `crates/ferrobase-plugin-api/examples/query.rs`.
