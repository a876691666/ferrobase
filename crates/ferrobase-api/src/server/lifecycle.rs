//! Host-level serve lifecycle: bind, `OnServe`, freeze, serve, terminate.
//!
//! [`crate::server::ServerBuilder`] owns the order and [`ServeEvent`] is the
//! host-level equivalent of PocketBase's `core.ServeEvent`: a synchronous
//! startup hook receives the already-bound listener plus a mutable
//! [`RouteTable`], so it can inspect the real ephemeral address and register
//! routes.
//!
//! The order deliberately differs from PocketBase (which runs `OnServe` before
//! `net.Listen`): Ferrobase binds first, then runs the hooks, then freezes the
//! router, then accepts. That makes the actual bound address available to
//! hooks and guarantees that a bind failure never runs user hook code. Routes
//! registered from a hook are part of the same freeze, so they receive the
//! complete global layer set (CORS, security headers, auth, rate limit and the
//! body limits) exactly like built-in routes.
//!
//! Hooks are synchronous and run to completion before the server accepts a
//! single connection. They must not block forever; there is no runtime hot
//! reload and no second freeze.

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use ferrobase_core::App;
use thiserror::Error;

use crate::error::ApiError;
use crate::request_log::RequestLogState;
use crate::server::{BuildError, RouteTable};

/// TLS configuration exposed to [`ServeEvent`].
///
/// The plain HTTP builder only reports this to hooks; the CLI still owns the
/// HTTPS listener and ACME plumbing. Keeping the type here makes the event
/// surface stable for embedders that terminate TLS themselves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServeTls {
    /// Certificate chain and private key, both PEM files on disk.
    Local {
        /// PEM certificate chain path.
        cert_path: PathBuf,
        /// PEM private key path.
        key_path: PathBuf,
    },
    /// In-process ACME (HTTP-01) for the given domains.
    Acme {
        /// Domains covered by the certificate manager.
        domains: Vec<String>,
    },
}

/// Event passed to every `OnServe` hook.
///
/// The listener is already bound when the hook runs, but the router is not
/// frozen: mutating [`ServeEvent::routes`] is supported and the new routes are
/// validated and layered afterwards. `banner` can be changed by a hook; the
/// builder logs it (when non-empty) next to the actual bound address.
pub struct ServeEvent<'a> {
    /// Mutable route table. Additions are validated again before freeze.
    pub routes: &'a mut RouteTable,
    /// The bound listener, if the server adopted one before the hook.
    pub listener: Option<&'a std::net::TcpListener>,
    /// TLS description for hooks that need to know the transport mode.
    pub tls: Option<&'a ServeTls>,
    /// `true` when the instance is still running the installer flow
    /// (no real superuser exists yet).
    pub installer: bool,
    /// Startup banner. Hooks may replace it; the default is empty.
    pub banner: &'a mut String,
    /// Superuser UI extension names (PocketBase's `ServeEvent.UIExtensions`).
    ///
    /// This is the minimal, name-only surface: Ferrobase has no JS UI runtime,
    /// so hooks can register/read extension identifiers for the host (for
    /// example to render a menu) but the dashboard does not execute them.
    /// Hooks can push names or replace the list; the builder keeps the final
    /// value and exposes it through [`crate::server::ServerBuilder::ui_extension_names`]
    /// on the build path.
    pub ui_extensions: &'a mut Vec<String>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet;
    /// [`crate::server::ServerBuilder::new`] installs it before any hook runs,
    /// so an event fired by the builder normally carries `Some`. Handlers
    /// upgrade it with [`ferrobase_core::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<ferrobase_core::AppHandle>,
}

impl ServeEvent<'_> {
    /// Handle to the running app, upgraded on demand (PocketBase's `e.App`).
    ///
    /// Returns `None` only when no composition root installed the weak self
    /// handle; [`crate::server::ServerBuilder::new`] installs it before any hook
    /// runs. Equivalent to `self.app.as_ref()?.upgrade()`.
    #[must_use]
    pub fn app(&self) -> Option<std::sync::Arc<ferrobase_core::App>> {
        self.app.as_ref()?.upgrade()
    }

    /// Actual local address of the bound listener.
    #[must_use]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.listener
            .and_then(|listener| listener.local_addr().ok())
    }

    /// Mutable route table, as a method for discoverability.
    pub fn route_table(&mut self) -> &mut RouteTable {
        self.routes
    }

    /// TLS description, if any.
    #[must_use]
    pub fn tls(&self) -> Option<&ServeTls> {
        self.tls
    }

    /// Superuser UI extension names registered so far.
    #[must_use]
    pub fn ui_extensions(&self) -> &[String] {
        self.ui_extensions
    }

    /// Appends one superuser UI extension name.
    pub fn add_ui_extension(&mut self, name: impl Into<String>) -> &mut Self {
        self.ui_extensions.push(name.into());
        self
    }
}

/// Errors returned by [`crate::server::ServerBuilder::serve`].
#[derive(Debug, Error)]
pub enum ServeError {
    /// Route-table validation failed before/after `OnServe`.
    #[error(transparent)]
    Build(#[from] BuildError),
    /// Binding the configured address failed.
    #[error("failed to bind {addr}: {source}")]
    Bind {
        /// Address that could not be bound.
        addr: SocketAddr,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// A custom listener factory failed.
    #[error("listener factory failed: {0}")]
    ListenerFactory(#[source] std::io::Error),
    /// The bound listener could not be inspected or handed to the async
    /// runtime.
    #[error("listener setup failed: {0}")]
    Listener(#[source] std::io::Error),
    /// An `OnServe` hook returned an error or a route-table error after it.
    #[error("OnServe hook failed: {0:?}")]
    OnServe(ApiError),
    /// The HTTP server stopped with an I/O error.
    #[error("server error: {0}")]
    Server(#[source] std::io::Error),
}

/// Resolves on Ctrl+C (all platforms) or SIGTERM (Unix).
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("Shutdown signal received");
}

impl crate::server::ServerBuilder {
    /// Serves until Ctrl+C/SIGTERM.
    ///
    /// Equivalent to [`Self::serve_with_shutdown`] with the default signal
    /// handler.
    pub async fn serve(self) -> Result<(), ServeError> {
        self.serve_with_shutdown(shutdown_signal()).await
    }

    /// Serves until `shutdown` resolves.
    ///
    /// Order:
    ///
    /// 1. reserve built-in paths and validate the route table,
    /// 2. bind the listener (`listener` factory, else `bind_addr`, else the
    ///    app config address),
    /// 3. fire `OnServe` hooks in registration order,
    /// 4. validate again (hooks may have added routes),
    /// 5. freeze the router and apply every global layer,
    /// 6. accept with graceful shutdown,
    /// 7. flush request logs and terminate the app exactly once.
    ///
    /// Any failure before accept still tears the app down (`terminate` is
    /// idempotent) and drops the listener, so the port is released.
    pub async fn serve_with_shutdown<F>(mut self, shutdown: F) -> Result<(), ServeError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.prepare_routes();

        if let Err(error) = self.routes.validate() {
            Self::teardown(self.app.as_ref(), None).await;
            return Err(ServeError::Build(error));
        }

        let listener = match self.bind() {
            Ok(listener) => listener,
            Err(error) => {
                Self::teardown(self.app.as_ref(), None).await;
                return Err(error);
            }
        };

        if let Err(error) = self.fire_hooks(&listener) {
            drop(listener);
            Self::teardown(self.app.as_ref(), None).await;
            return Err(error);
        }

        // Hooks may have registered or changed routes: validate and freeze
        // only after they ran. `build_router` validates again as part of
        // `RouteTable::into_router_parts`.
        if let Err(error) = self.routes.validate() {
            drop(listener);
            Self::teardown(self.app.as_ref(), None).await;
            return Err(ServeError::Build(error));
        }

        let app = Arc::clone(&self.app);
        let routes = std::mem::take(&mut self.routes);
        let (built, middlewares) = match crate::router::build_router(&app, Some(routes)) {
            Ok(router) => router,
            Err(error) => {
                drop(listener);
                Self::teardown(self.app.as_ref(), None).await;
                return Err(ServeError::Build(error));
            }
        };
        let (router, request_log) =
            crate::router::freeze_router(app, built, middlewares, self.flush_interval);

        let local_addr = match listener.local_addr() {
            Ok(addr) => addr,
            Err(error) => {
                drop(listener);
                request_log.shutdown().await;
                Self::teardown(self.app.as_ref(), None).await;
                return Err(ServeError::Listener(error));
            }
        };
        if let Err(error) = listener.set_nonblocking(true) {
            drop(listener);
            request_log.shutdown().await;
            Self::teardown(self.app.as_ref(), None).await;
            return Err(ServeError::Listener(error));
        }
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                request_log.shutdown().await;
                Self::teardown(self.app.as_ref(), None).await;
                return Err(ServeError::Listener(error));
            }
        };

        tracing::info!(address = %local_addr, "Server started");
        if !self.banner.is_empty() {
            tracing::info!("{}", self.banner);
        }

        let result = axum::serve(
            listener,
            crate::connection::abort_aware_make_service(router),
        )
        .with_graceful_shutdown(shutdown)
        .await;

        Self::teardown(self.app.as_ref(), Some(request_log)).await;
        result.map_err(ServeError::Server)
    }

    /// Prepares a router for a caller-owned listener without accepting.
    ///
    /// This is the TLS/embedder counterpart of [`Self::serve`]: the caller
    /// binds the listener (TLS or plain), then this method reserves built-in
    /// routes, runs `OnServe` with the real address and optional
    /// [`ServeTls`] metadata, validates the final route table and freezes the
    /// router. The returned listener still needs `accept`/`serve`; it is
    /// returned already set to non-blocking so it can be passed to
    /// `axum_server::from_tcp` or a Tokio listener.
    ///
    /// Any failure tears the app down exactly like [`Self::serve`].
    pub async fn prepare_with_listener(
        mut self,
        listener: std::net::TcpListener,
    ) -> Result<
        (
            axum::Router,
            crate::request_log::RequestLogState,
            std::net::TcpListener,
        ),
        ServeError,
    > {
        self.prepare_routes();
        if let Err(error) = self.routes.validate() {
            Self::teardown(self.app.as_ref(), None).await;
            return Err(ServeError::Build(error));
        }
        if let Err(error) = self.fire_hooks(&listener) {
            drop(listener);
            Self::teardown(self.app.as_ref(), None).await;
            return Err(error);
        }
        if let Err(error) = self.routes.validate() {
            drop(listener);
            Self::teardown(self.app.as_ref(), None).await;
            return Err(ServeError::Build(error));
        }

        let app = Arc::clone(&self.app);
        let routes = std::mem::take(&mut self.routes);
        let (built, middlewares) = match crate::router::build_router(&app, Some(routes)) {
            Ok(router) => router,
            Err(error) => {
                drop(listener);
                Self::teardown(self.app.as_ref(), None).await;
                return Err(ServeError::Build(error));
            }
        };
        let (router, request_log) =
            crate::router::freeze_router(app, built, middlewares, self.flush_interval);

        if let Err(error) = listener.local_addr() {
            drop(listener);
            request_log.shutdown().await;
            Self::teardown(self.app.as_ref(), None).await;
            return Err(ServeError::Listener(error));
        }
        if let Err(error) = listener.set_nonblocking(true) {
            drop(listener);
            request_log.shutdown().await;
            Self::teardown(self.app.as_ref(), None).await;
            return Err(ServeError::Listener(error));
        }
        Ok((router, request_log, listener))
    }

    /// Binds using the listener factory, explicit address, or app config.
    fn bind(&mut self) -> Result<std::net::TcpListener, ServeError> {
        if let Some(factory) = self.listener_factory.take() {
            return factory().map_err(ServeError::ListenerFactory);
        }

        let addr = self
            .bind_addr
            .unwrap_or_else(|| self.app.config().http_addr);
        std::net::TcpListener::bind(addr).map_err(|source| ServeError::Bind { addr, source })
    }

    /// Fires every hook in registration order against one event.
    fn fire_hooks(&mut self, listener: &std::net::TcpListener) -> Result<(), ServeError> {
        if self.hooks.is_empty() {
            return Ok(());
        }

        let mut hooks = std::mem::take(&mut self.hooks);
        // PocketBase sorts its hook handlers by Priority with a stable sort on
        // Bind; sorting here reproduces that order for every serve path
        // (including `prepare_with_listener`).
        hooks.sort_by_key(|hook| hook.priority);
        let mut banner = std::mem::take(&mut self.banner);
        let mut ui_extensions = std::mem::take(&mut self.ui_extensions);
        for hook in hooks {
            let mut event = ServeEvent {
                routes: &mut self.routes,
                listener: Some(listener),
                tls: self.tls.as_ref(),
                installer: self.installer,
                banner: &mut banner,
                ui_extensions: &mut ui_extensions,
                // `ServerBuilder::new` installed the weak self handle, so this
                // is `Some` for every serve path; an app built without the
                // builder keeps `None` instead of inventing a handle.
                app: self.app.handle(),
            };
            (hook.hook)(&mut event).map_err(ServeError::OnServe)?;
        }
        self.banner = banner;
        self.ui_extensions = ui_extensions;
        Ok(())
    }

    /// Flushes request logs (when the server started), then terminates the app.
    ///
    /// Mirrors the CLI teardown order: request-log flush first (it owns API
    /// crate state), then `App::terminate` (watcher, cron, `OnTerminate`,
    /// `clear_bootstrap`). `terminate` and `clear_bootstrap` are idempotent, so
    /// an early failure path and the normal path can both call this.
    async fn teardown(app: &App, request_log: Option<RequestLogState>) {
        if let Some(request_log) = request_log {
            request_log.shutdown().await;
        }
        app.terminate().await;
        app.clear_bootstrap().await;
    }
}
