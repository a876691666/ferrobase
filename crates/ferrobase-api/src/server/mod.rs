//! Embedder-facing HTTP server composition.
//!
//! PocketBase plugins can register routes/groups on the shared `core.App`
//! router. Ferrobase's equivalent is [`ServerBuilder`]: it starts from the
//! exact built-in router (same middleware chain, same fallback and PocketBase
//! wire behavior) and merges an embedder-supplied [`RouteTable`] **before** the
//! global layers are applied.
//!
//! P0 deliberately keeps [`crate::router::router`] and
//! [`crate::router::router_with_request_log`] as shims: they build the same
//! router as before and are used by existing tests and embedders that own
//! their own socket. Only callers that explicitly ask for custom routes pay for
//! the extra merge.
//!
//! Two entry points cover the host lifecycle:
//!
//! * [`ServerBuilder::build`] composes the router without owning a socket.
//! * [`ServerBuilder::serve`] / [`ServerBuilder::serve_with_shutdown`] own
//!   **bind -> `OnServe` -> freeze -> accept -> graceful shutdown ->
//!   terminate**. The global layers are applied only at freeze time, after
//!   every route (including `OnServe` additions) is registered, so a late
//!   route can never miss CORS, security headers, auth, rate limiting or the
//!   body limits.
//!
//! ```ignore
//! use ferrobase_api::server::{RouteAuth, ServerBuilder};
//!
//! let mut builder = ServerBuilder::new(app);
//! builder.route_table().get("/custom/ping", ping);
//! builder
//!     .route_table()
//!     .get("/custom/admin", admin)
//!     .with_auth(RouteAuth::Superuser);
//! builder.bind_addr("127.0.0.1:8090".parse()?);
//! builder.serve().await?;
//! ```

pub mod context;
pub mod lifecycle;
pub mod manifest;
pub mod plugin;
mod route;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use ferrobase_core::App;

pub use context::{Response, RouteContext};
pub use lifecycle::{ServeError, ServeEvent, ServeTls};
pub use manifest::{RouteManifest, RouteManifestEntry};
pub use plugin::RoutePlugin;
pub use route::{BuildError, MethodSet, Route, RouteAuth, RouteGroup, RouteSpec, RouteTable};

use crate::error::ApiError;
use crate::request_log::RequestLogState;

/// Factory used when the embedder supplies its own already-bound listener.
type ListenerFactory = Box<dyn FnOnce() -> std::io::Result<std::net::TcpListener> + Send + 'static>;

/// One synchronous `OnServe` hook, run after bind and before freeze.
type ServeHookFn =
    Box<dyn for<'a, 'e> FnOnce(&'a mut ServeEvent<'e>) -> Result<(), ApiError> + Send + 'static>;

/// One synchronous `OnServe` hook plus PocketBase's `Handler.Priority`.
struct ServeHook {
    priority: i32,
    hook: ServeHookFn,
}

/// Builder for the full PocketBase-compatible router with embedder routes.
pub struct ServerBuilder {
    app: Arc<App>,
    routes: RouteTable,
    hooks: Vec<ServeHook>,
    listener_factory: Option<ListenerFactory>,
    bind_addr: Option<SocketAddr>,
    tls: Option<ServeTls>,
    installer: bool,
    banner: String,
    flush_interval: Duration,
}

impl ServerBuilder {
    /// Starts from an empty custom route table.
    ///
    /// Built-in paths are reserved automatically when [`Self::build`] or
    /// [`Self::serve`] runs.
    #[must_use]
    pub fn new(app: Arc<App>) -> Self {
        Self {
            app,
            routes: RouteTable::new(),
            hooks: Vec::new(),
            listener_factory: None,
            bind_addr: None,
            tls: None,
            installer: false,
            banner: String::new(),
            flush_interval: crate::request_log::LOG_FLUSH_INTERVAL,
        }
    }

    /// Starts from an existing route table.
    #[must_use]
    pub fn with_routes(app: Arc<App>, routes: RouteTable) -> Self {
        Self {
            routes,
            ..Self::new(app)
        }
    }

    /// Mutable access to the custom route table.
    pub fn route_table(&mut self) -> &mut RouteTable {
        &mut self.routes
    }

    /// Replaces the custom route table.
    #[must_use]
    pub fn replace_routes(mut self, routes: RouteTable) -> Self {
        self.routes = routes;
        self
    }

    /// Installs a declarative [`RouteSpec`] into the custom route table.
    ///
    /// This is the plugin/embedder-friendly wrapper around
    /// [`Self::route_table`]: a compiled plugin can build a `Vec<RouteSpec>`
    /// without borrowing the builder, and every spec still goes through the
    /// same validation, global middleware and manifest path.
    pub fn route_spec(&mut self, spec: RouteSpec) -> &mut Self {
        spec.install(&mut self.routes);
        self
    }

    /// Installs several [`RouteSpec`] values in order.
    pub fn route_specs<I>(&mut self, specs: I) -> &mut Self
    where
        I: IntoIterator<Item = RouteSpec>,
    {
        for spec in specs {
            spec.install(&mut self.routes);
        }
        self
    }

    /// Installs a compile-time [`RoutePlugin`].
    ///
    /// Its [`RoutePlugin::routes`] are installed immediately; its
    /// [`RoutePlugin::on_serve`] hook is appended to the startup pipeline in
    /// registration order. The plugin is moved into the hook, so it must be
    /// `'static` (the trait already requires it).
    pub fn route_plugin<P>(&mut self, plugin: P) -> &mut Self
    where
        P: RoutePlugin,
    {
        let specs = plugin.routes();
        self.route_specs(specs);
        self.on_serve_with_priority(plugin.on_serve_priority(), move |event| {
            plugin.on_serve(event)
        });
        self
    }

    /// Mounts a sub-table under `prefix`.
    pub fn mount(&mut self, prefix: impl Into<String>, table: RouteTable) -> &mut Self {
        self.routes.mount(prefix, table);
        self
    }

    /// Registers a synchronous hook that runs **after** the listener is bound
    /// and **before** the router is frozen.
    ///
    /// Hooks run in registration order. They receive a mutable
    /// [`crate::server::RouteTable`] plus the bound listener, so they can add
    /// routes, adjust route metadata (for example `RouteAuth`) and read the
    /// actual ephemeral address. Routes added here inherit every global layer
    /// because freeze happens afterwards.
    ///
    /// Hooks are startup-only: no runtime hot reload and no second freeze.
    /// Returning [`ApiError`] aborts startup (the listener is dropped and the
    /// app is terminated).
    pub fn on_serve<F>(&mut self, hook: F) -> &mut Self
    where
        F: for<'a, 'e> FnOnce(&'a mut ServeEvent<'e>) -> Result<(), ApiError> + Send + 'static,
    {
        self.on_serve_with_priority(0, hook)
    }

    /// Registers an `OnServe` hook with an explicit PocketBase priority.
    ///
    /// Lower priorities run first and equal priorities preserve registration
    /// order, matching `tools/hook.Hook` (`sort.SliceStable`). PocketBase's
    /// built-in hooks use `-99` (file-delete cleanup) and `999` (cron start);
    /// embedders can use the same bands without racing registration order.
    pub fn on_serve_with_priority<F>(&mut self, priority: i32, hook: F) -> &mut Self
    where
        F: for<'a, 'e> FnOnce(&'a mut ServeEvent<'e>) -> Result<(), ApiError> + Send + 'static,
    {
        self.hooks.push(ServeHook {
            priority,
            hook: Box::new(hook),
        });
        self
    }

    /// Uses `factory` to create the listener instead of binding `bind_addr`.
    ///
    /// The factory runs once, after route validation and before `OnServe`, so
    /// the bound port is available to hooks.
    pub fn listener<F>(&mut self, factory: F) -> &mut Self
    where
        F: FnOnce() -> std::io::Result<std::net::TcpListener> + Send + 'static,
    {
        self.listener_factory = Some(Box::new(factory));
        self
    }

    /// Address [`Self::serve`] binds when no [`Self::listener`] is installed.
    ///
    /// Defaults to [`ferrobase_core::App::config`]'s `http_addr`.
    pub fn bind_addr(&mut self, addr: impl Into<SocketAddr>) -> &mut Self {
        self.bind_addr = Some(addr.into());
        self
    }

    /// TLS description reported to `OnServe` hooks.
    ///
    /// The plain HTTP serve path does not terminate TLS; the CLI keeps its
    /// HTTPS listener. This is metadata for embedders.
    pub fn tls(&mut self, tls: ServeTls) -> &mut Self {
        self.tls = Some(tls);
        self
    }

    /// Marks the instance as running the installer flow (`OnServe` metadata).
    pub fn installer(&mut self, installer: bool) -> &mut Self {
        self.installer = installer;
        self
    }

    /// Sets the startup banner logged after the bound address.
    pub fn banner(&mut self, banner: impl Into<String>) -> &mut Self {
        self.banner = banner.into();
        self
    }

    /// Overrides the request-log flush cadence (tests use a short interval).
    pub fn flush_interval(&mut self, flush_interval: Duration) -> &mut Self {
        self.flush_interval = flush_interval;
        self
    }

    /// Combined built-in + custom manifest.
    #[must_use]
    pub fn manifest(&self) -> RouteManifest {
        let mut manifest = RouteManifest::builtin();
        manifest.extend(self.routes.manifest());
        manifest
    }

    /// Builds the router without binding or firing `OnServe` hooks.
    ///
    /// Validation errors are returned as [`BuildError`]; malformed or
    /// conflicting route tables never panic here. The request-log state is kept
    /// alive by the router's middleware layer, so dropping the returned handle
    /// on the build path is safe (a long-running server should use
    /// [`Self::build_with_request_log`] to flush on shutdown, or
    /// [`Self::serve`] which owns the full lifecycle).
    pub fn build(self) -> Result<Router, BuildError> {
        self.build_with_request_log(crate::request_log::LOG_FLUSH_INTERVAL)
            .map(|(router, _request_log)| router)
    }

    /// Builds the router and returns the request-log writer for graceful
    /// shutdown, mirroring [`crate::router::router_with_request_log`].
    ///
    /// This does **not** bind a listener and does **not** fire `OnServe`
    /// hooks; use [`Self::serve`] or [`Self::serve_with_shutdown`] for the full
    /// lifecycle. The HTTPS CLI path uses this to reuse the exact router
    /// composition while keeping its own TLS listener.
    pub fn build_with_request_log(
        mut self,
        flush_interval: Duration,
    ) -> Result<(Router, RequestLogState), BuildError> {
        reserve_builtin_routes(&mut self.routes);
        let routes = std::mem::take(&mut self.routes);
        crate::router::router_with_request_log_custom(self.app, flush_interval, Some(routes))
    }
}

/// Builds a router with custom routes registered through `configure`.
///
/// This is a convenience wrapper around [`ServerBuilder`] for tests and small
/// embedders. Returns [`BuildError`] instead of panicking on conflicts.
pub fn router_with_custom<F>(app: Arc<App>, configure: F) -> Result<Router, BuildError>
where
    F: FnOnce(&mut RouteTable),
{
    let mut routes = RouteTable::new();
    configure(&mut routes);
    ServerBuilder::with_routes(app, routes).build()
}

/// Reserves the built-in API paths (exact) and the dashboard prefix.
fn reserve_builtin_routes(routes: &mut RouteTable) {
    for path in manifest::builtin_reserved_paths() {
        routes.reserve_exact(path);
    }
    // `ferrobase_ui` mounts the dashboard under `/_`; embedder routes must not
    // shadow it (axum would panic while merging the UI router).
    routes.reserve("/_");
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ping() -> &'static str {
        "pong"
    }

    #[test]
    fn builtin_paths_are_reserved() {
        let mut routes = RouteTable::new();
        reserve_builtin_routes(&mut routes);
        routes.get("/api/health", ping);
        assert!(matches!(
            routes.validate(),
            Err(BuildError::ReservedPath { .. })
        ));
    }
}
