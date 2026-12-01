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
//! router as before and are used by the CLI and every existing test. Only
//! callers that explicitly ask for custom routes pay for the extra merge.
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
//! let router = builder.build()?;
//! ```

pub mod context;
pub mod manifest;
pub mod route;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use ferrobase_core::App;

pub use context::{Response, RouteContext};
pub use manifest::{RouteManifest, RouteManifestEntry};
pub use route::{BuildError, MethodSet, Route, RouteAuth, RouteGroup, RouteTable};

use crate::request_log::RequestLogState;

/// Builder for the full PocketBase-compatible router with embedder routes.
pub struct ServerBuilder {
    app: Arc<App>,
    routes: RouteTable,
}

impl ServerBuilder {
    /// Starts from an empty custom route table.
    ///
    /// Built-in paths are reserved automatically when [`Self::build`] runs.
    #[must_use]
    pub fn new(app: Arc<App>) -> Self {
        Self {
            app,
            routes: RouteTable::new(),
        }
    }

    /// Starts from an existing route table.
    #[must_use]
    pub fn with_routes(app: Arc<App>, routes: RouteTable) -> Self {
        Self { app, routes }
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

    /// Mounts a sub-table under `prefix`.
    pub fn mount(&mut self, prefix: impl Into<String>, table: RouteTable) -> &mut Self {
        self.routes.mount(prefix, table);
        self
    }

    /// Combined built-in + custom manifest.
    #[must_use]
    pub fn manifest(&self) -> RouteManifest {
        let mut manifest = RouteManifest::builtin();
        manifest.extend(self.routes.manifest());
        manifest
    }

    /// Builds the router.
    ///
    /// Validation errors are returned as [`BuildError`]; malformed or
    /// conflicting route tables never panic here. The request-log state is kept
    /// alive by the router's middleware layer, so dropping the returned handle
    /// on the build path is safe (a long-running server should use
    /// [`Self::build_with_request_log`] to flush on shutdown).
    pub fn build(self) -> Result<Router, BuildError> {
        self.build_with_request_log(crate::request_log::LOG_FLUSH_INTERVAL)
            .map(|(router, _request_log)| router)
    }

    /// Builds the router and returns the request-log writer for graceful
    /// shutdown, mirroring [`crate::router::router_with_request_log`].
    pub fn build_with_request_log(
        self,
        flush_interval: Duration,
    ) -> Result<(Router, RequestLogState), BuildError> {
        let mut routes = self.routes;
        reserve_builtin_routes(&mut routes);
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
