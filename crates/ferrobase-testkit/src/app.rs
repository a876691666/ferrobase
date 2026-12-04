//! Bootstrapped [`ferrobase_core::App`] plus temporary data directory.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, header};
use ferrobase_core::{App, Config, Result as CoreResult};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use crate::client::Reply;
use crate::hooks::{EventLog, RecordingHooks};
use crate::temp::TempDir;

/// A bootstrapped application rooted in a unique temporary directory.
///
/// `TestApp::new()` uses a fresh `pb_data`, development mode, a loopback
/// address and a public directory inside the same temporary root, so a test can
/// never read or write the checkout's real data. Use [`TestApp::builder`] to
/// adjust config knobs (busy/query timeouts, origins, ...) before bootstrap.
///
/// The app is kept behind an [`Arc`], matching the router's ownership. Call
/// [`TestApp::shutdown`] when a test needs the terminate hook to fire; dropping
/// the guard does the same best-effort when the app is uniquely owned.
pub struct TestApp {
    app: Arc<App>,
    temp: TempDir,
    events: EventLog,
    shutdown: bool,
}

impl TestApp {
    /// Creates and bootstraps a default test app.
    ///
    /// # Panics
    ///
    /// Panics with the underlying error if the temporary directory or app
    /// bootstrap fails. Tests should fail loudly at setup rather than continue
    /// with a half-initialized database.
    pub async fn new() -> Self {
        Self::builder()
            .expect("create the ferrobase-testkit temporary directory")
            .build()
            .await
            .expect("bootstrap the ferrobase-testkit app")
    }

    /// Starts a builder for a customized test app.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the temporary directory cannot be created.
    pub fn builder() -> CoreResult<TestAppBuilder> {
        TestAppBuilder::new()
    }

    /// The bootstrapped app.
    #[must_use]
    pub fn app(&self) -> &App {
        &self.app
    }

    /// A clone of the app handle (for a router or a background task).
    #[must_use]
    pub fn app_arc(&self) -> Arc<App> {
        Arc::clone(&self.app)
    }

    /// Root of the temporary directory (`pb_data` lives below it).
    #[must_use]
    pub fn temp_dir(&self) -> &Path {
        self.temp.path()
    }

    /// The app's data directory (`<temp>/pb_data`).
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.app.config().data_dir
    }

    /// Lifecycle event log bound by [`TestAppBuilder`].
    #[must_use]
    pub fn events(&self) -> &EventLog {
        &self.events
    }

    /// A recorder sharing [`TestApp::events`], for the future record hooks or
    /// manual checkpoints.
    #[must_use]
    pub fn recording_hooks(&self) -> RecordingHooks {
        RecordingHooks::from_log(self.events.clone())
    }

    /// Builds the real application router for this app.
    ///
    /// Each call creates a fresh router (and its request-log writer), matching
    /// `ferrobase_api::router`. For repeated in-process calls prefer
    /// [`TestApp::oneshot`] or start one [`crate::TestServer`].
    pub fn router(&self) -> Router {
        ferrobase_api::router(self.app_arc())
    }

    /// Sends one request through the real router without opening a socket.
    ///
    /// This is the in-process fallback until a core `ServerBuilder` exists. It
    /// exercises the same router and middleware chain as [`crate::TestServer`],
    /// minus the network layer.
    ///
    /// # Panics
    ///
    /// Panics if `path` is not rooted, the JSON body cannot be serialized, or
    /// the router panics.
    pub async fn oneshot(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        headers: HeaderMap,
    ) -> Reply {
        assert!(
            path.starts_with('/'),
            "request path must start with '/': {path:?}"
        );
        let mut builder = Request::builder().method(method).uri(path);
        for (name, value) in &headers {
            builder = builder.header(name, value);
        }
        let body = match body {
            Some(value) => {
                if !headers.contains_key(header::CONTENT_TYPE) {
                    builder = builder.header(header::CONTENT_TYPE, "application/json");
                }
                Body::from(
                    serde_json::to_vec(&value)
                        .unwrap_or_else(|error| panic!("serialize JSON request body: {error}")),
                )
            }
            None => Body::empty(),
        };
        self.oneshot_request(builder.body(body).expect("build in-process request"))
            .await
    }

    /// Sends a fully built request through the real router without a socket.
    ///
    /// Use this for multipart bodies, streaming bodies, or headers that need
    /// exact wire bytes. The returned [`Reply`] has a buffered body.
    pub async fn oneshot_request(&self, request: Request<Body>) -> Reply {
        let response = self
            .router()
            .oneshot(request)
            .await
            .expect("in-process router request failed");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("read in-process response body")
            .to_bytes()
            .to_vec();
        Reply {
            status,
            headers,
            body,
        }
    }

    /// Fires the terminate hook and releases the database when unique.
    ///
    /// The request-log writer created by [`TestApp::router`] can briefly hold
    /// the last external [`Arc`] after an in-process request returns. This
    /// method yields for up to two seconds so that writer can drain and exit,
    /// then shuts the app down. Returns `false` when another handle (a live
    /// router, server or app clone) still owns the app; drop those first and
    /// call again. Dropping the guard performs the same best-effort shutdown
    /// without waiting.
    pub async fn shutdown(&mut self) -> bool {
        if self.shutdown {
            return true;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&self.app) > 1 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.shutdown_now()
    }

    fn shutdown_now(&mut self) -> bool {
        if self.shutdown {
            return true;
        }
        // A live `Weak<App>` inside the app blocks `Arc::get_mut`; the testkit
        // is the only composition root that unwraps for teardown.
        self.app.clear_self_handle();
        let Some(app) = Arc::get_mut(&mut self.app) else {
            return false;
        };
        app.shutdown();
        self.shutdown = true;
        true
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = self.shutdown_now();
    }
}

impl std::fmt::Debug for TestApp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TestApp")
            .field("data_dir", &self.data_dir())
            .field("shutdown", &self.shutdown)
            .finish_non_exhaustive()
    }
}

type HookSetup = Box<dyn FnOnce(&mut ferrobase_core::AppHooks)>;
type AppSetup = Box<dyn FnOnce(&mut App)>;

/// Builder for [`TestApp`].
///
/// The temp directory is created immediately; bootstrap happens in
/// [`TestAppBuilder::build`] so hook bindings and config adjustments can run
/// first.
pub struct TestAppBuilder {
    temp: TempDir,
    config: Config,
    hook_setup: Option<HookSetup>,
    app_setup: Option<AppSetup>,
}

impl TestAppBuilder {
    /// Creates a builder with a fresh data directory.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the temporary directory cannot be created.
    pub fn new() -> CoreResult<Self> {
        let temp = TempDir::new("ferrobase-testkit")?;
        let data_dir = temp.path().join("pb_data");
        let public_dir = temp.path().join("pb_public");
        let config = Config::new(data_dir, SocketAddr::from(([127, 0, 0, 1], 0)), true)
            .with_public_dir(public_dir);
        Ok(Self {
            temp,
            config,
            hook_setup: None,
            app_setup: None,
        })
    }

    /// Mutates the config before bootstrap.
    #[must_use]
    pub fn with_config(mut self, configure: impl FnOnce(&mut Config)) -> Self {
        configure(&mut self.config);
        self
    }

    /// Sets the SQLite lock wait used by the app (useful for retry tests).
    #[must_use]
    pub fn with_db_busy_timeout(mut self, timeout: Duration) -> Self {
        self.config.db_busy_timeout = timeout;
        self
    }

    /// Sets the per-SELECT deadline.
    #[must_use]
    pub fn with_query_timeout(mut self, timeout: Duration) -> Self {
        self.config.query_timeout = timeout;
        self
    }

    /// Adds extra hook bindings after the recorder's lifecycle bindings.
    #[must_use]
    pub fn with_hook_setup(
        mut self,
        setup: impl FnOnce(&mut ferrobase_core::AppHooks) + 'static,
    ) -> Self {
        self.hook_setup = Some(Box::new(setup));
        self
    }

    /// Runs a setup step against the whole app before bootstrap.
    ///
    /// This is the entry point for declarative installation: `AppInstallExt`
    /// needs `&mut App`, and a declaration that owns state needs the app's hook
    /// registry, so a `&mut AppHooks` callback cannot express it. Runs after
    /// [`Self::with_hook_setup`], so a scenario can mix both styles.
    #[must_use]
    pub fn with_app_setup(mut self, setup: impl FnOnce(&mut App) + 'static) -> Self {
        self.app_setup = Some(Box::new(setup));
        self
    }

    /// Bootstraps the app and returns the guard.
    ///
    /// The lifecycle recorder (`on_bootstrap`/`on_terminate`) is always bound,
    /// so [`TestApp::events`] is usable without extra setup.
    ///
    /// # Errors
    ///
    /// Returns the core bootstrap error (database, migrations, settings, hook
    /// or plugin failure).
    pub async fn build(self) -> CoreResult<TestApp> {
        let recorder = RecordingHooks::new();
        let events = recorder.log().clone();
        let mut app = App::new(self.config);
        recorder.bind_lifecycle(app.hooks_mut());
        recorder.bind_record_hooks(app.hooks_mut());
        if let Some(setup) = self.hook_setup {
            setup(app.hooks_mut());
        }
        if let Some(setup) = self.app_setup {
            setup(&mut app);
        }
        app.bootstrap().await?;
        // Mirror production: the router installs the self handle so hook events
        // can carry a live `AppHandle`; tests that build the app directly (and
        // never go through `TestApp::router`) get the same behaviour here.
        let app = Arc::new(app);
        app.install_self_handle(&app);
        Ok(TestApp {
            app,
            temp: self.temp,
            events,
            shutdown: false,
        })
    }
}

impl std::fmt::Debug for TestAppBuilder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TestAppBuilder")
            .field("temp", &self.temp)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}
