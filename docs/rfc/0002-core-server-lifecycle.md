# RFC 0002 — Core server lifecycle, route table and plugin route bridge

- **Status:** Accepted design (2026-12-02); route-table foundation implemented,
  lifecycle/plugin bridge in progress (updated 2026-12-02).
- **Baseline:** Ferrobase `feat/core-docs`; PocketBase v0.42.3.
- **Related:** [RFC 0003](0003-record-service-and-proxy.md),
  [RFC 0004](0004-extension-surfaces.md),
  [`../REMAINING_ALIGNMENT.md`](../REMAINING_ALIGNMENT.md),
  [`../PARITY_STATUS.md`](../PARITY_STATUS.md).
- **Scope:** design record plus an implementation status note. This RFC is not a
  completion claim; the gates below still apply.

## Implementation status (2026-12-02)

- **Landed:** `ferrobase-api::server` exposes `ServerBuilder`, `RouteTable`,
  `RouteGroup`, `MethodSet`, `RouteAuth`, `RouteContext`, `RouteManifest` and
  typed `BuildError`; custom routes merge before the global layers and the
  legacy `router()` shims are unchanged. Coverage is in
  `crates/ferrobase-api/tests/server_builder.rs`.
- **Not landed:** the axum-free plugin `RouteSpec`, `ServeEvent` and the
  `OnServe` trigger, the bind → OnServe → freeze lifecycle, listener/TLS
  adoption and the CLI wiring. A compiled `Plugin` still cannot register a
  route.

PocketBase file references are `path:line` in the v0.42.3 tree used for the
audit (`CHANGELOG.md` starts at `## v0.42.3`). Ferrobase references are the
current worktree.

## Decision summary

1. Add `ferrobase-api::server` as the single server lifecycle owner:
   `ServerBuilder`, `RouteTable`, `RouteContext`, `ServeEvent`, `RouteAuth`.
2. Existing core routes register into `RouteTable` through the same API as
   plugin routes. The table is frozen once, immediately before serving; there
   is **no runtime hot reload**.
3. `ferrobase-plugin-api` gains an **axum-free** `RouteSpec` (method, path,
   explicit `RouteAuth`, handler). `ferrobase-api` adapts it to axum. Plugin
   crates must not depend on axum, hyper or tower.
4. Lifecycle order is **bootstrap → compiled migrations → bind → OnServe →
   freeze → serve → terminate**. This deliberately differs from PocketBase,
   which runs OnServe before `BuildMux` and before `net.Listen`.
5. All middleware layers are applied **after** every route is registered, in
   PocketBase's execution order. Route-specific layers never duplicate global
   ones.
6. Ownership is explicit: the builder owns one strong `Arc<App>`;
   `RouteContext` holds a `Weak<App>` and upgrades per request. Shutdown calls
   `App::shutdown()` directly instead of `Arc::try_unwrap`.
7. The server accepts a pre-bound listener and a TLS configuration from
   OnServe, covering custom hosts, mTLS terminators and tests that bind `:0`.

## Context and current state

PocketBase's lifecycle is split across three places:

| Concern | PocketBase v0.42.3 | Ferrobase today |
|---|---|---|
| Event definition | `core/events.go:106-147` (`ServeEvent` with `Router`, `Server`, `CertManager`, `Listener`, `InstallerFunc`) | `ferrobase-core::AppHooks` has only `on_bootstrap` / `on_terminate` (`crates/ferrobase-core/src/app.rs:62-67`); no `on_serve` |
| Hook accessor | `core/base.go:884-886` | none |
| Route building | `apis/base.go:19-57` builds the router, binds global middleware at `:29-37`, then registers API groups at `:40-52` | one large builder in `crates/ferrobase-api/src/router.rs` with axum `State<Arc<App>>` handlers |
| Migration + serve order | `apis/serve.go:61-75` runs all migrations, builds the router, binds CORS at `:77-80`; `OnServe` triggers at `:220-272`; `BuildMux` at `:224`; listener at `:252-259` | `crates/ferrobase-cli/src/main.rs:505-535`: bootstrap, cron, installer, `Arc::new`, build router, bind, serve |
| Plugin integration | JSVM binds an OnServe middleware at `plugins/jsvm/jsvm.go:299-303`; Go plugins mutate `Router`/`ServeEvent` directly | no plugin route registry; `Plugin` only has `register(&mut App)` (`crates/ferrobase-core/src/app.rs:75-84`) |
| Default cron start | OnServe handler with priority `999` (`core/base.go:1433-1440`) | `app.start_cron()` called directly in `serve` (`main.rs:509`) |
| UI extension routes | OnServe handler priority `9999` (`apis/extensions.go:22-30`) | compiled into the axum router |

The current Ferrobase order has three consequences:

1. A plugin cannot add a route, so the public extension contract stops at
   bootstrap/terminate hooks.
2. The router is built before the listener exists, so a handler cannot learn
   the bound address (`:0` in tests) and a custom listener/TLS terminator cannot
   be injected.
3. `serve` ends with `Arc::try_unwrap(app)` (`main.rs:551-558`). Any route
   handler, watcher or request task holding an `Arc<App>` clone makes that fail
   silently, skipping `App::shutdown()` and therefore the terminate hook.

## Design

### 1. `ferrobase-api::server` types

```rust
pub struct ServerConfig {
    pub http_addr: SocketAddr,
    pub https: Option<TlsConfig>,
    pub allowed_origins: AllowedOrigins,
    pub shutdown: CancellationToken,
}

pub struct ServerBuilder {
    app: Arc<App>,              // the one strong handle
    routes: RouteTable,
    listener: Option<BoundListener>,
    tls: Option<TlsConfig>,
}

pub struct RouteTable { /* routes, frozen: bool */ }
pub struct RouteContext { app: Weak<App>, request: Request, params: Params, auth: AuthState }
pub enum RouteAuth { Public, Optional, Auth, Superuser }
```

- `RouteTable::add(RouteSpec)` validates method, path, duplicate
  `(method, path)` and conflicting wildcard shapes. It returns
  `Result<&mut Self>`; adding after `freeze()` is an error, not a no-op.
- `freeze()` consumes the table, sorts routes deterministically for logs, and
  builds the axum `Router`. No code path may retain `&mut RouteTable` after
  this point.
- `RouteContext` is **internal** to `ferrobase-api`. It exposes the app, the
  parsed path params, the authenticated principal and the request. It is not
  re-exported from `ferrobase-plugin-api`.
- `ServeEvent` (Ferrobase) mirrors the useful parts of PB's event:
  `app: Arc<App>`, `routes: &mut RouteTable`, `local_addr: SocketAddr`,
  `listener: Option<BoundListener>`, `tls: Option<TlsConfig>`,
  `shutdown: CancellationToken`.

### 2. Plugin `RouteSpec` (axum-free)

```rust
// ferrobase-plugin-api
pub struct RouteSpec {
    pub method: http::Method,   // http crate only; no axum/hyper/tower
    pub path: String,           // "/api/hello/{name}", "{*path}"
    pub auth: RouteAuth,        // required, no Default
    pub handler: Arc<dyn PluginRouteHandler>,
}

pub trait PluginRouteHandler: Send + Sync {
    fn call(&self, req: PluginRequest) -> PluginResponse;
}
```

- `PluginRequest` / `PluginResponse` are plain Rust structs (method, path,
  query, headers, body bytes, status, headers, body bytes).
- The first increment intentionally does **not** expose `App` or the database
  to plugin handlers. A stable `PluginApp` facade (settings snapshot + dbx
  builder, then `RecordService`) is a later, separately versioned addition.
  This keeps the initial ABI small and avoids leaking `Arc<App>` into plugin
  crates.
- `RouteSpec` is the only new public route type. `ferrobase-api` wraps its
  handler into a `RouteContext` adapter; the plugin never sees axum.

### 3. Explicit `RouteAuth`

PocketBase loads the auth token and rejects unknown tokens in global
middleware (`apis/base.go:33-34`), while each route decides what identity it
needs. Ferrobase keeps that middleware order but makes the route requirement
part of the route declaration:

| `RouteAuth` | Meaning | PB analogue |
|---|---|---|
| `Public` | no identity required; the handler may still read an optional token | health, static |
| `Optional` | load a token if present; handler decides | file token routes |
| `Auth` | a valid record **or** superuser token is required | record/list/realtime routes |
| `Superuser` | a valid superuser token is required | settings, collections, SQL, backups |

`RouteAuth` is metadata consumed at freeze, so a plugin cannot accidentally
register a protected operation as public: the field is mandatory and
`RouteSpec::public()` must be written explicitly. It does not replace the
global `loadAuthToken`/`rejectUnknownToken` pair; the W15 priority ordering
remains the source of truth for invalid-token envelopes.

### 4. Frozen lifecycle and ordering

Ferrobase order (new):

| # | Step | Failure behavior |
|---:|---|---|
| 1 | Resolve config, reject JS migrations | exit 1 before any bind |
| 2 | `App::bootstrap()` (schema, settings, plugins) | exit 1 |
| 3 | Apply compiled Rust migrations | exit 1 before listen |
| 4 | Bind HTTP/HTTPS listener (or adopt `ServeEvent.listener`) | exit 1 |
| 5 | Trigger `OnServe` (priority ascending, stable registration order) | abort, close listener |
| 6 | `RouteTable::freeze()` + apply layers | abort, close listener |
| 7 | Log banner using the **actual** bound address, serve | graceful shutdown |
| 8 | Trigger `OnTerminate`, stop watcher/cron, `App::shutdown()` | best effort |

PocketBase order (for comparison): migrations → `NewRouter` → CORS bind →
OnServe trigger → `BuildMux` → `net.Listen` → serve (`apis/serve.go:66-80`,
`:220-285`). OnServe handlers therefore run before the socket exists; a
handler that wants a bound address must supply `ServeEvent.Listener` itself
(`core/events.go:113-116`).

The Ferrobase inversion is deliberate and **not wire-observable**:

- the banner can print the real ephemeral port (`:0` in tests);
- a custom listener/TLS terminator is adopted before hooks run, so no hook can
  race the bind;
- a bind failure never runs user OnServe code.

The cost is explicit: OnServe can customize the adopted listener/TLS, but it
cannot change the bind address. `ServerConfig` is the only place that decides
addresses. This is documented as a deliberate limitation.

### 5. Layers after all routes

`RouteTable::freeze()` merges core and plugin routes first, then applies the
global layer set once. PocketBase executes middleware in registration order
(`tools/router/router.go:99-129`): parent group layers, then group, then
route. The global order in `apis/base.go:29-37` plus CORS added at
`apis/serve.go:77-80` is:

1. `activityLogger`
2. `panicRecover`
3. `rateLimit`
4. `loadAuthToken`
5. `rejectUnknownToken`
6. `superuserIPsWhitelist`
7. `securityHeaders`
8. `BodyLimit`
9. `CORS`

In axum, `.layer()` wraps previously added routes and the **last** added layer
is outermost. To reproduce the PocketBase execution order, layers are added in
reverse (CORS first, activity logger last) and the order is locked by tests.
Per-route layers are applied after the route is matched and after the global
auth loaders; they may narrow but not remove a global layer. There is no
`Unbind` equivalent in the first increment.

### 6. The Arc fix

The current shutdown path:

```text
Arc::new(app) → router handlers clone Arc<App> → serve
→ request_log.shutdown / stop_cron / stop_notify_watcher
→ Arc::try_unwrap(app)            // succeeds only if every clone is gone
→ app.shutdown()                  // skipped when try_unwrap fails
```

The new rules:

1. `ServerBuilder` is the only long-lived owner of `Arc<App>`.
2. `RouteContext` stores `Weak<App>`; each request upgrades, and a request
   that races shutdown returns a `503`/closed connection instead of keeping
   the app alive. Long-lived handlers (realtime/SSE) may upgrade once for the
   connection but must observe the shutdown `CancellationToken` and exit.
3. On shutdown the builder cancels the token, stops accepting, joins the
   connection tasks, drops the frozen router and all route handlers, then
   restores uniqueness (`Arc::get_mut` succeeds) and calls
   `App::shutdown()`. The app is then dropped normally.
4. `Arc::try_unwrap` is removed from the lifecycle. Tests assert
   `Arc::strong_count(&app) == 1` once the server future has joined and that
   the terminate hook ran exactly once.

This also avoids a reference cycle if a future plugin facade stores the app:
the facade must hold `Weak<App>` too.

### 7. Host listener and TLS

`ServerConfig` carries the default addresses. `ServeEvent` may replace the
listener/TLS before freeze:

- adopt a pre-bound `std::net::TcpListener` (tests, systemd socket activation,
  a privileged parent process);
- provide a `rustls` `ServerConfig` (custom certificate source, mTLS);
- the HTTPS path still spawns PocketBase's plain-HTTP redirect listener and
  www redirects exactly as today (`crates/ferrobase-cli/src/main.rs:562-655`).

Custom listeners are owned by the builder and closed on shutdown. A listener
provided by a plugin is not closed by the plugin.

## Compatibility invariants

- No HTTP body, header, status or SSE frame may change for existing routes.
- OnServe is not an HTTP surface; changing its position relative to bind is
  allowed.
- Route registration is compile-time plus startup-time only. There is no
  filesystem watcher for routes and no re-freeze.
- Plugin route errors and panics use the existing PocketBase envelope and
  `[PANIC RECOVER]` handling; the global panic layer wraps plugin routes too.
- The public `ferrobase_plugin_api` dependency tree contains no axum, hyper,
  tower or tokio-http server types.

## Implementation phases

| Phase | Work | Gate |
|---|---|---|
| P0 | This RFC; no code | docs review |
| P1 | `RouteTable` + `RouteSpec` + freeze; move existing routes into it without behavior change | 537/537, 1,790 tests |
| P2 | `ServerBuilder` lifecycle (bind → OnServe → freeze) and `ServeEvent` | new lifecycle tests; differential unchanged |
| P3 | Plugin route adapter + `RouteAuth` guards | plugin route integration tests |
| P4 | Custom listener/TLS adoption, Arc/shutdown fix | leak/shutdown tests |
| P5 | Docs: `rust-routing`, `DOCS_PARITY`, migration note for plugins | site build |

## Acceptance gates

Lifecycle and ordering:

- `server_binds_before_on_serve_and_reports_actual_addr` — `:0` bind, OnServe
  observes the real port.
- `on_serve_order_is_priority_then_registration` — default 0, cron 999, UI
  9999, stable within a priority.
- `bind_failure_skips_on_serve_and_freeze`.
- `route_added_after_freeze_is_rejected` — no mutation, explicit error.
- `shutdown_runs_terminate_once_and_leaves_one_strong_ref`.

Routing and auth:

- `plugin_route_is_reachable_and_gets_global_layers` — security headers,
  body limit, CORS and panic recovery apply.
- `plugin_route_auth_envelopes_match_pb` for `Public` / `Optional` / `Auth` /
  `Superuser`, including the W15 invalid-token order.
- `layer_execution_order_matches_pocketbase` — preflight, 401, 413 and
  security-header cases.
- Path patterns: `{id}`, `{*path}`, `ANY`, `HEAD`, `OPTIONS`, trailing slash,
  405-vs-404 precedence.
- `cargo tree -p ferrobase-plugin-api` has no axum/hyper/tower.

Compatibility:

- `cargo test --workspace` remains **1,790 passed / 0 failed**.
- `SKIP_BUILD=1 npm run compat:oracle` remains **537/537 exact**, 0 xfailed.
- `SKIP_BUILD=1 npm run compat:go-boot` PASS.

## Risks

1. **Middleware order is contract-sensitive.** W15 showed the rate limiter,
   token loader and `rejectUnknownToken` order changes observable 401/429
   envelopes. The reverse-layer rule must be pinned by tests before more
   layers move.
2. **axum vs Go ServeMux matching.** Method-qualified patterns, `{path...}`,
   automatic `HEAD`, 405 `Allow`, and trailing-slash redirects differ. Each
   divergence needs a differential case, not an assumption.
3. **CORS order.** PocketBase appends CORS after the body limit; moving it
   earlier would change preflight/413 behavior.
4. **OnServe is user code before serve.** A panic or slow hook can delay or
   abort startup. Hooks are synchronous/blocking at startup; document that
   they must not await forever.
5. **Custom listener ownership.** A double close or a listener that is not
   `'static` must be rejected at the API boundary.
6. **Arc/leak regressions.** Any future facade that stores `Arc<App>` can
   reintroduce the shutdown bug; keep `Weak` in the public context and assert
   strong counts in tests.

## Out of scope

- Runtime route reload / hot reload of plugin routes.
- A dynamic plugin ABI (WASM, dylib, out-of-process).
- Per-route middleware unbinding (`Unbind`) parity.
- Exposing `App`/dbx/`RecordService` to plugin route handlers (later RFC
  increment; see RFC 0003).
- The admin dashboard's UI extension list beyond what exists today.