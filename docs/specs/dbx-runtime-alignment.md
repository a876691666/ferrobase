# Spec — dbx query layer and PocketBase runtime alignment

- **Status:** implemented; final validation recorded in T15.
- **Baseline:** Ferrobase `9e75405`, PocketBase `022d53e` (v0.42.3).
- **Glossary:** [`CONTEXT.md`](../../CONTEXT.md).
- **Decision record:** [`docs/adr/0006-dbx-query-layer.md`](../adr/0006-dbx-query-layer.md).
- **Design detail:** [`docs/rfc/0001-dbx-layer.md`](../rfc/0001-dbx-layer.md).
- **Audit evidence:** [`docs/audit/low-level-alignment.md`](../audit/low-level-alignment.md).
- **Migration inventory:** [`docs/audit/dbx-migration-inventory.md`](../audit/dbx-migration-inventory.md).
- **Ticket tracker:** [`docs/tickets/dbx-runtime-alignment/README.md`](../tickets/dbx-runtime-alignment/README.md).

## Problem

Ferrobase implements the PocketBase v0.42.3 observable contract without a
shared data-access layer. Record and collection code writes SQL with
`format!` and `?N`, plugins have no query API, and read/write routing is a
convention rather than an enforced path. At the same time the audit found
runtime differences that are invisible to clients but real to operators:
unwired record hooks, no `.notify/` watcher, a different SQLite operating
profile, a different MIME signature database, a non-interoperable ACME cache,
and a lossy realtime slow-client policy.

The docs also lack pages for five PocketBase extension surfaces that Ferrobase
does not implement: routing, templates, console commands, record operations
and the record proxy. Users currently have to infer that from a table.

## Goals

1. One dbx-style query/execution path for `ferrobase-core`, `ferrobase-api`
   and plugins.
2. A documented public `ferrobase-dbx` API with expressions, params, CRUD,
   model queries, DDL and read/write routing.
3. Strict PocketBase defaults; Ferrobase extensions are opt-in.
4. Close the runtime gaps found by the audit, or explicitly document why a gap
   is out of scope (JS hooks and JS migrations).
5. Add the five missing extension pages before claiming parity.
6. Prove the work with unit, integration and compat/golden tests.

## Non-goals

- No JavaScript runtime, `pb_hooks`, `pb_migrations/*.js`, or goja equivalent.
- No Go reflection/`interface{}` port; `Model` is a trait plus derive.
- No change to the HTTP/SSE contract in this spec.
- No replacement of SQLite, bcrypt, JWT or image codecs; those are PocketBase's
  third-party dependencies too.
- No dashboard redesign. UI assets stay out of the runtime contract.

## Architecture

```text
ferrobase-api / ferrobase-core
        │
        ├── ferrobase-filter  (DSL → SqlExpr { sql, params })
        │
        └── ferrobase-dbx      (expressions, Builder, Query, Model, DDL)
                 │
                 └── ferrobase-db  (pool, writer, transactions, migrations)
                          │
                          └── rusqlite / SQLite
```

- `ferrobase-dbx` never depends on `ferrobase-core` or `ferrobase-api`.
- `ferrobase-plugin-api` re-exports only the frozen public subset.
- `ferrobase-filter` never depends on `ferrobase-dbx`; it emits
  `SqlExpr { sql, params }`, which dbx accepts as a raw expression. This is the
  same split as PocketBase's `fexpr` → `dbx.Expression`.
- `DualBuilder` sends `select`/`new_query` (SELECT/WITH) and `ModelQuery` reads
  to the read pool; writes and DDL go to the serialized writer. A transaction
  scope overrides both.

## API contract

Rust names are `snake_case`; the Go dbx name is in the RFC mapping table.
Public surface:

- Expressions: `Params`, `Expression`, `HashExp`, `NewExp`, `not/and/or`,
  `in_/not_in`, `like/or_like/not_like/or_not_like`, `exists/not_exists`,
  `between/not_between`, `SqlExpr`.
- Query: `Builder` (`select`, `insert`, `upsert`, `update`, `delete`,
  `new_query`, `model`, DDL methods), `Query`, `SelectQuery`, `ModelQuery`.
- Model: `Model` trait + `#[derive(Model)]`.
- Execution: `one`, `all`, `execute`, `row`, `column`, `count`,
  `with_context(CancellationToken)`.
- DDL: create/rename/drop/truncate table, add/drop/rename/alter column,
  primary/foreign keys, create/drop index.
- Errors: one `DbxError` over `ferrobase_db::Error`, including busy/timeout
  mapping.

## Workstream A — dbx layer

| Ticket | Scope | Blocked by |
|---|---|---|
| **T01** | `ferrobase-dbx` crate: `Params`, `Expression`, `HashExp`, `NewExp`, quoting, placeholder generation, `SqlExpr`, unit tests | — |
| **T02** | `select`/`insert`/`upsert`/`update`/`delete`/`new_query` query builders and execution; integration tests | T01 |
| **T03** | `DualBuilder` read/write routing, transaction-scope override, `with_context`, busy/timeout mapping | T02 |
| **T04** | `Model` trait, `#[derive(Model)]`, `ModelQuery`, row scanning | T02 |
| **T05** | DDL/schema helpers (`create_table`, columns, keys, indexes) | T01 |
| **T06a** | Move record API paths to the builder; filter boundary; query-plan review | T03, T04, T05 |
| **T06b** | Move collection API paths to the builder/DDL helpers | T03, T04, T05, T06c |
| **T06c** | Move schema-sync DDL to the builder/DDL helpers | T05 |
| **T07** | Freeze public subset, re-export from `ferrobase-plugin-api`, examples and API docs | T03, T04, T05 |

## Workstream B — runtime gaps

| Ticket | Scope | Blocked by |
|---|---|---|
| **T08** | Wire record hooks (`RecordCreate/Update/Delete`, list query) or remove the variants; add hook tests | T06a, T07 |
| **T09** | Add `.notify/` watcher and settings/collections reload; test cross-process CLI change | — |
| **T10** | SQLite profile: 10 s busy timeout, queryTimeout deadline, busy retry, 120/20 pool, `journal_size_limit`, `cache_size`, `_defensive` | — |
| **T11** | MIME parity: align signature database/selection so stored `Content-Type` matches PB for the supported formats | — |
| **T12** | ACME cache compatibility with Go `autocert.DirCache`, or documented re-issuance migration | — |
| **T13** | Realtime slow-client default: block like PB; drop policy becomes opt-in | — |
| **T14** | Console log format parity (`INFO`/`DEBUG`, request tree); keep structured logs | — |

## Workstream C — docs

| Ticket | Scope | Blocked by |
|---|---|---|
| **T00** | Add five missing capability pages: routing, templates, console, record operations, record proxy. Current state = unsupported + alternatives + planned; nav and page metadata updated | — |
| **T15** | Final docs: update `rust-overview`, `rust-database`, `DOCS_PARITY`, audit/RFC references; run link checker and site build | T00, T06, T07, T08–T14 |

## Work order

1. **T00** (docs-first, no code) and **T01** (crate scaffold) — independent.
2. **T02**, then **T03** and **T04** and **T05** (T05 can run after T01).
3. **T06** (core migration) and **T07** (public API) — blockers cleared.
4. **T08** after T06/T07; **T09–T14** in parallel once the tree is stable.
5. **T15** last.

A ticket is done only when its acceptance tests pass and its docs claim matches
the code. Runtime-gap tickets may not change default wire/data behaviour unless
the ticket explicitly says so.

## Acceptance

- `cargo test --workspace` passes; new dbx unit/integration tests included.
- The existing compat suite (272 cases at baseline) stays green; any observable
  change has a new case or a documented reason.
- A plugin can build select/insert/upsert/update/delete, a model query and a DDL
  query without raw SQL.
- Record hooks actually fire, or are absent from the public API.
- Cross-process settings/collections change is picked up by a running server.
- SQLite pragmas/pool/timeout/retry match the ADR.
- MIME, ACME, realtime and console tickets have a test or an explicit
  documented deviation with operator impact.
- Five docs pages exist, are linked, and accurately say unsupported where true.
- `docs/DOCS_PARITY.md` and the audit/RFC links remain valid; site link checker
  passes.

## Risks

- Full dbx surface is large; T01–T05 are deliberately shippable increments.
- Moving core SQL can change query plans; hot paths need plan review.
- `Model` derive can become a second schema definition; test it against
  `Collection` fields.
- Public API freeze is a compatibility commitment; do not re-export before T07.
- Removing existing Ferrobase improvements may break users; opt-in flags must
  land with the strict default.
- Runtime tickets touch startup/concurrency; run the backup drill and soak
  smoke after T09/T10/T13.

## Current state

- Audit, RFC, ADR, spec and all tickets exist; T00–T14 are marked done.
- `ferrobase-dbx` provides expressions, `Builder`, `Query`/`SelectQuery`,
  `DualBuilder`, typed `Model`/`ModelQuery`/derive, DDL helpers and cancellation.
- `ferrobase-plugin-api::dbx` freezes the public subset; plugin ABI is version 2
  after removing the never-wired record hook variants.
- Runtime gaps T09–T14 are implemented (notify watcher, SQLite profile, MIME,
  ACME cache, realtime backpressure, console logs).
- T06a is a tested list/read/delete migration slice; the remaining raw record
  SQL is inventoried in its ticket rather than claimed as migrated.
- T10's auxiliary pool direct-connection and request-path retry adoption
  deviations are documented in its ticket.
- T15 owns the final workspace/site/compat validation record.
