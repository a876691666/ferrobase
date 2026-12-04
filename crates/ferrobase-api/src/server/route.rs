//! Route table used by [`crate::server::ServerBuilder`].
//!
//! PocketBase builds its HTTP surface from nested router groups, route
//! middleware and a single catch-all. Ferrobase's legacy [`crate::router`]
//! registers every built-in route directly on an `axum::Router`; this module
//! introduces the data model needed to let embedders extend that surface
//! without editing the core router.
//!
//! P0 only moves *custom* routes through the table. The built-in routes stay
//! untouched and are described by [`crate::server::manifest`].
//!
//! The table is deliberately fallible at build time, not registration time:
//!
//! * registering a duplicate `method + path` records both handlers and surfaces
//!   [`BuildError::DuplicateRoute`] from [`RouteTable::validate`],
//! * wildcard names are compared per path segment and a mismatch returns
//!   [`BuildError::WildcardNameMismatch`] instead of letting `matchit` panic,
//! * reserved prefixes are rejected before they can shadow a built-in route,
//! * only one global fallback can be registered.
//!
//! This is important for embedders: a malformed route table must produce a
//! typed error, never an `axum` panic during router construction.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{RawPathParams, Request, State};
use axum::http::{Method, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response as AxumResponse};
use axum::routing::{
    MethodRouter, Route as AxumRoute, any, delete, get, head, options, patch, post, put,
};
use ferrobase_core::App;
use thiserror::Error;
use tower::{Layer, Service, ServiceExt};

use crate::auth::AuthContext;
use crate::error::ApiError;
use crate::request_log::SkipSuccessActivityLog;
use crate::server::context::{RouteBodyLimit, RouteWildcard, payload_too_large};
use crate::server::manifest::RouteManifest;
use crate::server::middleware::{Continuation, Middleware, RouteEvent};
use crate::server::static_files::StaticDirectory;

/// Authentication policy enforced by a route.
///
/// Route-level middleware runs after PocketBase's global layers (auth token
/// loading, rate limiting and body limit) and before the handler. This mirrors
/// the priority-0 `RequireAuth` / `RequireSuperuserAuth` bindings in
/// PocketBase's route groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RouteAuth {
    /// Public route.
    #[default]
    None,
    /// Loads an optional auth record; the handler decides what to do with it.
    ///
    /// This is the design's `Optional` route policy: the global auth
    /// middleware has already loaded a token when present, but the route does
    /// not require one.
    Optional,
    /// Rejects any request carrying a valid auth record.
    ///
    /// PocketBase's `RequireGuestOnly`: a guest may proceed, an authenticated
    /// request is rejected with `400 The request can be accessed only by
    /// guests.`.
    Guest,
    /// Requires a valid auth record from any auth collection.
    Record,
    /// Requires a valid `_superusers` record.
    Superuser,
}

/// A fixed-window rate limit applied to one route.
///
/// Despite the name, `Route::rate_limit`'s first argument is the number of
/// allowed requests per `window`; the response is PocketBase's `429 Too Many
/// Requests.` envelope and the client key is `RequestEvent.RealIP` (the same
/// trusted-proxy / socket-address resolution the global limiter uses).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimit {
    /// Requests allowed per window.
    pub max_requests: u32,
    /// Window length. Sub-second windows are rounded up to 1s.
    pub window: Duration,
}

/// Set of HTTP methods registered on one route.
///
/// `MethodSet` is a small bitset so route metadata can be cheaply inspected
/// from tests, manifests and diagnostics without keeping the axum routing
/// structures alive.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct MethodSet(u16);

impl MethodSet {
    /// Empty set.
    pub const EMPTY: Self = Self(0);
    /// `GET`.
    pub const GET: Self = Self(1 << 0);
    /// `HEAD`.
    pub const HEAD: Self = Self(1 << 1);
    /// `POST`.
    pub const POST: Self = Self(1 << 2);
    /// `PUT`.
    pub const PUT: Self = Self(1 << 3);
    /// `PATCH`.
    pub const PATCH: Self = Self(1 << 4);
    /// `DELETE`.
    pub const DELETE: Self = Self(1 << 5);
    /// `OPTIONS`.
    pub const OPTIONS: Self = Self(1 << 6);
    /// `TRACE`.
    pub const TRACE: Self = Self(1 << 7);
    /// `CONNECT`.
    pub const CONNECT: Self = Self(1 << 8);
    /// Matches every method (used by built-in `any(...)` dispatchers).
    pub const ANY: Self = Self(u16::MAX);

    /// Returns `true` when no method is registered.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` when this set is [`Self::ANY`].
    #[must_use]
    pub const fn is_any(self) -> bool {
        self.0 == Self::ANY.0
    }

    /// Inserts `method`, returning `false` when it was already present.
    ///
    /// Registering `GET` also registers `HEAD`: axum's `get(...)` handler
    /// serves `HEAD` (with the body stripped) and PocketBase's router does the
    /// same, so the manifest reports both methods.
    pub fn insert(&mut self, method: &Method) -> bool {
        let bit = Self::for_method(method);
        if bit.0 == 0 {
            return false;
        }
        let already = self.0 & bit.0 != 0;
        self.0 |= bit.0;
        if *method == Method::GET {
            self.0 |= Self::HEAD.0;
        }
        !already
    }

    /// Inserts every method of `methods`, applying the same `GET => HEAD` rule.
    pub fn insert_set(&mut self, methods: Self) {
        if methods.is_any() {
            self.0 = Self::ANY.0;
            return;
        }
        for method in methods.iter() {
            self.insert(&method);
        }
    }

    /// Returns the union of two method sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns `true` when `method` is registered.
    ///
    /// [`Self::ANY`] matches every method, including non-standard ones.
    #[must_use]
    pub fn contains(self, method: &Method) -> bool {
        if self.is_any() {
            return true;
        }
        self.0 & Self::for_method(method).0 != 0
    }

    /// Number of registered methods.
    #[must_use]
    pub fn len(self) -> usize {
        self.iter().count()
    }

    /// Iterates over the registered methods in a stable order.
    pub fn iter(self) -> impl Iterator<Item = Method> {
        [
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
            Method::TRACE,
            Method::CONNECT,
        ]
        .into_iter()
        .filter(move |method| self.contains(method))
    }

    fn for_method(method: &Method) -> Self {
        match *method {
            Method::GET => Self::GET,
            Method::HEAD => Self::HEAD,
            Method::POST => Self::POST,
            Method::PUT => Self::PUT,
            Method::PATCH => Self::PATCH,
            Method::DELETE => Self::DELETE,
            Method::OPTIONS => Self::OPTIONS,
            Method::TRACE => Self::TRACE,
            Method::CONNECT => Self::CONNECT,
            _ => Self::EMPTY,
        }
    }
}

impl fmt::Debug for MethodSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("MethodSet")
            .field(&self.to_string())
            .finish()
    }
}

impl fmt::Display for MethodSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_any() {
            return formatter.write_str("*");
        }
        let mut first = true;
        for method in self.iter() {
            if !first {
                formatter.write_str(",")?;
            }
            first = false;
            formatter.write_str(method.as_str())?;
        }
        Ok(())
    }
}

/// Builds one `MethodRouter` serving every method in `methods`.
///
/// `MethodSet::ANY` uses axum's `any(...)`; otherwise the handler is cloned
/// onto each concrete method. `HEAD` is skipped when `GET` is present because
/// axum's `GET` endpoint already serves `HEAD`.
fn method_router<H, T>(methods: MethodSet, handler: H) -> MethodRouter<Arc<App>>
where
    H: axum::handler::Handler<T, Arc<App>>,
    T: 'static,
{
    if methods.is_any() {
        return any(handler);
    }

    let mut router: MethodRouter<Arc<App>> = MethodRouter::new();
    if methods.contains(&Method::GET) {
        router = router.get(handler.clone());
    }
    if methods.contains(&Method::HEAD) && !methods.contains(&Method::GET) {
        router = router.head(handler.clone());
    }
    if methods.contains(&Method::POST) {
        router = router.post(handler.clone());
    }
    if methods.contains(&Method::PUT) {
        router = router.put(handler.clone());
    }
    if methods.contains(&Method::PATCH) {
        router = router.patch(handler.clone());
    }
    if methods.contains(&Method::DELETE) {
        router = router.delete(handler.clone());
    }
    if methods.contains(&Method::OPTIONS) {
        router = router.options(handler.clone());
    }
    if methods.contains(&Method::TRACE) {
        router = router.trace(handler.clone());
    }
    if methods.contains(&Method::CONNECT) {
        router = router.connect(handler);
    }
    router
}

/// Errors detected while validating or building a [`RouteTable`].
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum BuildError {
    /// The same method was registered twice for one path.
    #[error("duplicate route `{method} {path}`")]
    DuplicateRoute {
        /// HTTP method.
        method: String,
        /// Route path.
        path: String,
    },
    /// Two routes use different wildcard names at the same path position.
    #[error("route `{path}` conflicts with `{existing}`: wildcard names must match")]
    WildcardNameMismatch {
        /// Route being validated.
        path: String,
        /// Previously registered route that owns the wildcard name.
        existing: String,
    },
    /// Two paths conflict in a way `matchit` would reject.
    #[error("route `{path}` conflicts with `{existing}`")]
    RouteConflict {
        /// Route being validated.
        path: String,
        /// Previously registered route.
        existing: String,
    },
    /// The path falls under a reserved prefix.
    #[error("route `{path}` is reserved by `{reserved}`")]
    ReservedPath {
        /// Route being validated.
        path: String,
        /// Reserved prefix.
        reserved: String,
    },
    /// The route path is not valid for axum.
    #[error("invalid route path `{path}`: {reason}")]
    InvalidPath {
        /// Invalid path.
        path: String,
        /// Why the path is invalid.
        reason: String,
    },
    /// A reserved path is not a valid path pattern.
    #[error("invalid reserved path `{path}`: {reason}")]
    InvalidReservation {
        /// Invalid reservation.
        path: String,
        /// Why the reservation is invalid.
        reason: String,
    },
    /// More than one global fallback was registered.
    #[error("only one fallback route can be registered")]
    DuplicateFallback,
    /// A route was registered without any HTTP method.
    #[error("route `{path}` has no HTTP methods")]
    EmptyMethodSet {
        /// Route path.
        path: String,
    },
}

#[derive(Default)]
struct RouteHandler {
    methods: MethodSet,
    router: MethodRouter<Arc<App>>,
}

/// One path with one or more method handlers.
///
/// Auth is route-wide: registering `GET` and `POST` for the same path shares
/// the policy set through [`Route::with_auth`]. This matches PocketBase route
/// groups, where middleware binds to a route/path rather than to a method.
pub struct Route {
    path: String,
    methods: MethodSet,
    auth: RouteAuth,
    name: Option<String>,
    body_limit: Option<usize>,
    skip_success_activity_log: bool,
    rate_limit: Option<RateLimit>,
    middlewares: Vec<Middleware>,
    handlers: Vec<RouteHandler>,
}

impl Route {
    fn new(path: String) -> Self {
        Self {
            path,
            methods: MethodSet::EMPTY,
            auth: RouteAuth::None,
            name: None,
            body_limit: None,
            skip_success_activity_log: false,
            rate_limit: None,
            middlewares: Vec::new(),
            handlers: Vec::new(),
        }
    }

    /// Full path, including the parent group prefix.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Registered methods.
    #[must_use]
    pub fn methods(&self) -> MethodSet {
        self.methods
    }

    /// Authentication policy.
    #[must_use]
    pub fn auth(&self) -> RouteAuth {
        self.auth
    }

    /// Sets the authentication policy for every method of this route.
    pub fn with_auth(&mut self, auth: RouteAuth) -> &mut Self {
        self.auth = auth;
        self
    }

    /// Optional human-readable name used by manifests.
    pub fn named(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = Some(name.into());
        self
    }

    /// Manifest name, if one was registered.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Sets a per-route request body limit in bytes.
    ///
    /// PocketBase binds lower limits for specific routes; embedders can do the
    /// same. A declared oversized `Content-Length` is rejected with the 413
    /// envelope before the handler runs, and the bind helpers stop streaming
    /// at the limit as well. `0` removes the route limit (the global 32 MiB
    /// middleware still applies).
    pub fn body_limit(&mut self, limit: usize) -> &mut Self {
        self.body_limit = (limit > 0).then_some(limit);
        self
    }

    /// Configured per-route body limit, if any.
    #[must_use]
    pub fn max_body_bytes(&self) -> Option<usize> {
        self.body_limit
    }

    /// Requests a successful response on this route not to be written to
    /// `_logs` (PocketBase's `SkipSuccessActivityLog` middleware).
    ///
    /// Failures are still logged, exactly like upstream. The handler can also
    /// opt in per request through
    /// [`crate::server::RouteContext::skip_success_activity_log`].
    pub fn skip_success_activity_log(&mut self) -> &mut Self {
        self.skip_success_activity_log = true;
        self
    }

    /// Whether successful requests on this route are excluded from `_logs`.
    #[must_use]
    pub fn skips_success_activity_log(&self) -> bool {
        self.skip_success_activity_log
    }

    /// Applies a fixed-window rate limit to this route.
    ///
    /// The counter is keyed by `RequestEvent.RealIP` (trusted proxy headers,
    /// then the socket address). Exceeding it answers PocketBase's
    /// `429 Too Many Requests.` envelope; a request whose IP cannot be
    /// resolved is allowed and logged, matching the global limiter.
    ///
    /// ```ignore
    /// table
    ///     .post("/custom/login", login)
    ///     .rate_limit(10, Duration::from_secs(60));
    /// ```
    pub fn rate_limit(&mut self, max_requests: u32, window: Duration) -> &mut Self {
        self.rate_limit = Some(RateLimit {
            max_requests,
            window,
        });
        self
    }

    /// Configured rate limit, if any.
    #[must_use]
    pub fn max_requests_per_window(&self) -> Option<RateLimit> {
        self.rate_limit
    }

    /// Registers a request-level middleware for this route
    /// (PocketBase's `Route.BindFunc`).
    ///
    /// The middleware runs after the global PocketBase layers and before the
    /// route's auth guard and handler. See [`crate::server::middleware`] for
    /// the `event.next()` contract.
    pub fn bind_func<F, Fut>(&mut self, middleware: F) -> &mut Self
    where
        F: Fn(RouteEvent) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AxumResponse> + Send + 'static,
    {
        self.middlewares
            .push(crate::server::middleware::boxed(middleware));
        self
    }

    /// Registers an already-boxed request-level middleware.
    pub fn bind(&mut self, middleware: Middleware) -> &mut Self {
        self.middlewares.push(middleware);
        self
    }

    /// Applies a tower layer to every handler registered on this route so far.
    ///
    /// The layer runs inside PocketBase's global middleware stack and inside
    /// the route auth guard, before the handler. Because the routes are stored
    /// as concrete `MethodRouter`s (no `Box<dyn Layer>`), call this after the
    /// methods have been registered:
    ///
    /// ```ignore
    /// table
    ///     .get("/custom/protected", handler)
    ///     .layer(TraceLayer::new_for_http());
    /// ```
    pub fn layer<L>(&mut self, layer: L) -> &mut Self
    where
        L: Layer<AxumRoute<Infallible>> + Clone + Send + Sync + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
    {
        for handler in &mut self.handlers {
            handler.router = handler.router.clone().layer(layer.clone());
        }
        self
    }
}

impl fmt::Debug for Route {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Route")
            .field("path", &self.path)
            .field("methods", &self.methods)
            .field("auth", &self.auth)
            .field("name", &self.name)
            .field("body_limit", &self.body_limit)
            .field("skip_success_activity_log", &self.skip_success_activity_log)
            .field("rate_limit", &self.rate_limit)
            .field("middlewares", &self.middlewares.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
struct Reservation {
    path: String,
    /// `true` reserves `path` and every descendant, `false` only `path`.
    subtree: bool,
}

/// Custom-route router plus the optional global fallback router, plus the
/// root middleware registered through `bind_func`.
type RouterParts = (Router<Arc<App>>, Option<Router<Arc<App>>>, Vec<Middleware>);

/// Builder-side route table.
///
/// ```ignore
/// let mut builder = ServerBuilder::new(app);
/// builder.route_table().get("/custom/ping", ping);
/// builder.route_table().post("/custom/echo", echo);
/// let router = builder.build()?;
/// ```
#[derive(Default)]
pub struct RouteTable {
    routes: Vec<Route>,
    fallbacks: Vec<Router<Arc<App>>>,
    reservations: Vec<Reservation>,
    /// Root request-level middleware (PocketBase `Router.BindFunc`). Applied to
    /// the whole built router, built-in routes included.
    middlewares: Vec<Middleware>,
}

/// A declarative route registration for embedders and compiled plugins.
///
/// [`RouteSpec`] captures the path, method, handler and the route-wide
/// metadata (`auth`, name, body limit) and installs them into a
/// [`RouteTable`] when passed to [`crate::server::ServerBuilder::route_spec`].
/// It exists so extension code can return route descriptions without borrowing
/// the builder's table, while still using the same validation, middleware and
/// manifest path as a direct [`RouteTable::get`] call.
///
/// The handler stays type-erased inside the closure, so the spec is a single
/// concrete type suitable for `Vec<RouteSpec>` in a plugin registry.
pub struct RouteSpec {
    meta: RouteMeta,
    install: RouteInstaller,
}

type RouteInstaller = Box<dyn FnOnce(&mut RouteTable, RouteMeta) + Send>;

#[derive(Clone, Default)]
struct RouteMeta {
    auth: RouteAuth,
    name: Option<String>,
    body_limit: Option<usize>,
    skip_success_activity_log: bool,
    rate_limit: Option<RateLimit>,
    middlewares: Vec<Middleware>,
}

impl RouteSpec {
    /// Creates a `GET` spec.
    pub fn get<H, T>(path: impl Into<String>, handler: H) -> Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        Self::new(MethodSet::GET, path, handler)
    }

    /// Creates a `POST` spec.
    pub fn post<H, T>(path: impl Into<String>, handler: H) -> Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        Self::new(MethodSet::POST, path, handler)
    }

    /// Creates a `PUT` spec.
    pub fn put<H, T>(path: impl Into<String>, handler: H) -> Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        Self::new(MethodSet::PUT, path, handler)
    }

    /// Creates a `PATCH` spec.
    pub fn patch<H, T>(path: impl Into<String>, handler: H) -> Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        Self::new(MethodSet::PATCH, path, handler)
    }

    /// Creates a `DELETE` spec.
    pub fn delete<H, T>(path: impl Into<String>, handler: H) -> Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        Self::new(MethodSet::DELETE, path, handler)
    }

    /// Creates a spec for an arbitrary method set.
    pub fn route<H, T>(methods: MethodSet, path: impl Into<String>, handler: H) -> Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        Self::new(methods, path, handler)
    }

    fn new<H, T>(methods: MethodSet, path: impl Into<String>, handler: H) -> Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        let path = path.into();
        Self {
            meta: RouteMeta::default(),
            install: Box::new(move |table, meta| {
                let route = table.route(methods, path, handler);
                route.with_auth(meta.auth);
                if let Some(name) = meta.name {
                    route.named(name);
                }
                if let Some(limit) = meta.body_limit {
                    route.body_limit(limit);
                }
                if meta.skip_success_activity_log {
                    route.skip_success_activity_log();
                }
                if let Some(limit) = meta.rate_limit {
                    route.rate_limit(limit.max_requests, limit.window);
                }
                for middleware in meta.middlewares {
                    route.bind(middleware);
                }
            }),
        }
    }

    /// Sets the route-wide authentication policy.
    #[must_use]
    pub fn with_auth(mut self, auth: RouteAuth) -> Self {
        self.meta.auth = auth;
        self
    }

    /// Sets the manifest name.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.meta.name = Some(name.into());
        self
    }

    /// Sets a per-route request body limit (`0` removes it).
    #[must_use]
    pub fn body_limit(mut self, limit: usize) -> Self {
        self.meta.body_limit = (limit > 0).then_some(limit);
        self
    }

    /// Excludes successful requests on this route from `_logs`.
    #[must_use]
    pub fn skip_success_activity_log(mut self) -> Self {
        self.meta.skip_success_activity_log = true;
        self
    }

    /// Applies a fixed-window rate limit to this route.
    #[must_use]
    pub fn rate_limit(mut self, max_requests: u32, window: Duration) -> Self {
        self.meta.rate_limit = Some(RateLimit {
            max_requests,
            window,
        });
        self
    }

    /// Registers a request-level middleware for this route.
    #[must_use]
    pub fn bind_func<F, Fut>(mut self, middleware: F) -> Self
    where
        F: Fn(RouteEvent) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AxumResponse> + Send + 'static,
    {
        self.meta
            .middlewares
            .push(crate::server::middleware::boxed(middleware));
        self
    }

    pub(crate) fn install(self, table: &mut RouteTable) {
        (self.install)(table, self.meta);
    }
}

impl RouteTable {
    /// Creates an empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers request-level middleware on the whole router
    /// (PocketBase's `Router.BindFunc`).
    ///
    /// The middleware runs for **every** request the built router serves,
    /// including the built-in API routes, the dashboard and the fallback. It
    /// sits inside PocketBase's body-limit layer and outside
    /// `rejectUnknownToken`, i.e. the upstream priority-0 band. Registration
    /// order is execution order: the first middleware registered is the
    /// outermost.
    ///
    /// ```ignore
    /// builder.route_table().bind_func(|event| async move {
    ///     let response = event.next().await;
    ///     // inspect or rewrite `response`
    ///     response
    /// });
    /// ```
    pub fn bind_func<F, Fut>(&mut self, middleware: F) -> &mut Self
    where
        F: Fn(RouteEvent) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AxumResponse> + Send + 'static,
    {
        self.middlewares
            .push(crate::server::middleware::boxed(middleware));
        self
    }

    /// Registers an already-boxed root middleware.
    pub fn bind(&mut self, middleware: Middleware) -> &mut Self {
        self.middlewares.push(middleware);
        self
    }

    /// Number of root middlewares registered through [`Self::bind_func`].
    #[must_use]
    pub fn middleware_count(&self) -> usize {
        self.middlewares.len()
    }

    /// Mounts a directory as a static route under `url_prefix`
    /// (PocketBase's `apis.Static(os.DirFS(dir), false)`).
    ///
    /// Registers `GET {prefix}` (redirect to the trailing-slash form) and
    /// `GET {prefix}/{*path}`. The directory's `index.html` is served for
    /// directory requests; a missing entry is PocketBase's `404 File not
    /// found.` envelope.
    pub fn static_dir(
        &mut self,
        url_prefix: impl Into<String>,
        dir: impl Into<PathBuf>,
    ) -> &mut Route {
        self.static_dir_with_index_fallback(url_prefix, dir, false)
    }

    /// [`Self::static_dir`] with PocketBase's SPA `indexFallback` behavior.
    ///
    /// With `index_fallback`, a missing path is answered with the root
    /// `index.html` (the `apis.Static(fsys, true)` mode used by SPA bundles).
    pub fn static_dir_with_index_fallback(
        &mut self,
        url_prefix: impl Into<String>,
        dir: impl Into<PathBuf>,
        index_fallback: bool,
    ) -> &mut Route {
        let prefix = normalize_static_prefix(&url_prefix.into());
        let root = Arc::new(StaticDirectory::new(dir.into(), index_fallback));

        if !prefix.is_empty() {
            let bare = Arc::clone(&root);
            self.get(prefix.clone(), move |request: Request| {
                let bare = Arc::clone(&bare);
                async move { bare.dispatch(Some(""), request).await }
            });
        }

        // Go's `{path...}` pattern also matches the bare trailing-slash form,
        // which renders the directory's `index.html`.
        let root_path = if prefix.is_empty() {
            "/".to_owned()
        } else {
            format!("{prefix}/")
        };
        let root_index = Arc::clone(&root);
        self.get(root_path, move |request: Request| {
            let root_index = Arc::clone(&root_index);
            async move { root_index.dispatch(Some(""), request).await }
        });

        let wildcard_path = if prefix.is_empty() {
            "/{*path}".to_owned()
        } else {
            format!("{prefix}/{{*path}}")
        };
        let catch_all = Arc::clone(&root);
        self.get(
            wildcard_path,
            move |params: RawPathParams, request: Request| {
                let catch_all = Arc::clone(&catch_all);
                async move {
                    let relative = params
                        .iter()
                        .find_map(|(name, value)| (name == "path").then_some(value));
                    // An empty wildcard is treated as the directory root.
                    catch_all
                        .dispatch(Some(relative.unwrap_or_default()), request)
                        .await
                }
            },
        )
    }

    /// Alias of [`Self::static_dir`] for an OS filesystem root
    /// (PocketBase's `os.DirFS` + `apis.Static`).
    ///
    /// Ferrobase has no `embed.FS` equivalent; embedded assets are materialized
    /// to a directory and mounted here.
    pub fn static_fs(
        &mut self,
        url_prefix: impl Into<String>,
        root: impl Into<PathBuf>,
    ) -> &mut Route {
        self.static_dir(url_prefix, root)
    }

    /// Static route with the SPA fallback enabled.
    pub fn static_fs_with_index_fallback(
        &mut self,
        url_prefix: impl Into<String>,
        root: impl Into<PathBuf>,
        index_fallback: bool,
    ) -> &mut Route {
        self.static_dir_with_index_fallback(url_prefix, root, index_fallback)
    }

    /// Registers a `GET` handler.
    pub fn get<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.register(MethodSet::GET, path.into(), get(handler))
    }

    /// Registers a `POST` handler.
    pub fn post<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.register(MethodSet::POST, path.into(), post(handler))
    }

    /// Registers a `PUT` handler.
    pub fn put<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.register(MethodSet::PUT, path.into(), put(handler))
    }

    /// Registers a `PATCH` handler.
    pub fn patch<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.register(MethodSet::PATCH, path.into(), patch(handler))
    }

    /// Registers a `DELETE` handler.
    pub fn delete<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.register(MethodSet::DELETE, path.into(), delete(handler))
    }

    /// Registers a `HEAD` handler.
    pub fn head<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.register(MethodSet::HEAD, path.into(), head(handler))
    }

    /// Registers an `OPTIONS` handler.
    pub fn options<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.register(MethodSet::OPTIONS, path.into(), options(handler))
    }

    /// Registers one handler for every HTTP method.
    ///
    /// The handler can inspect [`crate::server::RouteContext::method`] to
    /// branch per method, matching PocketBase's `any(...)` dispatchers. An
    /// `any(...)` route conflicts with an explicit method on the same path
    /// during [`RouteTable::validate`] (`BuildError::DuplicateRoute`).
    pub fn any<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.register(MethodSet::ANY, path.into(), any(handler))
    }

    /// Registers one handler for a set of HTTP methods.
    ///
    /// ```ignore
    /// table.route(MethodSet::GET.union(MethodSet::POST), "/custom/echo", echo);
    /// ```
    ///
    /// `GET` also serves `HEAD` (axum strips the response body), so a
    /// `GET`-only entry covers both and the manifest reports both.
    pub fn route<H, T>(
        &mut self,
        methods: MethodSet,
        path: impl Into<String>,
        handler: H,
    ) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        let router = method_router(methods, handler);
        self.register(methods, path.into(), router)
    }

    /// Registers a global fallback.
    ///
    /// The fallback is only considered after every registered route. Registering
    /// two fallbacks makes [`RouteTable::validate`] return
    /// [`BuildError::DuplicateFallback`].
    pub fn fallback<H, T>(&mut self, handler: H) -> &mut Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.fallbacks
            .push(Router::<Arc<App>>::new().fallback(handler));
        self
    }

    /// Reserves `path` and every descendant for the built-in router.
    ///
    /// Custom routes that match the reservation (or fall below it) fail
    /// validation with [`BuildError::ReservedPath`].
    pub fn reserve(&mut self, path: impl Into<String>) -> &mut Self {
        self.reservations.push(Reservation {
            path: path.into(),
            subtree: true,
        });
        self
    }

    /// Reserves exactly `path` for the built-in router.
    pub fn reserve_exact(&mut self, path: impl Into<String>) -> &mut Self {
        self.reservations.push(Reservation {
            path: path.into(),
            subtree: false,
        });
        self
    }

    /// Moves every route of `table` under `prefix`.
    ///
    /// Fallbacks are global and are therefore moved as-is. A table with a
    /// fallback should only be mounted at the root for P0; mounting one with a
    /// fallback makes the fallback apply to the whole parent router.
    pub fn mount(&mut self, prefix: impl Into<String>, mut table: Self) -> &mut Self {
        let prefix = prefix.into();
        for route in &mut table.routes {
            route.path = join_paths(&prefix, &route.path);
        }
        // Group middleware applies to the mounted routes only, so it becomes
        // route middleware (before the route's own middleware) instead of
        // leaking onto the parent router.
        let group_middlewares = std::mem::take(&mut table.middlewares);
        if !group_middlewares.is_empty() {
            for route in &mut table.routes {
                let mut middlewares = group_middlewares.clone();
                middlewares.append(&mut route.middlewares);
                route.middlewares = middlewares;
            }
        }
        for reservation in &mut table.reservations {
            reservation.path = join_paths(&prefix, &reservation.path);
        }
        self.routes.append(&mut table.routes);
        self.reservations.append(&mut table.reservations);
        self.fallbacks.append(&mut table.fallbacks);
        self
    }

    /// Creates a nested route group sharing this table.
    pub fn group(&mut self, prefix: impl Into<String>) -> RouteGroup<'_> {
        RouteGroup {
            table: self,
            prefix: prefix.into(),
        }
    }

    /// Returns the registered fallback count.
    #[must_use]
    pub fn fallback_count(&self) -> usize {
        self.fallbacks.len()
    }

    /// Manifest describing the routes currently registered in this table.
    #[must_use]
    pub fn manifest(&self) -> RouteManifest {
        RouteManifest::from_table(self)
    }

    pub(crate) fn manifest_entries(
        &self,
    ) -> impl Iterator<Item = (&str, MethodSet, RouteAuth, Option<&str>)> {
        self.routes.iter().map(|route| {
            (
                route.path.as_str(),
                route.methods,
                route.auth,
                route.name.as_deref(),
            )
        })
    }

    /// Validates the table without building an `axum::Router`.
    ///
    /// No panic can escape this method for any path string.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.fallbacks.len() > 1 {
            return Err(BuildError::DuplicateFallback);
        }

        let mut parsed_routes = Vec::with_capacity(self.routes.len());
        for route in &self.routes {
            parsed_routes.push(parse_path(&route.path).map_err(|reason| {
                BuildError::InvalidPath {
                    path: route.path.clone(),
                    reason,
                }
            })?);
        }

        let mut parsed_reservations = Vec::with_capacity(self.reservations.len());
        for reservation in &self.reservations {
            parsed_reservations.push(parse_path(&reservation.path).map_err(|reason| {
                BuildError::InvalidReservation {
                    path: reservation.path.clone(),
                    reason,
                }
            })?);
        }

        for route in &self.routes {
            if let Some(reservation) = self
                .reservations
                .iter()
                .find(|reservation| reservation_matches(reservation, &route.path))
            {
                return Err(BuildError::ReservedPath {
                    path: route.path.clone(),
                    reserved: reservation.path.clone(),
                });
            }

            if route.methods.is_empty() {
                return Err(BuildError::EmptyMethodSet {
                    path: route.path.clone(),
                });
            }

            // Two handlers may cover overlapping method sets (`get` implies
            // `HEAD`; `route(GET|POST, ...)` covers both). Report the first
            // duplicated concrete method so the error stays actionable.
            for method in [
                Method::GET,
                Method::HEAD,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
                Method::OPTIONS,
                Method::TRACE,
                Method::CONNECT,
            ] {
                let count = route
                    .handlers
                    .iter()
                    .filter(|handler| handler.methods.contains(&method))
                    .count();
                if count > 1 {
                    return Err(BuildError::DuplicateRoute {
                        method: method.as_str().to_owned(),
                        path: route.path.clone(),
                    });
                }
            }
        }

        let mut trie = TrieNode::default();
        for (reservation, parsed) in self.reservations.iter().zip(&parsed_reservations) {
            insert_trie(&mut trie, parsed, &reservation.path)?;
        }
        for (route, parsed) in self.routes.iter().zip(&parsed_routes) {
            insert_trie(&mut trie, parsed, &route.path)?;
        }

        Ok(())
    }

    /// Consumes the table and produces the custom route router plus an optional
    /// fallback router.
    ///
    /// Keeping the fallback as a separate router lets
    /// [`crate::router::router_with_request_log_custom`] merge it before the
    /// built-in fallback is installed, avoiding axum's "both routers have a
    /// fallback" panic.
    pub(crate) fn into_router_parts(self, app: Arc<App>) -> Result<RouterParts, BuildError> {
        self.validate()?;

        let mut router = Router::<Arc<App>>::new();
        for route in self.routes {
            let path = route.path;
            let auth = route.auth;
            let wildcard = wildcard_name(&path);
            let runtime = RouteRuntime {
                app: Arc::clone(&app),
                middlewares: Arc::new(route.middlewares),
                body_limit: route.body_limit,
                wildcard,
                rate_limit: route
                    .rate_limit
                    .map(|limit| Arc::new(RouteRateLimiter::new(limit))),
                skip_success_activity_log: route.skip_success_activity_log,
            };
            let handlers: Vec<(MethodSet, MethodRouter<()>)> = route
                .handlers
                .into_iter()
                .map(|handler| {
                    let mut method_router = handler.router;
                    if auth != RouteAuth::None {
                        method_router = method_router
                            .layer(middleware::from_fn_with_state(auth, route_auth_guard));
                    }
                    (handler.methods, method_router.with_state(Arc::clone(&app)))
                })
                .collect();
            router = router.route_service(&path, dispatch_service(runtime, handlers));
        }

        let fallback = self.fallbacks.into_iter().next();
        Ok((router, fallback, self.middlewares))
    }

    fn register(
        &mut self,
        methods: MethodSet,
        path: String,
        router: MethodRouter<Arc<App>>,
    ) -> &mut Route {
        let index = match self.routes.iter().position(|route| route.path == path) {
            Some(index) => index,
            None => {
                self.routes.push(Route::new(path));
                self.routes.len() - 1
            }
        };

        let route = &mut self.routes[index];
        let mut effective = MethodSet::EMPTY;
        effective.insert_set(methods);
        route.methods.insert_set(effective);
        route.handlers.push(RouteHandler {
            methods: effective,
            router,
        });
        route
    }
}

impl fmt::Debug for RouteTable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RouteTable")
            .field("routes", &self.routes)
            .field("fallbacks", &self.fallbacks.len())
            .field("reservations", &self.reservations)
            .field("middlewares", &self.middlewares.len())
            .finish()
    }
}

/// A nested registration group.
///
/// Groups only contribute a prefix; middleware/auth still binds to individual
/// routes in P0.
pub struct RouteGroup<'a> {
    table: &'a mut RouteTable,
    prefix: String,
}

impl<'a> RouteGroup<'a> {
    /// Creates a nested group by appending `prefix` to this group's prefix.
    pub fn group(&mut self, prefix: impl Into<String>) -> RouteGroup<'_> {
        RouteGroup {
            table: &mut *self.table,
            prefix: join_paths(&self.prefix, &prefix.into()),
        }
    }

    /// Registers a `GET` handler under this group.
    pub fn get<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.table
            .register(MethodSet::GET, self.path(path), get(handler))
    }

    /// Registers a `POST` handler under this group.
    pub fn post<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.table
            .register(MethodSet::POST, self.path(path), post(handler))
    }

    /// Registers a `PUT` handler under this group.
    pub fn put<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.table
            .register(MethodSet::PUT, self.path(path), put(handler))
    }

    /// Registers a `PATCH` handler under this group.
    pub fn patch<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.table
            .register(MethodSet::PATCH, self.path(path), patch(handler))
    }

    /// Registers a `DELETE` handler under this group.
    pub fn delete<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.table
            .register(MethodSet::DELETE, self.path(path), delete(handler))
    }

    /// Registers a `HEAD` handler under this group.
    pub fn head<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.table
            .register(MethodSet::HEAD, self.path(path), head(handler))
    }

    /// Registers an `OPTIONS` handler under this group.
    pub fn options<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.table
            .register(MethodSet::OPTIONS, self.path(path), options(handler))
    }

    /// Registers one handler for every method under this group.
    pub fn any<H, T>(&mut self, path: impl Into<String>, handler: H) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        self.table
            .register(MethodSet::ANY, self.path(path), any(handler))
    }

    /// Registers one handler for a set of methods under this group.
    pub fn route<H, T>(
        &mut self,
        methods: MethodSet,
        path: impl Into<String>,
        handler: H,
    ) -> &mut Route
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        let router = method_router(methods, handler);
        self.table.register(methods, self.path(path), router)
    }

    /// Mounts a static directory under this group's prefix.
    pub fn static_dir(&mut self, path: impl Into<String>, dir: impl Into<PathBuf>) -> &mut Route {
        let prefix = self.path(path);
        self.table.static_dir(prefix, dir)
    }

    /// [`Self::static_dir`] with the SPA `indexFallback` behavior.
    pub fn static_dir_with_index_fallback(
        &mut self,
        path: impl Into<String>,
        dir: impl Into<PathBuf>,
        index_fallback: bool,
    ) -> &mut Route {
        let prefix = self.path(path);
        self.table
            .static_dir_with_index_fallback(prefix, dir, index_fallback)
    }

    /// Reserves a built-in subtree below this group.
    pub fn reserve(&mut self, path: impl Into<String>) -> &mut Self {
        self.table.reserve(join_paths(&self.prefix, &path.into()));
        self
    }

    fn path(&self, path: impl Into<String>) -> String {
        join_paths(&self.prefix, &path.into())
    }
}

/// Normalizes a static-route prefix: leading slash, no trailing slash, and the
/// empty string for the router root.
fn normalize_static_prefix(prefix: &str) -> String {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        String::new()
    } else if prefix.starts_with('/') {
        prefix.to_owned()
    } else {
        format!("/{prefix}")
    }
}

/// Joins a group prefix and a route path, preserving a deliberate trailing `/`.
/// Joins a group prefix with a route path, PocketBase style.
///
/// Exposed because the `#[controller]` macro computes the same full path at
/// expansion time, and the two must agree exactly.
#[must_use]
pub fn join_paths(prefix: &str, path: &str) -> String {
    if prefix.is_empty() || prefix == "/" {
        return if path.is_empty() {
            "/".to_owned()
        } else {
            path.to_owned()
        };
    }

    let prefix = prefix.trim_end_matches('/');
    if path.is_empty() {
        return prefix.to_owned();
    }
    if path == "/" {
        return format!("{prefix}/");
    }
    format!("{prefix}/{}", path.trim_start_matches('/'))
}

#[derive(Clone, Debug)]
enum Segment {
    Static(String),
    Param { name: String, catch_all: bool },
}

fn parse_path(path: &str) -> Result<Vec<Segment>, String> {
    if !path.starts_with('/') {
        return Err("path must start with `/`".to_owned());
    }
    if path == "/" {
        return Ok(Vec::new());
    }
    // A single trailing slash is the canonical directory form used by static
    // routes (`/public/`); it is equivalent to the bare path for trie
    // validation purposes.
    let path = path.strip_suffix('/').unwrap_or(path);
    if path.is_empty() {
        return Ok(Vec::new());
    }

    let mut segments = Vec::new();
    let mut iter = path[1..].split('/').peekable();
    while let Some(raw) = iter.next() {
        if raw.is_empty() {
            return Err("empty path segment".to_owned());
        }

        let segment = parse_segment(raw)?;
        if matches!(
            segment,
            Segment::Param {
                catch_all: true,
                ..
            }
        ) && iter.peek().is_some()
        {
            return Err("catch-all wildcard must be the last segment".to_owned());
        }
        segments.push(segment);
    }
    Ok(segments)
}

fn parse_segment(raw: &str) -> Result<Segment, String> {
    // Reject the parameter syntaxes this router does *not* implement, instead of
    // letting them through as literals. `axum` 0.8 panics inside
    // `Router::route_service` on a `:name` segment (verified on 0.8.9,
    // `routing/mod.rs:202`), and this module promises "a malformed route table
    // must produce a typed error, never an `axum` panic during router
    // construction" (see the module docs). A `*rest` segment would likewise be a
    // literal here while meaning "catch-all" to a reader.
    if raw.starts_with(':') || raw.starts_with('*') {
        return Err(format!(
            "unsupported parameter syntax `{raw}`: \
             write parameters as `{{name}}` and catch-alls as `{{*rest}}`"
        ));
    }
    let starts = raw.starts_with('{');
    let ends = raw.ends_with('}');
    if !starts && !ends {
        if raw.contains('{') || raw.contains('}') {
            return Err(format!("malformed wildcard segment `{raw}`"));
        }
        return Ok(Segment::Static(raw.to_owned()));
    }
    if !starts || !ends {
        return Err(format!("malformed wildcard segment `{raw}`"));
    }

    let inner = &raw[1..raw.len() - 1];
    if inner.is_empty() {
        return Err("wildcard name cannot be empty".to_owned());
    }
    if inner.contains('{') || inner.contains('}') || inner.contains('/') {
        return Err(format!("malformed wildcard name `{inner}`"));
    }

    if let Some(name) = inner.strip_prefix('*') {
        if name.is_empty() {
            return Err("catch-all wildcard name cannot be empty".to_owned());
        }
        return Ok(Segment::Param {
            name: name.to_owned(),
            catch_all: true,
        });
    }

    Ok(Segment::Param {
        name: inner.to_owned(),
        catch_all: false,
    })
}

/// Returns the catch-all parameter name of ``path``, if it has one.
fn wildcard_name(path: &str) -> Option<String> {
    parse_path(path)
        .ok()?
        .into_iter()
        .find_map(|segment| match segment {
            Segment::Param {
                name,
                catch_all: true,
            } => Some(name),
            _ => None,
        })
}

fn reservation_matches(reservation: &Reservation, path: &str) -> bool {
    if !reservation.subtree {
        return path == reservation.path;
    }
    if reservation.path == "/" {
        return path.starts_with('/');
    }
    path == reservation.path
        || path
            .strip_prefix(&reservation.path)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[derive(Default)]
struct TrieNode {
    children: BTreeMap<String, TrieNode>,
    param: Option<ParamNode>,
}

struct ParamNode {
    name: String,
    catch_all: bool,
    owner: String,
    node: Box<TrieNode>,
}

fn insert_trie(root: &mut TrieNode, segments: &[Segment], owner: &str) -> Result<(), BuildError> {
    let mut node = root;
    for (index, segment) in segments.iter().enumerate() {
        let is_last = index + 1 == segments.len();
        match segment {
            Segment::Static(value) => {
                node = node.children.entry(value.clone()).or_default();
            }
            Segment::Param { name, catch_all } => {
                if *catch_all && !is_last {
                    return Err(BuildError::InvalidPath {
                        path: owner.to_owned(),
                        reason: "catch-all wildcard must be the last segment".to_owned(),
                    });
                }

                let slot = node.param.get_or_insert_with(|| ParamNode {
                    name: name.clone(),
                    catch_all: *catch_all,
                    owner: owner.to_owned(),
                    node: Box::new(TrieNode::default()),
                });

                if slot.name != *name {
                    return Err(BuildError::WildcardNameMismatch {
                        path: owner.to_owned(),
                        existing: slot.owner.clone(),
                    });
                }
                if slot.catch_all != *catch_all {
                    return Err(BuildError::RouteConflict {
                        path: owner.to_owned(),
                        existing: slot.owner.clone(),
                    });
                }
                if slot.catch_all && !is_last {
                    return Err(BuildError::RouteConflict {
                        path: owner.to_owned(),
                        existing: slot.owner.clone(),
                    });
                }
                node = &mut slot.node;
            }
        }
    }
    Ok(())
}

/// Per-route auth guard, mirroring PocketBase's priority-0 auth middleware.
async fn route_auth_guard(
    State(required): State<RouteAuth>,
    request: Request,
    next: Next,
) -> AxumResponse {
    match authorize(required, request.extensions().get::<AuthContext>()) {
        Ok(()) => next.run(request).await,
        Err(error) => error.into_response(),
    }
}

/// Pure auth-policy decision shared by the middleware and unit tests.
fn authorize(required: RouteAuth, auth: Option<&AuthContext>) -> Result<(), ApiError> {
    let is_superuser = auth.is_some_and(|auth| auth.record.is_superuser());

    match required {
        RouteAuth::None | RouteAuth::Optional => Ok(()),
        RouteAuth::Guest if auth.is_some() => Err(ApiError::bad_request(
            "The request can be accessed only by guests.",
        )),
        RouteAuth::Guest => Ok(()),
        RouteAuth::Record if auth.is_some() => Ok(()),
        RouteAuth::Record => Err(ApiError::unauthorized(
            "The request requires valid record authorization token.",
        )),
        RouteAuth::Superuser if is_superuser => Ok(()),
        RouteAuth::Superuser if auth.is_some() => Err(ApiError::forbidden(
            "The authorized record is not allowed to perform this action.",
        )),
        RouteAuth::Superuser => Err(ApiError::unauthorized(
            "The request requires valid record authorization token.",
        )),
    }
}

/// Per-route runtime state captured by the dispatcher.
#[derive(Clone)]
struct RouteRuntime {
    app: Arc<App>,
    middlewares: Arc<Vec<Middleware>>,
    body_limit: Option<usize>,
    wildcard: Option<String>,
    rate_limit: Option<Arc<RouteRateLimiter>>,
    skip_success_activity_log: bool,
}

/// Fixed-window counter set for one route (PocketBase's `rateLimiter`).
struct RouteRateLimiter {
    max_requests: u32,
    window_secs: i64,
    clients: std::sync::Mutex<std::collections::HashMap<String, RateWindow>>,
}

#[derive(Default)]
struct RateWindow {
    available: u32,
    start: i64,
}

impl RouteRateLimiter {
    fn new(limit: RateLimit) -> Self {
        Self {
            max_requests: limit.max_requests,
            window_secs: i64::try_from(limit.window.as_secs())
                .unwrap_or(i64::MAX)
                .max(1),
            clients: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Consumes one token for `key`, returning `false` once the window is
    /// exhausted. Mirrors Go's `rateClient.consume`: a fresh window resets the
    /// allowance on the first request after `interval` seconds.
    fn allow(&self, key: &str) -> bool {
        let now = ferrobase_auth::now_unix();
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let window = clients.entry(key.to_owned()).or_default();
        if now - window.start >= self.window_secs {
            window.available = self.max_requests;
            window.start = now;
        }
        if window.available > 0 {
            window.available -= 1;
            true
        } else {
            false
        }
    }
}

/// A ready-to-serve per-path dispatcher.
///
/// Using `Router::route_service` (instead of registering a `MethodRouter`
/// directly) keeps us outside axum's automatic `405 + Allow` behavior: an
/// unsupported method falls through to PocketBase's 404 envelope, just like the
/// built-in `any(...)` dispatchers.
fn dispatch_service(
    runtime: RouteRuntime,
    handlers: Vec<(MethodSet, MethodRouter<()>)>,
) -> impl Service<Request, Response = AxumResponse, Error = Infallible, Future: Send>
+ Clone
+ Send
+ Sync
+ 'static {
    let handlers = Arc::new(handlers);
    let runtime = Arc::new(runtime);

    tower::service_fn(move |mut request: Request| {
        let handlers = Arc::clone(&handlers);
        let runtime = Arc::clone(&runtime);
        async move {
            let wildcard = RouteWildcard(runtime.wildcard.clone());
            request.extensions_mut().insert(wildcard);
            if let Some(limit) = runtime.body_limit {
                request.extensions_mut().insert(RouteBodyLimit(limit));
                // Reject a declared oversized body before the handler runs,
                // mirroring PocketBase's body-limit middleware order.
                let declared = request
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok());
                if declared.is_some_and(|length| length > limit as u64) {
                    return Ok(payload_too_large().into_response());
                }
            }

            // Route-level `SkipSuccessActivityLog`: the request-scoped marker
            // is installed by the activity logger before the route chain runs.
            if runtime.skip_success_activity_log
                && let Some(marker) = request.extensions().get::<SkipSuccessActivityLog>()
            {
                marker.mark();
            }

            // Per-route rate limit (PocketBase fixed-window, RealIP key).
            if let Some(limiter) = &runtime.rate_limit {
                match crate::request_log::client_ip(&runtime.app, &request) {
                    Some(client_ip) => {
                        if !limiter.allow(&client_ip) {
                            return Ok(ApiError::too_many_requests().into_response());
                        }
                    }
                    None => tracing::warn!("Empty rate limit client key"),
                }
            }

            let method = request.method().clone();
            let Some(service) = find_service(&handlers, &method) else {
                return Ok(ApiError::unsupported_method(&method).into_response());
            };
            let service = service.clone();
            let inner: Continuation = Box::new(move |request| {
                Box::pin(async move {
                    service
                        .oneshot(request)
                        .await
                        .unwrap_or_else(|error| match error {})
                })
            });
            Ok(crate::server::middleware::run(
                Arc::clone(&runtime.middlewares),
                0,
                Arc::clone(&runtime.app),
                request,
                inner,
            )
            .await)
        }
    })
}

fn find_service<'a>(
    handlers: &'a [(MethodSet, MethodRouter<()>)],
    method: &Method,
) -> Option<&'a MethodRouter<()>> {
    handlers
        .iter()
        .find(|(registered, _)| registered.contains(method))
        .map(|(_, service)| service)
        .or_else(|| {
            // `MethodSet` already expands `GET` to `HEAD`, but keep the
            // explicit fallback for tables assembled by older callers: axum's
            // `get` endpoint serves `HEAD` with the body stripped.
            (*method == Method::HEAD)
                .then(|| {
                    handlers
                        .iter()
                        .find(|(registered, _)| registered.contains(&Method::GET))
                        .map(|(_, service)| service)
                })
                .flatten()
        })
}

#[allow(dead_code)]
fn _assert_future_send() {
    fn is_send<T: Send>() {}
    is_send::<tower::util::Oneshot<MethodRouter<()>, Request>>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    async fn ping() -> &'static str {
        "pong"
    }

    /// A `:id` segment must be a typed error, never an `axum` panic.
    ///
    /// `axum` 0.8 panics inside `route_service` on `:name` (verified on 0.8.9,
    /// `routing/mod.rs:202`), while this module promises that a malformed route
    /// table fails at build time. The parser is where that promise is kept.
    #[test]
    fn colon_parameter_syntax_is_a_build_error() {
        let error = parse_path("/charges/:id").expect_err("`:id` is not our syntax");
        // Exact match, not `contains`: a lost line-continuation once left a run
        // of 14 literal spaces in this user-facing message and `contains` could
        // not see it.
        assert_eq!(
            error,
            "unsupported parameter syntax `:id`: write parameters as `{name}` \
             and catch-alls as `{*rest}`",
        );

        let error = parse_path("/files/*rest").expect_err("`*rest` is not supported");
        assert_eq!(
            error,
            "unsupported parameter syntax `*rest`: write parameters as `{name}` \
             and catch-alls as `{*rest}`",
        );

        // The supported spellings still parse.
        assert!(parse_path("/charges/{id}").is_ok());
        assert!(parse_path("/files/{*rest}").is_ok());
    }

    #[test]
    fn method_set_round_trips_methods() {
        let mut methods = MethodSet::EMPTY;
        assert!(methods.insert(&Method::GET));
        assert!(methods.insert(&Method::POST));
        assert!(!methods.insert(&Method::GET));
        assert!(methods.contains(&Method::GET));
        assert!(methods.contains(&Method::HEAD));
        assert!(methods.contains(&Method::POST));
        assert!(!methods.contains(&Method::DELETE));
        // `GET` implies `HEAD`, exactly like axum's `get(...)` endpoint.
        assert_eq!(methods.to_string(), "GET,HEAD,POST");
        assert_eq!(methods.len(), 3);
    }

    #[test]
    fn join_paths_handles_group_edges() {
        assert_eq!(join_paths("/api", "/ping"), "/api/ping");
        assert_eq!(join_paths("/api/", "ping"), "/api/ping");
        assert_eq!(join_paths("/api", "/"), "/api/");
        assert_eq!(join_paths("", "/ping"), "/ping");
        assert_eq!(join_paths("/api", ""), "/api");
    }

    #[tokio::test]
    async fn duplicate_method_is_a_build_error() {
        let mut table = RouteTable::new();
        table.get("/dup", ping);
        table.get("/dup", ping);
        assert_eq!(
            table.validate(),
            Err(BuildError::DuplicateRoute {
                method: "GET".to_owned(),
                path: "/dup".to_owned(),
            })
        );
    }

    #[tokio::test]
    async fn different_methods_on_one_path_are_allowed() {
        let mut table = RouteTable::new();
        table.get("/multi", ping);
        table.post("/multi", ping);
        assert_eq!(table.validate(), Ok(()));
    }

    #[tokio::test]
    async fn wildcard_names_must_match_across_routes() {
        let mut table = RouteTable::new();
        table.get("/wild/{id}", ping);
        table.post("/wild/{name}", ping);
        assert!(matches!(
            table.validate(),
            Err(BuildError::WildcardNameMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn reserved_paths_are_rejected() {
        let mut table = RouteTable::new();
        table.reserve("/internal");
        table.get("/internal/secret", ping);
        assert!(matches!(
            table.validate(),
            Err(BuildError::ReservedPath { .. })
        ));
    }

    fn auth_context(collection_name: &str) -> AuthContext {
        AuthContext {
            record: crate::auth::AuthRecord {
                id: "record".to_owned(),
                collection_id: "collection".to_owned(),
                collection_name: collection_name.to_owned(),
            },
            token: "token".to_owned(),
        }
    }

    #[test]
    fn auth_policies_match_pocketbase_statuses() {
        assert!(authorize(RouteAuth::None, None).is_ok());
        assert!(authorize(RouteAuth::Guest, None).is_ok());
        assert!(authorize(RouteAuth::Optional, None).is_ok());

        let user = auth_context("users");
        let superuser = auth_context("_superusers");
        assert!(authorize(RouteAuth::Record, Some(&user)).is_ok());
        assert!(authorize(RouteAuth::Record, Some(&superuser)).is_ok());
        assert_eq!(
            authorize(RouteAuth::Record, None).unwrap_err().status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            authorize(RouteAuth::Guest, Some(&user)).unwrap_err().status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            authorize(RouteAuth::Guest, Some(&superuser))
                .unwrap_err()
                .message,
            "The request can be accessed only by guests."
        );

        assert!(authorize(RouteAuth::Superuser, Some(&superuser)).is_ok());
        assert_eq!(
            authorize(RouteAuth::Superuser, Some(&user))
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            authorize(RouteAuth::Superuser, None).unwrap_err().status,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn invalid_paths_are_typed_errors() {
        for path in ["relative", "/foo//bar", "/foo/{a", "/foo/{*rest}/tail"] {
            let mut table = RouteTable::new();
            table.get(path, ping);
            assert!(matches!(
                table.validate(),
                Err(BuildError::InvalidPath { .. })
            ));
        }
    }
}
