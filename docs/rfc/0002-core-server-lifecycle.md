# RFC 0002 — Core server lifecycle, route table and plugin route bridge

- **Status:** Accepted design (2026-12-02); host lifecycle (plain HTTP and the
  HTTPS CLI path), route table, request/response API, declarative **host**
  `RouteSpec`, the **API-level** `RoutePlugin` extension trait and `OnServe`
  priority ordering implemented; caller-supplied TLS configuration remains
  (updated 2026-12-02).
- **Baseline:** Ferrobase master `034215a` (the design was accepted on the
  `feat/docs14` tree at `61430e4`); PocketBase v0.42.3.
- **Related:** [RFC 0003](0003-record-service-and-proxy.md),
  [RFC 0004](0004-extension-surfaces.md),
  [`../REMAINING_ALIGNMENT.md`](../REMAINING_ALIGNMENT.md),
  [`../PARITY_STATUS.md`](../PARITY_STATUS.md).
- **Scope:** design record plus an implementation status note. The design text
  is annotated where the landed implementation deviates. This RFC is not a
  completion claim; the gates below still apply.

## Implementation status (2026-12-02)

- **Landed — host lifecycle:** `ServerBuilder` owns
  **bind → `OnServe` → freeze → accept → graceful shutdown → terminate** via
  `serve()` / `serve_with_shutdown()`. `ServeEvent` exposes the already-bound
  listener, the mutable `RouteTable`, `ServeTls`, installer state and the
  banner; `ServeTls` has `Local` and `Acme` variants. `on_serve` hooks are
  synchronous, run after bind and before freeze in ascending PocketBase priority
  with stable ties (`e7b1a06`; plain `on_serve` is priority `0`), and an
  error aborts startup. `listener(factory)` and `bind_addr(...)` let embedders
  supply a pre-bound socket or an explicit address. `ServeError` distinguishes
  `Build`, `Bind`, `ListenerFactory`, `Listener`, `OnServe` and `Server`
  failures. Coverage is
  `crates/ferrobase-api/tests/serve_lifecycle.rs` (seven tests:
  `on_serve_runs_after_bind_and_before_accept`,
  `on_serve_routes_inherit_global_layers`,
  `on_serve_error_prevents_accept_releases_port_and_terminates`,
  `graceful_shutdown_drains_in_flight_and_terminates_once`,
  `bind_failure_returns_typed_error_and_does_not_leak_port`,
  `listener_factory_error_is_typed_and_terminates`,
  `prepare_with_listener_runs_tls_on_serve_and_returns_router`).
- **Landed — caller-owned listener preparation:**
  `prepare_with_listener(listener)` is the TLS/embedder counterpart of `serve`:
  it reserves built-in routes, validates, fires `OnServe` with the bound
  listener and `ServeTls` metadata, validates again, freezes the router and
  returns `(Router, RequestLogState, std::net::TcpListener)` with the listener
  set to non-blocking. It does **not** terminate TLS; the caller accepts on the
  returned listener. Any failure tears the app down exactly like `serve`.
- **Landed — CLI wiring:** the plain HTTP `serve` path uses
  `ServerBuilder::serve()`. The HTTPS path builds `ServeTls::Local` from
  `ensure_local_certificate` (the certificate is generated before the hook, so
  hooks see real cert/key paths) or `ServeTls::Acme`, binds the HTTPS listener,
  calls `prepare_with_listener` and hands the prepared router plus listener to
  `serve_tls`. `OnServe` therefore runs on HTTPS after bind and before accept;
  `serve_tls` no longer binds or registers `OnServe` and still owns TLS/ACME
  termination.
- **Landed — route/request API:** `ferrobase-api::server` exposes
  `ServerBuilder`, `RouteTable`, `RouteGroup`, `MethodSet`, `RouteAuth`,
  `RouteSpec`, `RouteContext`, `Response`, `ServeEvent`, `ServeTls`,
  `RouteManifest` and
  typed `BuildError`; custom routes merge before the global layers. `RouteTable`
  has `any` + method sets, per-route `body_limit` and `layer`, groups, `mount`,
  reserved built-in paths and fallbacks. `RouteContext` provides
  `json`/`form`/`query`/`multipart` binding, path and wildcard params, headers,
  cookies and auth helpers (`auth`, `is_superuser`, `require_auth`,
  `require_superuser`). `Response` has `json`/`text`/`bytes`/`redirect`/`sse`/
  `no_content`/`header` helpers. Coverage:
  `crates/ferrobase-api/tests/server_router_api.rs`,
  `server_builder.rs`. The legacy `router()` shims are unchanged.
- **Landed — declarative host `RouteSpec`:** `ferrobase_api::server::RouteSpec`
  (commit `75e102e`) provides `get`, `post`, `put`, `patch`, `delete` and
  `route(MethodSet, path, handler)` constructors plus the consuming
  `with_auth(RouteAuth)`, `named(name)` and `body_limit(n)` builders.
  `ServerBuilder::route_spec(spec)` and `route_specs(iter)` install specs into
  the **same** custom `RouteTable` used by `route_table()`, so validation,
  global layers and the manifest are unchanged. The handler is type-erased
  inside an installer closure, so compiled plugins/embedders can build a
  `Vec<RouteSpec>` without borrowing the builder. Coverage:
  `route_spec_installs_handler_auth_and_manifest_name` in
  `crates/ferrobase-api/tests/server_router_api.rs` (route reachable, auth
  applied, manifest name present).
- **Landed — API-level `RoutePlugin` extension trait (`61430e4`):**
  `ferrobase_api::server::RoutePlugin` (`Send + Sync + 'static`) declares
  `name() -> &str`, `routes() -> Vec<RouteSpec>` (default empty) and
  `on_serve(&self, &mut ServeEvent<'_>) -> Result<(), ApiError>` (default
  `Ok`). `ServerBuilder::route_plugin(plugin)` installs `routes()` immediately
  through the existing `route_specs` path and appends `on_serve` to the same
  startup pipeline (after bind, before freeze), moving the
  plugin into the hook. Routes and `on_serve` therefore use the same
  validation, global middleware and manifest as host registrations. Coverage:
  `route_plugin_installs_routes_and_runs_on_serve` in
  `crates/ferrobase-api/tests/route_plugin.rs` — the pre-bind `/plugin/ping`
  route returns `pong`; `OnServe` asserts a bound local address, registers
  `/plugin/on-serve` and both return `200`.
  `OnServe` ordering landed at `e7b1a06`: `RoutePlugin::on_serve_priority()`
  supplies the hook priority and `ServerBuilder::on_serve_with_priority`
  exposes the same for host hooks (ascending priority, stable ties, matching
  PocketBase's `hook.Priority` `-99`/`999` bands). Coverage:
  `on_serve_hooks_run_by_priority_then_registration_order` in
  `crates/ferrobase-api/tests/serve_lifecycle.rs`. This is **compile-time, API-level**
  Rust: not Go's dynamic plugin ABI and not JavaScript.
  `ferrobase_core::Plugin` stays registration-only (`name`/`register`); a
  plugin may implement both traits. The design's axum-free
  `ferrobase-plugin-api` `RouteSpec`/`PluginRouteHandler` in §2 was **not**
  adopted: the landed trait uses the host `RouteSpec` in `ferrobase-api`.
- **Landed — `OnServe` priority ordering (`e7b1a06`), superseding the earlier
  registration-order-only behavior:** `ServerBuilder::on_serve_with_priority`
  and `RoutePlugin::on_serve_priority` sort hooks ascending with a stable tie
  order before they run; `on_serve` is the priority-`0` convenience form.
- **Not landed:** adopting a caller-supplied TLS **configuration** through the
  host lifecycle (mTLS terminators, custom certificate sources; the CLI still
  terminates TLS), and an explicit frozen-table marker (the table is consumed
  at build time, so post-build mutation is impossible by ownership rather than
  by a `freeze()` flag). The implemented `RouteAuth` covers the design's
  `Public`/`Optional`/`Auth`/`Superuser` split with `None`, `Optional`, `Record`
  and `Superuser`, plus `Guest` for `RequireGuestOnly`.

PocketBase file references are `path:line` in the v0.42.3 tree used for the
audit (`CHANGELOG.md` starts at `## v0.42.3`). Ferrobase references are the
current worktree.

## Decision summary

1. Add `ferrobase-api::server` as the single server lifecycle owner:
   `ServerBuilder`, `RouteTable`, `RouteContext`, `ServeEvent`, `RouteAuth`.
2. Existing core routes register into `RouteTable` through the same API as
   plugin routes. The table is frozen once, immediately before serving; there
   is **no runtime hot reload**.
3. The **host** `RouteSpec` is implemented in `ferrobase-api::server`
   (constructors + `with_auth`/`named`/`body_limit`, installed by
   `route_spec`/`route_specs`), and the **API-level** `RoutePlugin` trait
   (`61430e4`) installs a plugin's `routes()` through that same path and appends
   its `on_serve()` to the startup pipeline. The design's **axum-free**
   `RouteSpec` in `ferrobase-plugin-api` (method, path, explicit `RouteAuth`,
   plugin handler) was not adopted: a plugin that contributes routes depends on
   `ferrobase-api` and the host `RouteSpec`. `ferrobase-plugin-api` itself still
   contains no axum/hyper/tower types.
4. Lifecycle order is **bootstrap → compiled migrations → bind → OnServe →
   freeze → serve → terminate**. This deliberately differs from PocketBase,
   which runs OnServe before `BuildMux` and before `net.Listen`.
5. All middleware layers are applied **after** every route is registered, in
   PocketBase's execution order. Route-specific layers never duplicate global
   ones.
6. Ownership is explicit: the builder owns one strong `Arc<App>`;
   `RouteContext` holds a `Weak<App>` and upgrades per request. Shutdown calls
   `App::shutdown()` directly instead of `Arc::try_unwrap`. (Implemented
   deviation: `RouteContext` keeps a strong app handle for the request;
   shutdown no longer depends on uniqueness, and teardown takes `&App`.)
7. The server accepts a pre-bound listener (via `ServerBuilder::listener`) and
   reports a `ServeTls` description to OnServe, covering custom hosts, mTLS
   terminators (metadata) and tests that bind `:0`. Adopting a caller-supplied
   TLS configuration is not landed.

## Context and current state

PocketBase's lifecycle is split across three places:

| Concern | PocketBase v0.42.3 | Ferrobase today |
|---|---|---|
| Event definition | `core/events.go:106-147` (`ServeEvent` with `Router`, `Server`, `CertManager`, `Listener`, `InstallerFunc`) | `ferrobase-api::server::ServeEvent` (`routes`, `listener`, `tls`, `installer`, `banner`); `ferrobase-core::AppHooks` still has no `on_serve` (`crates/ferrobase-core/src/app.rs:82-171`) — the host hook lives on `ServerBuilder` |
| Hook accessor | `core/base.go:884-886` | `ServerBuilder::on_serve` |
| Route building | `apis/base.go:19-57` builds the router, binds global middleware at `:29-37`, then registers API groups at `:40-52` | built-in routes stay in `crates/ferrobase-api/src/router.rs`; `ServerBuilder` merges a custom `RouteTable` before the global layers (`freeze_router`) |
| Migration + serve order | `apis/serve.go:61-75` runs all migrations, builds the router, binds CORS at `:77-80`; `OnServe` triggers at `:220-272`; `BuildMux` at `:224`; listener at `:252-259` | `crates/ferrobase-cli/src/main.rs:540-590`: bootstrap, compiled migrations, installer, `Arc::new`; plain HTTP uses `ServerBuilder::serve()` (bind → OnServe → freeze → accept → terminate), HTTPS binds its TLS listener then uses `prepare_with_listener` (OnServe) + `serve_tls` |
| Plugin integration | JSVM binds an OnServe middleware at `plugins/jsvm/jsvm.go:299-303`; Go plugins mutate `Router`/`ServeEvent` directly | embedders can add routes through `ServerBuilder` (declarative host `RouteSpec` via `route_spec`/`route_specs`); a compiled extension adds them through the API-level `RoutePlugin` trait (`routes()` via `route_specs`, `on_serve()` appended after bind), while `ferrobase_core::Plugin` still has only `register(&mut App)` (`crates/ferrobase-core/src/app.rs`) |
| Default cron start | OnServe handler with priority `999` (`core/base.go:1433-1440`) | `app.start_cron()` is still called directly in `serve` before bind; no priority-ordered OnServe hook |
| UI extension routes | OnServe handler priority `9999` (`apis/extensions.go:22-30`) | compiled into the axum router |

The pre-lifecycle implementation had three consequences. All three are
addressed:

1. A compiled extension can now add a route through the API-level
   `RoutePlugin` trait (or through `ServerBuilder`/`RouteSpec` for an embedder);
   `ferrobase_core::Plugin` intentionally stays registration-only.
2. Fixed: the listener is bound before `OnServe`, so a handler can read the
   actual address (`:0` in tests), and a bind failure never runs user hooks.
3. Fixed: shutdown no longer ends with `Arc::try_unwrap(app)`. Teardown takes
   `&App` (`teardown` flushes request logs → `App::terminate` →
   `App::clear_bootstrap`), so a live `Arc<App>` holder can no longer skip
   `App::shutdown()` and the terminate hook.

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

The implemented types (2026-12-02) keep the same shape except for the event:
`ServeEvent<'a>` is `{ routes: &mut RouteTable, listener: Option<&TcpListener>,
tls: Option<&ServeTls>, installer: bool, banner: &mut String }` with
`local_addr()` / `route_table()` / `tls()` accessors. It deliberately does not
expose `Arc<App>` or a `CancellationToken`; shutdown is driven by the builder's
signal future. `RouteContext` is public in `ferrobase-api::server` for host
routes and remains outside `ferrobase-plugin-api`.

- `RouteTable` validates method/path syntax, duplicate `(method, path)`,
  conflicting wildcard shapes, reserved built-in paths and duplicate fallbacks
  in `validate()`, returning `BuildError`; a malformed table never panics the
  router. Host embedders add declarative routes with
  `ServerBuilder::route_spec`/`route_specs`; there is no plugin-facing
  `RouteTable`/`RouteSpec` in `ferrobase-plugin-api` yet.
- The table is consumed at build/serve time and merged into the axum `Router`
  before the global layers are applied. Post-build mutation is impossible by
  ownership; the design's explicit `freeze()` marker is not implemented, and
  the table is not retained after build.
- `RouteContext` is **public in `ferrobase-api`** for host routes. It exposes
  the app, the parsed path params, the authenticated principal and the request.
  It is not re-exported from `ferrobase-plugin-api`.
- The implemented `ServeEvent` is described in the status note above; it does
  not carry `Arc<App>` or a shutdown token.

### 2. Plugin `RouteSpec` (axum-free design; not adopted)

> **Landed instead (2026-12-02, `61430e4`):** the API-level
> `ferrobase_api::server::RoutePlugin` trait. Its `routes()` returns the *host*
> `RouteSpec` values in `ferrobase-api::server` (constructors
> `get`/`post`/`put`/`patch`/`delete`/`route(MethodSet, …)`, builders
> `with_auth`/`named`/`body_limit`), installed by `route_specs`; its
> `on_serve()` runs in the startup pipeline. The handler is an axum handler, so
> a route-contributing plugin depends on `ferrobase-api`; the axum-free
> `ferrobase-plugin-api` variant below was **not** adopted. It remains here as
> design history, not as an open work item.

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
- In that design, `RouteSpec` would have been the only new public route type
  and `ferrobase-api` would have wrapped its handler into a `RouteContext`
  adapter. The landed `RoutePlugin` instead reuses the host `RouteSpec`, so a
  plugin route handler is an axum handler.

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
| `Guest` | a valid auth record is rejected; guests only | login/register/request routes |

`RouteAuth` is metadata consumed at freeze, so a plugin cannot accidentally
register a protected operation as public: the field is mandatory and
`RouteSpec::public()` must be written explicitly. It does not replace the
global `loadAuthToken`/`rejectUnknownToken` pair; the W15 priority ordering
remains the source of truth for invalid-token envelopes.

Implemented: the enum has five variants — `None`, `Optional`, `Guest`,
`Record` and `Superuser` (`RouteAuth::default()` is `None`). `Optional` maps to
the design's optional-token policy, `Record` to `Auth`, and `Guest` covers
PocketBase's `RequireGuestOnly` (`400 The request can be accessed only by
guests.`). The design's `Public`/`Optional`/`Auth`/`Superuser` split is
therefore covered, and `RouteSpec::with_auth` applies it to host routes and to
the specs returned by `RoutePlugin::routes`. Plugin routes therefore use the
same auth metadata and envelopes as host routes.

### 4. Frozen lifecycle and ordering

Ferrobase order (new):

| # | Step | Failure behavior |
|---:|---|---|
| 1 | Resolve config, reject JS migrations | exit 1 before any bind |
| 2 | `App::bootstrap()` (schema, settings, plugins) | exit 1 |
| 3 | Apply compiled Rust migrations | exit 1 before listen |
| 4 | Bind the listener (or use the `listener(factory)` result) | exit 1 |
| 5 | Trigger `OnServe` (ascending priority, stable ties; `e7b1a06`) | abort, close listener |
| 6 | Validate/merge the route table and apply layers | abort, close listener |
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

### 6. The Arc fix (landed)

The old shutdown path:

```text
Arc::new(app) → router handlers clone Arc<App> → serve
→ request_log.shutdown / stop_cron / stop_notify_watcher
→ Arc::try_unwrap(app)            // succeeds only if every clone is gone
→ app.shutdown()                  // skipped when try_unwrap fails
```

The implemented rules:

1. `ServerBuilder` is the only long-lived owner of `Arc<App>` on the host
   lifecycle; `serve()` performs bind → OnServe → freeze → accept → teardown.
2. The CLI teardown takes `&App` and calls `App::terminate()` /
   `App::clear_bootstrap()` directly; `Arc::try_unwrap` is gone from the
   lifecycle, so a live router or request-log handle cannot suppress the
   terminate hook. `graceful_shutdown_drains_in_flight_and_terminates_once`
   asserts the hook runs exactly once with in-flight requests.
3. `RouteContext` still holds the app for the request, but shutdown does not
   depend on uniqueness.
4. `serve_lifecycle.rs` asserts the terminate handler runs exactly once on a
   graceful stop, on an `OnServe` error and on a listener-factory error.

This also avoids a reference cycle if a future plugin facade stores the app:
the facade must hold `Weak<App>` too.

### 7. Host listener and TLS (listener adoption landed; custom TLS config not)

`ServerConfig` carries the default addresses. The host builder supports:

- `bind_addr(addr)` for the listen address (defaults to `App::config`'s
  `http_addr`);
- `listener(factory)` to adopt a pre-bound `std::net::TcpListener` (tests,
  systemd socket activation, a privileged parent process); the factory runs
  after route validation and before `OnServe`, so hooks see the real port;
- `prepare_with_listener(listener)` for a caller-owned listener: it runs
  `OnServe` with the real bound address and `ServeTls` metadata, freezes the
  router and returns `(Router, RequestLogState, TcpListener)`; the listener is
  non-blocking and still needs `accept`/`serve`. The builder does **not**
  terminate TLS;
- `tls(ServeTls)` metadata (`Local { cert_path, key_path }` or
  `Acme { domains }`) reported to `OnServe`; the builder does not terminate TLS.

The HTTPS CLI path now uses this order: build `ServeTls` metadata (generating a
local certificate first when applicable), bind the HTTPS listener, call
`prepare_with_listener`, then hand the router and listener to `serve_tls`.
`serve_tls` keeps its `rustls`/ACME listener, PocketBase's plain-HTTP redirect
listener and www redirects (`crates/ferrobase-cli/src/main.rs:658+`), and
terminates TLS itself.

Still not landed:

- adopting a caller-supplied TLS **configuration** through the host lifecycle
  (mTLS terminators, custom certificate sources) is not implemented; `ServeTls`
  is metadata and `prepare_with_listener` returns the raw listener.

Custom listeners adopted through `listener(factory)` are owned by the builder
and closed on shutdown; a listener passed to `prepare_with_listener` stays
caller-owned and is returned. A listener provided by a plugin is not closed by
the plugin.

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

| Phase | Work | Gate | Status |
|---|---|---|---|
| P0 | This RFC; no code | docs review | done |
| P1 | `RouteTable` + freeze/merge; custom routes without behavior change | 537/537, 1,790 tests | done (built-ins stay in the axum router; custom routes merge before the layers) |
| P2 | `ServerBuilder` lifecycle (bind → OnServe → freeze) and `ServeEvent` | new lifecycle tests; differential unchanged | done (`serve_lifecycle.rs`) |
| P3 | Plugin route adapter + `RouteAuth` guards | plugin route integration tests | done for the API-level adapter (2026-12-02): `RoutePlugin` installs `routes()` through `route_specs` and appends `on_serve()` to the startup pipeline; route-level `RouteAuth` and the manifest path are shared with host routes. The axum-free `ferrobase-plugin-api` variant was not adopted |
| P4 | Custom listener/TLS adoption, Arc/shutdown fix | leak/shutdown tests | partial: listener factory, `prepare_with_listener`, HTTPS `OnServe` and the Arc/shutdown fix are done; adopting a caller-supplied TLS configuration (mTLS/custom certificate sources) is not |
| P5 | Docs: `rust-routing`, `DOCS_PARITY`, migration note for plugins | site build | done for the API-level `RoutePlugin` pass (2026-12-02): `rust-routing`/`rust-overview`/`use-as-framework`, README and parity docs updated; site build re-run (40 HTML pages) |

## Acceptance gates

Landed and locked by `crates/ferrobase-api/tests/serve_lifecycle.rs`:

- `on_serve_runs_after_bind_and_before_accept` — `:0` bind, `OnServe`
  observes the real port and the accept loop is still blocked inside the hook.
- `on_serve_routes_inherit_global_layers` — routes added from a hook receive
  the same global layers (including the 32 MiB body limit).
- `on_serve_error_prevents_accept_releases_port_and_terminates` — typed
  `ServeError::OnServe`, port released, terminate ran.
- `graceful_shutdown_drains_in_flight_and_terminates_once`.
- `bind_failure_returns_typed_error_and_does_not_leak_port`.
- `listener_factory_error_is_typed_and_terminates`.
- `prepare_with_listener_runs_tls_on_serve_and_returns_router` — a caller-owned
  listener plus `ServeTls::Acme` reaches `OnServe` with the real address and
  metadata, the route added there is served by the returned router, and the
  listener is set to non-blocking.

Landed and locked by `crates/ferrobase-api/tests/server_router_api.rs` /
`server_builder.rs`:

- JSON/form/query/multipart binding and malformed-body PB envelopes; path and
  catch-all wildcard params; auth policy statuses and messages.
- `Response` helpers set status/headers/`content-length` (json, text, bytes,
  redirect, SSE, no-content).
- `any`/method-set dispatch, duplicate/conflicting-set build errors, GET routes
  listed as GET+HEAD, per-route body limit 413 envelope, header/cookie helpers.
- Typed build errors for duplicate paths, wildcard mismatches, reserved
  built-in paths and duplicate fallbacks.
- `route_spec_installs_handler_auth_and_manifest_name` — a host `RouteSpec`
  (`RouteSpec::get(...).with_auth(RouteAuth::None).named("custom.spec")`)
  reaches the route table, is served, and appears in the manifest with its
  name; validation, global layers and manifest use the same path as
  `route_table()`.

Landed and locked by `crates/ferrobase-api/tests/route_plugin.rs`:

- `route_plugin_installs_routes_and_runs_on_serve` — a `RoutePlugin`'s
  pre-bind `/plugin/ping` route is served (`pong`) and appears in the manifest
  with its name; its `on_serve` asserts a bound local address, registers
  `/plugin/on-serve`, and that route is served (`on-serve`) too. Both return
  `200` through the prepared router, so plugin routes share the host route
  table and layers.

Still open (not claimed by this RFC):

- `on_serve_order_is_priority_then_registration` — hooks run in registration
  order; PocketBase priorities (default `0`, cron `999`, UI `9999`) are not
  modelled.
- `layer_execution_order_matches_pocketbase` — the existing W15 order is
  unchanged and tested, but the full reverse-layer matrix for custom routes is
  not yet pinned by a dedicated test. Plugin routes use the same prepared route
  table, so they inherit that same behavior.
- `cargo tree -p ferrobase-plugin-api` having no axum/hyper/tower: still true;
  `RoutePlugin` and `RouteSpec` live in `ferrobase-api`, not in the frozen
  plugin ABI crate.

Compatibility (unchanged historical gates):

- `cargo test --workspace`: the historical merged-tree gate is **1,790
  passed / 0 failed** (3 ignored slow runs). After the record/mailer/file/
  realtime/auto-backup hook merges, `integration/pb-core-alignment` reported
  **2,016 passed / 0 failed / 8 ignored**, and the request-hooks commit adds
  **9** tests; the docs5 worktree re-ran the suite at **2,026 passed / 0
  failed / 8 ignored** (oracle not re-run), the staged-upload commit `10f64bc`
  passed **2,047 / 0 / 9**, the TLS `OnServe` commit `be6fcc9` passed
  **2,048 / 0 / 9 ignored**, HTML text-context autoescaping at `7ed76f4`
  passed **2,051 / 0 / 9 ignored**, model hooks for `_logs` at `98b14c4`
  passed **2,052 / 0 / 9 ignored**, the declarative host `RouteSpec`
  commit `75e102e` passed **2,053 / 0 / 9 ignored**, the HTML
  attribute/script context commit `b014b00` passed **2,055 / 0 / 9 ignored**,
  and the API-level `RoutePlugin` commit `61430e4` passes **2,056 / 0 / 9
  ignored** (the `route_plugin` test also passes when rerun directly).
- `SKIP_BUILD=1 npm run compat:oracle`: **537/537 exact**, 0 xfailed; reported
  at `b014b00`/`75e102e`/`98b14c4`/`7ed76f4` and at the request-hooks and TLS
  `OnServe` commits.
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
6. **Arc/leak regressions.** The shutdown path must stay independent of
   `Arc::strong_count`. Any future facade that stores `Arc<App>` can reintroduce
   the old bug if teardown goes back to `try_unwrap`; keep teardown on `&App`
   and assert the terminate hook runs exactly once in lifecycle tests.

## Out of scope

- Runtime route reload / hot reload of plugin routes.
- A dynamic plugin ABI (WASM, dylib, out-of-process).
- Per-route middleware unbinding (`Unbind`) parity.
- Exposing `App`/dbx/`RecordService` to plugin route handlers (later RFC
  increment; see RFC 0003).
- The admin dashboard's UI extension list beyond what exists today.