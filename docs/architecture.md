# Architecture

> Ferrobase replicates PocketBase's **observable contract**, not its Go code
> shape. This document records the mapping between the two and the Rust design
> decisions behind it.

## 1. Goals and non-goals

**Goals**

1. Open an existing PocketBase `pb_data` directory and serve it.
2. Speak the same REST/SSE protocol, JSON envelopes, filter DSL and JWT format.
3. Serve the upstream dashboard's routes and features under a Ferrobase brand
   layer, so existing dashboard workflows keep working without a UI rewrite.
4. Keep the single-binary, SQLite-first operational model.
5. Replace Go/JS extensions with typed, compile-time Rust hooks.

**Non-goals (v1)**

- goja or any JavaScript server runtime; `pb_hooks/` is ignored.
- Go plugin ABI compatibility.
- Line-by-line translation of `core.App` / `BaseApp`.
- Dynamic plugin loading (WASM/native). The boundary is prepared, not enabled.

## 2. Layering

```text
┌──────────────────────────────────────────────────────────────┐
│ ferrobase-cli        clap: serve / superuser / migrate ...    │
├──────────────────────────────────────────────────────────────┤
│ ferrobase-api        axum: CORS → security → body limit →     │
│                      auth → routes → ApiError                 │
├──────────────────────────────────────────────────────────────┤
│ ferrobase-core       App, Config, hooks, Plugin, collections, │
│                      records, rules, settings                 │
│  ├─ ferrobase-filter   lexer → AST → SQL + bound params       │
│  ├─ ferrobase-db       rusqlite pool(s), pragmas, migrations  │
│  └─ ferrobase-plugin-api  stable event/Expr boundary          │
├──────────────────────────────────────────────────────────────┤
│ SQLite (native, WAL)   pb_data/data.db + storage/ + backups/  │
└──────────────────────────────────────────────────────────────┘
```

The Go `App` interface (199 methods, 88 hooks) is **not** mirrored one-to-one.
Methods are grouped by capability on `App` (config, db, collections, records,
auth, files, logs, jobs) and the hook surface is typed per event.

## 3. Bootstrap sequence

`App::bootstrap()` follows the order that affects compatibility:

```text
ensure data dir
→ open SQLite (WAL, busy_timeout, foreign_keys, synchronous=NORMAL)
→ ensure bootstrap schema (_params, _collections, _migrations)
→ create system collections / sync tables
→ record PocketBase v0.42.3 built-in migration history (_migrations)
→ load or create settings, publish the snapshot and apply log retention
→ remove the restore scratch directory
→ register the default cron jobs (ticker not started)
→ register compile-time plugins
→ fire on_settings_reload (source = Bootstrap)
→ fire on_bootstrap hooks
```

`App::shutdown()` fires `on_terminate` and releases the pool.

The idempotent `IF NOT EXISTS` bootstrap schema means an existing PocketBase
database is not modified on first open. Ferrobase creates the full set of
system collections and records the eight built-in v0.42.3 migrations as applied
history (see `ferrobase_db::POCKETBASE_SYSTEM_MIGRATIONS`), so an old `pb_data`
is served without replaying migrations and a Ferrobase-created `pb_data` can be
opened by the Go binary. Go-owned histories are never modified.

## 4. Data model

PocketBase is **self-describing**: `_collections` stores each collection as JSON
(fields, indexes, rules, options), and collection saves physically add/alter
columns and indexes.

Ferrobase keeps that source of truth:

- `Collection` deserializes the exact `_collections` JSON shape.
- 14 field types map to columns and validation/JSON conversion:
  `text`, `number`, `bool`, `email`, `url`, `date`, `autodate`, `select`,
  `file`, `relation`, `json`, `editor`, `geoPoint`, `password`.
- `SyncRecordTableSchema` (M1) diffs old/new collection definitions in a
  transaction and emits `CREATE TABLE` / `ADD COLUMN` / index changes.
- Record tables keep PocketBase's conventions: `id TEXT PRIMARY KEY`,
  `created`/`updated` text timestamps (`YYYY-MM-DD HH:MM:SS.sssZ`).

Physical schema compatibility is verified by dumping `sqlite_master` from both
servers after identical operations.

## 5. Request pipeline

The middleware order mirrors `apis/base.go`:

```text
CORS → security headers → body limit → rate limit → load auth token
→ reject unknown token → superuser IP allowlist → route handler
→ activity log
```

Route groups (same paths as PocketBase):

```text
/api/health
/api/settings
/api/collections[/{collection}][/records[/{id}]][/auth-*]
/api/logs, /api/crons, /api/backups, /api/files, /api/batch,
/api/realtime (SSE), /api/sql
/_/  (admin UI)
```

**Errors** use PocketBase's envelope:

```json
{"status": 404, "message": "File not found.", "data": {}}
```

The health endpoint is the exception and returns `{"code":200,...}`.

**Auth** uses `Authorization: <token>` (no `Bearer` prefix), HS256 JWT with
PocketBase's claim names, and bcrypt hashes generated with the `$2a$` prefix for
Go compatibility.

## 6. Filter DSL and rules

`filter` and collection rules share one compiler:

```text
input → tokens → AST → resolver (identifier + relation join) → SQL + params
```

Operators: `=`, `!=`, `>`, `>=`, `<`, `<=`, `~`, `!~`, `?=`, `?!=`, `?~`, `?!~`,
`&&`, `||`, parentheses, `@now`, `@request.*`, `@collection.*`, and field
modifiers (`:lower`, `:each`, `:length`, `:excerpt`, ...).

The resolver is where compatibility is won or lost. `ferrobase-filter` parses
and renders; `ferrobase-schema::filter` supplies collection metadata and
resolves dotted paths, back relations (`<collection>_via_<field>`),
`@collection.*`, `@request.auth.*` and JSON sub-paths.

Relation traversal is rendered as a correlated product
(`EXISTS (SELECT 1 FROM (SELECT 1) LEFT JOIN … WHERE …) AND NOT EXISTS (… NOT …)`)
instead of PocketBase's outer `LEFT JOIN`s. That reproduces Go's semantics —
`?` operators match any related value, every other operator requires all of
them, and empty relations compare through their `NULL`-extended row — while
keeping a single-row rule/realtime query free of duplicate rows and extra joins.
`Compiled::joins` remains available for resolvers that do register outer joins.
This is M2's highest-risk area and is developed against the Go oracle plus
fuzzed expressions.

Hooks receive an opaque `Expr`; raw SQL strings are not part of the public hook
API. `and_where` / `or_where` compose predicates structurally.

## 7. Hooks and plugins

```rust
pub trait Plugin: Send + Sync {
    fn name(&self) -> &'static str;
    fn register(&self, app: &mut App) -> Result<()> { Ok(()) }
}
```

`Hook<E>` keeps PocketBase's semantics:

- priority ascending; ties preserve registration order;
- optional collection tag;
- first error aborts the chain (no `next()` ambiguity).

Settings-reload, backup, collection, record, request-level record, mailer, file
and realtime hooks are
`AsyncHook<E>` and follow the same priority/tag/error rules. The current plugin ABI is **v3**: `HookKind` covers **all 89**
kinds — PocketBase's 88 runtime hooks plus the host-only `Serve`, which has no
`AppHooks` slot (`HookKind::ALL`, plus `name`/`pb_name`/`is_tagged`) — and
`AppHooks` exposes one slot per hook (88 slots; `OnServe` stays on
`ServerBuilder`, which is why `HookKind` is one larger than `Slot`). The enum grew **additively** from the original 36 kinds, so
`ABI_VERSION` stays 3; `AppHooks::is_bound`/`bound_kinds` report which slots a
plugin has taken. The 45 hooks added for full parity cover the collection
validate/execute/after-success/after-error and collection request families, the
record validate/execute/enrich/query families, the record mailer flows, the 12
auth hooks, settings list/update and the batch request.
Pipeline record hooks fire from the shared record pipeline (`crates/ferrobase-api/src/record_hooks.rs`)
for both HTTP and `RecordService`; the request-level hooks fire where PocketBase
fires them (before the write for create/update/delete, after the lookup for
view/delete, after query parsing for list/import), and a handler error maps to
PocketBase's generic `400` envelope (`Failed to create record.` for the record
model slots, `Failed to … collection. Raw error: …` for collection writes). Mailer/file/realtime hooks are fired by
`App::send_mail`, the file endpoints and the SSE stream, and the automatic
backup cron fires `on_backup_create` through a `Weak<App>` bridge. Model hooks
are exposed for records and collection writes (collection create/update/delete
use `ModelValue::Collection`), for `_logs` request-activity rows
(`ModelValue::Other`, tagged `_logs`, fired by `request_log::flush_batch`
before the batch INSERT and after success/error), and for arbitrary tables
through `App::write_other_model(table, value, action, write)`, which wraps a
caller-owned SQL write with the action's before/validate/execute and
after-success/error slots. `_logs` is one consumer of those slots, not the only
table with a pipeline.

Writing a hook is meant to feel like PocketBase's. Every event carries
`app: Option<AppHandle>` (a `Weak<App>`, PocketBase's `e.App`) and an
`app() -> Option<Arc<App>>` one-call upgrade for settings/collections/db access,
including `App::transaction` for atomic writes. `bind`/`bind_tagged` return a
`HandlerId`, and `unbind`/`clear`/`PRIORITY_SYSTEM`/`PRIORITY_DEFAULT` mirror
`Handler.Id` + `Hook.Unbind`/`UnbindAll`. Auth has 12 typed events instead of a
union. Hooks are chains: the default logic is the terminal element and
`event.next().await?` runs it inline (PocketBase's `e.Next()`), so a handler can
work before and after the write and sees its error; returning without it skips
the default (empty `200`, response slot wins). Hook errors can be typed with
`Error::api(status, message, data)` (`e.ForbiddenError`-style). Request hooks
answer with the full `router.Event` helper set (`set_json`, `set_html`,
`set_blob`, `set_stream`, `set_file`, `set_redirect`, …) and carry
`event.request()` (headers, cookies, remote IP, body, uploads). Query hooks hold
the built `SelectQuery` and a PocketBase-shaped resolver, so a handler narrows,
orders and pages the real query. Writes inside a transaction expose the
transaction-bound app (`App::scoped`/`transaction_scoped`, PB's `txApp`). The JS
runtime boundary is recorded in `docs/adr/0007-runtime-hook-scripting.md`.

There is no JS engine and no dynamic loading. `ferrobase-plugin-api` defines the
versioned boundary (`ABI_VERSION`, `HookKind`, `Expr`) so a future WASM host can
run untrusted extensions without changing the core.

The reference tree's custom `OnRecords*Query` hooks are **not** kept: there is
no JavaScript request interception, so those never-wired variants were removed
rather than exposed as silent no-ops.

## 8. SQLite strategy

- Native SQLite via `rusqlite` (`bundled`), not `modernc.org/sqlite`.
- WAL, `busy_timeout=10s`, `foreign_keys=ON`, `synchronous=NORMAL`.
- M0 uses one pool (max 8). M1 introduces PocketBase's two-pool model:
  a write pool (serialized) and a read pool, with a `NonconcurrentDB` wrapper
  for transactional writes.
- Queries are prepared statements with bound parameters; no ORM.
- List/search uses `COUNT(*)` + `SELECT` unless `skipTotal=1`, matching
  PocketBase's two-statement behavior.

### 8.1 Live backup restore

`POST /api/backups/{key}/restore` keeps PocketBase's API contract (superuser
only, `400` for a missing key or an active backup slot, `204` + background
restore) but coordinates it with Ferrobase's owned SQLite handles:

1. the handler atomically reserves the process-wide backup slot before
   answering, so a second restore/create gets the Go `400` instead of racing;
   the backups manager is rebuilt from the current settings, so
   `backups.s3.enabled` decides where the key is looked up (`HEAD Object` for
   S3, a file in `pb_data/backups` otherwise);
2. after a one-second grace period (Go's `routine.FireAndForget` sleep), the
   archive is **staged** while the process keeps serving: for S3 it is
   streamed (`GET Object`, bounded by the runtime
   `Config::backup_max_download_bytes` / `RestoreOptions::max_download_bytes`,
   default 20 GiB) into a temporary file inside `.pb_temp_to_delete`, then
   extracted and validated (`data.db` must exist). A download/extraction
   failure stops here, leaving `pb_data` untouched, logs the Go-style
   `[key: …]` error and
   keeps the process running (Go's `RestoreBackup` also returns the error to
   the same fire-and-forget caller and keeps serving);
3. only a valid staged archive leads to quiescing: the task stops the cron
   ticker and closes both SQLite pools (`App::quiesce_for_restore`);
4. `ferrobase-jobs` commits the staged restore by moving the current data
   aside and moving the extracted content in (reverting on error);
5. the server re-execs itself (`core/backup_restore.go`'s `App.Restart`). The
   new process bootstraps from the restored directory and removes
   `.pb_temp_to_delete/old_pb_data_*` like Go does.

While the commit/restart runs the app answers database-backed requests with
errors; that window is a few milliseconds. A request already inside SQLite
keeps the old inode alive on Unix, so it cannot corrupt the restored files.
Windows is refused with a documented `400` before anything is moved. Tests
replace the re-exec with `App::set_restart_handler`; the non-destructive paths
(missing key, busy slot, auth, methods, staging failure) are ordinary contract
tests, and a regression test asserts that an S3 `GET` `500` answers `204`,
keeps the database pools open and never invokes the restart handler.

## 9. Admin UI: vendored dashboard + brand layer

Ferrobase does not reimplement the dashboard. `ferrobase-ui` embeds the
PocketBase v0.42.3 Vite build (97 files, 3,042,573 bytes) and serves it at
`/_/` with PocketBase's routing, cache and `Range`/conditional behavior. The
repository has no Svelte sources, so branding is a post-build layer over the
shipped bundle:

- **Text / URL / SDK rewrite.** `tools/brand-ui.mjs` deterministically
  rewrites `PocketBase` → `Ferrobase`, `pocketbase` → `ferrobase`,
  `https://pocketbase.io` and `https://ganigeorgiev.com/pocketbase` →
  `https://a876691666.github.io/ferrobase`, the browser SDK default key
  (`ferrobase_auth`; dashboard superuser store keeps `__pb_superusers__/`).
  SDK example identifiers are exempt from the rename and are restored to the
  published upstream `pocketbase` package (see
  [branding.md](branding.md#publish-gate-package-name)). It only touches
  `.html`, `.js`, `.css`, `.json` and `.svg` files.
- **Visual overrides.** `index.html` carries an inline `#ferrobase-theme` CSS
  block with the indigo/cream tokens for the `light` and `dark` schemes;
  `images/logo.svg`, `images/logo_white.svg` and both favicons are replaced
  with the iron-box “F” mark. These are tracked overrides, not output of the
  rewrite script.
- **Contract boundary.** Routes, JSON, SSE, JWT, data-directory names and the
  dashboard→API calls are unchanged. The only persisted browser state that
  changes is the auth key, which logs an existing PocketBase dashboard session
  out once on first load.

Refreshing the vendored UI is therefore: copy the new `ui/dist` into
`crates/ferrobase-ui/assets/ui`, run `npm run brand-ui`, re-apply the
tracked theme/logo/favicon overrides, then run `cargo test -p ferrobase-ui`
and the Playwright suite. The inventory guards assert 97 files / 3,042,573
bytes. See [branding.md](branding.md) for the palette, logo concept, scope and
the resolved package-name decision.

## 10. Verification strategy

1. **Contract tests** (`cargo test`): status, headers, exact JSON.
2. **Differential oracle** (`npm run compat:oracle`): run Go PocketBase and
   Ferrobase on cloned data dirs, replay requests, normalize volatile fields
   (ids/timestamps), diff JSON and `sqlite_master`.
3. **Official SDK**: `pocketbase` npm client as a black box.
4. **Admin UI**: Playwright over the embedded, Ferrobase-branded dashboard
   (23/23).
5. **Filter fuzzing**: random expressions compared between both servers.

No endpoint is considered done without an oracle case.

## 11. Milestone map

| Phase | Crates touched | Key deliverable |
|---|---|---|
| M0 | core, db, api, cli | Bootstrap + health/CORS/security parity |
| M1 | core, db, api, cli, ui | Collections, schema sync, settings, admin UI |
| M2 | filter, core, api | Records CRUD/rules/expand/files/batch |
| M3 | auth, core, api | Full auth surface + JWT compatibility |
| M4 | realtime, jobs, api | SSE, logs, cron, backups, mailer, SQL |
| M5 | files, auth, api | S3, thumbnails, long tail |
| M6 | all | Hardening, benchmark, cross-platform builds |