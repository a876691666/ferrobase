//! Request-level middleware, the equivalent of PocketBase's
//! `Router.BindFunc`.
//!
//! PocketBase builds one hook chain per route out of the root router group,
//! every parent group and the route itself (`tools/router/router.go`). A
//! middleware is a `func(e *core.RequestEvent) error` that either returns a
//! response directly (short-circuit) or calls `e.Next()` and then keeps
//! running to inspect/modify the response.
//!
//! Ferrobase's [`RouteEvent`] is the same shape:
//!
//! ```ignore
//! builder.route_table().bind_func(|event| async move {
//!     let mut response = event.next().await;
//!     response.headers_mut().insert("x-powered-by", "ferrobase".parse().unwrap());
//!     response
//! });
//! ```
//!
//! * [`RouteEvent::next`] continues the chain and returns the response.
//! * Returning a response without calling `next()` short-circuits; the route
//!   handler never runs.
//! * Returning an [`crate::ApiError`] response keeps the PocketBase envelope
//!   (`status`/`message`/`data`) exactly like the existing handlers.
//!
//! Bind through [`crate::server::RouteTable::bind_func`] /
//! [`crate::server::ServeEvent::bind_func`] (global, applies to every route —
//! built-in ones included) or [`crate::server::Route::bind_func`] (one route).
//! Global middleware is installed inside PocketBase's body-limit layer and
//! outside `rejectUnknownToken`, matching upstream's priority-0 middleware
//! band.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use ferrobase_core::App;

use crate::auth::AuthContext;

/// Boxed middleware future.
/// The response type a root middleware produces.
///
/// This is axum's `Response<Body>`, re-exported under a name a middleware
/// author can write without importing axum: `event.next()` yields it and the
/// middleware must hand it back.
pub type MiddlewareResponse = Response;

pub type MiddlewareFuture = Pin<Box<dyn Future<Output = MiddlewareResponse> + Send>>;

/// One request-level middleware.
///
/// The inner closure receives the [`RouteEvent`] and returns the future that
/// produces the response.
pub type Middleware = Arc<dyn Fn(RouteEvent) -> MiddlewareFuture + Send + Sync>;

/// The continuation that runs the rest of the middleware chain and the route
/// handler.
pub(crate) type Continuation = Box<dyn FnOnce(Request) -> MiddlewareFuture + Send>;

/// Event passed to a request-level middleware (PocketBase `RequestEvent`).
///
/// The event owns the request while the middleware runs. Call
/// [`RouteEvent::next`] to continue; inspect [`RouteEvent::request`] /
/// [`RouteEvent::request_mut`] before that, and mutate the returned response
/// afterwards.
pub struct RouteEvent {
    app: Arc<App>,
    request: Request,
    continuation: Option<Continuation>,
}

impl RouteEvent {
    pub(crate) fn new(app: Arc<App>, request: Request, continuation: Continuation) -> Self {
        Self {
            app,
            request,
            continuation: Some(continuation),
        }
    }

    /// Application handle.
    #[must_use]
    pub fn app(&self) -> &Arc<App> {
        &self.app
    }

    /// Raw request.
    #[must_use]
    pub fn request(&self) -> &Request {
        &self.request
    }

    /// Mutable raw request.
    ///
    /// Useful to insert request extensions or rewrite headers before the
    /// rest of the chain runs.
    pub fn request_mut(&mut self) -> &mut Request {
        &mut self.request
    }

    /// HTTP method.
    #[must_use]
    pub fn method(&self) -> &Method {
        self.request.method()
    }

    /// Request path (without the query string).
    #[must_use]
    pub fn path(&self) -> &str {
        self.request.uri().path()
    }

    /// Request headers.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        self.request.headers()
    }

    /// Value of a request cookie by name.
    #[must_use]
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.headers()
            .get(axum::http::header::COOKIE)?
            .to_str()
            .ok()?
            .split(';')
            .filter_map(|pair| pair.split_once('='))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim())
    }

    /// Auth record loaded by the global auth middleware, if any.
    #[must_use]
    pub fn auth(&self) -> Option<&AuthContext> {
        self.request.extensions().get::<AuthContext>()
    }

    /// Returns `true` when the request carries a `_superusers` record.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.auth().is_some_and(|auth| auth.record.is_superuser())
    }

    /// Continues the chain and returns the response.
    ///
    /// Consumes the event: after this call the middleware can only work with
    /// the response it receives, exactly like PocketBase's `e.Next()`.
    #[must_use]
    pub fn next(mut self) -> MiddlewareFuture {
        let continuation = self
            .continuation
            .take()
            .expect("RouteEvent::next is called at most once");
        continuation(self.request)
    }
}

impl std::fmt::Debug for RouteEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RouteEvent")
            .field("method", self.request.method())
            .field("uri", self.request.uri())
            .field("auth", &self.auth().map(|auth| &auth.record.id))
            .finish_non_exhaustive()
    }
}

/// Boxes a middleware closure into a [`Middleware`].
pub(crate) fn boxed<F, Fut>(middleware: F) -> Middleware
where
    F: Fn(RouteEvent) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    Arc::new(move |event| Box::pin(middleware(event)))
}

/// Runs `layers[index..]` around `inner`.
///
/// Layering is registration order: the first middleware registered is the
/// outermost one (it runs first and sees the response last), matching
/// PocketBase's hook chain.
pub(crate) fn run(
    layers: Arc<Vec<Middleware>>,
    index: usize,
    app: Arc<App>,
    request: Request,
    inner: Continuation,
) -> MiddlewareFuture {
    if index >= layers.len() {
        return inner(request);
    }

    let layer = Arc::clone(&layers[index]);
    let next_layers = Arc::clone(&layers);
    let next_app = Arc::clone(&app);
    let continuation: Continuation =
        Box::new(move |request| run(next_layers, index + 1, next_app, request, inner));

    layer(RouteEvent::new(app, request, continuation))
}

/// State installed as a global layer: the root middleware list plus the app.
#[derive(Clone)]
pub(crate) struct ChainState {
    /// The registered middleware, in registration order.
    pub layers: Arc<Vec<Middleware>>,
    /// Application handle handed to each event.
    pub app: Arc<App>,
}

/// Axum entry point for the global middleware list.
pub(crate) async fn apply(
    axum::extract::State(state): axum::extract::State<ChainState>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    let inner: Continuation = Box::new(move |request| Box::pin(next.run(request)));
    run(state.layers, 0, state.app, request, inner).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn run_orders_layers_from_outermost_first() {
        let seen = Arc::new(AtomicUsize::new(0));
        let layers: Vec<Middleware> = {
            let first = Arc::clone(&seen);
            let second = Arc::clone(&seen);
            vec![
                Arc::new(move |event| {
                    let seen = Arc::clone(&first);
                    Box::pin(async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        event.next().await
                    })
                }),
                Arc::new(move |event| {
                    let seen = Arc::clone(&second);
                    Box::pin(async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        event.next().await
                    })
                }),
            ]
        };

        let inner: Continuation =
            Box::new(|_| Box::pin(async { StatusCode::IM_A_TEAPOT.into_response() }));
        let response = run(
            Arc::new(layers),
            0,
            Arc::new(unsafe_app()),
            Request::new(Body::empty()),
            inner,
        )
        .await;
        assert_eq!(response.status(), StatusCode::IM_A_TEAPOT);
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    /// A minimal `App` for pure middleware tests that never touch it.
    fn unsafe_app() -> App {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-middleware-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        App::new(config)
    }
}
