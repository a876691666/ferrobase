//! Loopback HTTP server backed by the existing router.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, Method};
use ferrobase_api::request_log::{LOG_FLUSH_INTERVAL, RequestLogState};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::app::TestApp;
use crate::client::{Reply, request, request_raw};

/// A running Ferrobase router on an ephemeral loopback port.
///
/// Tests that need a real socket (multipart, streaming, file downloads,
/// realtime) use [`TestServer::start`]; tests that only need the router/response
/// contract can stay in-process with [`TestApp::oneshot`].
///
/// # ServerBuilder TODO
///
/// The core `ServerBuilder` has not been merged. This type starts the current
/// [`ferrobase_api::router()`] with `axum::serve` and the production
/// [`ferrobase_api::abort_aware_make_service`] (so `/api/realtime`'s abort path
/// and `ConnectInfo` behave like `serve`). When `ServerBuilder` lands, replace
/// the body of [`TestServer::start`] and keep this public surface unchanged.
///
/// # Shutdown
///
/// [`TestServer::shutdown`] asks axum to stop accepting, waits for the server
/// task with a bounded timeout, then flushes/stops the request-log writer. Drop
/// aborts the task if a test panics before calling shutdown.
pub struct TestServer {
    base_url: String,
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
    request_log: Option<RequestLogState>,
}

impl TestServer {
    /// Binds `127.0.0.1:0` and starts the real router.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the listener cannot be bound.
    pub async fn start(app: &TestApp) -> std::io::Result<Self> {
        Self::start_with_log_flush(app, LOG_FLUSH_INTERVAL).await
    }

    /// Starts the server with a custom request-log flush cadence.
    ///
    /// Tests that inspect `/api/logs` can use a short interval instead of the
    /// production 3 seconds; [`TestServer::flush_logs`] remains the explicit
    /// synchronization point.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the listener cannot be bound.
    pub async fn start_with_log_flush(
        app: &TestApp,
        flush_interval: Duration,
    ) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");
        let (router, request_log) =
            ferrobase_api::router_with_request_log(Arc::clone(&app.app_arc()), flush_interval);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let join = tokio::spawn(async move {
            let signal = async move {
                let _ = shutdown_rx.await;
            };
            let _ = axum::serve(listener, ferrobase_api::abort_aware_make_service(router))
                .with_graceful_shutdown(signal)
                .await;
        });

        Ok(Self {
            base_url,
            addr,
            shutdown_tx: Some(shutdown_tx),
            join: Some(join),
            request_log: Some(request_log),
        })
    }

    /// Base URL (for example `http://127.0.0.1:53124`).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Bound loopback address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Sends a JSON request to this server.
    pub async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        headers: HeaderMap,
    ) -> Reply {
        request(&self.base_url, method, path, body, headers).await
    }

    /// Sends a raw-body request to this server.
    pub async fn request_raw(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        headers: HeaderMap,
    ) -> Reply {
        request_raw(&self.base_url, method, path, body, headers).await
    }

    /// Flushes pending request-log entries without stopping the writer.
    pub async fn flush_logs(&self) {
        if let Some(request_log) = &self.request_log {
            request_log.flush().await;
        }
    }

    /// Gracefully stops the listener and the request-log writer.
    ///
    /// The server task is awaited for up to five seconds; a stuck connection is
    /// aborted so teardown cannot hang the test process.
    pub async fn shutdown(mut self) {
        if let Some(shutdown_tx) = self.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }
        if let Some(mut join) = self.join.take()
            && tokio::time::timeout(Duration::from_secs(5), &mut join)
                .await
                .is_err()
        {
            join.abort();
            let _ = join.await;
        }
        if let Some(request_log) = self.request_log.take() {
            request_log.shutdown().await;
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(shutdown_tx) = self.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

impl std::fmt::Debug for TestServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TestServer")
            .field("base_url", &self.base_url)
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}
