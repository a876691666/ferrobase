//! PocketBase-compatible request activity logging.
//!
//! Mirrors the `activityLogger` middleware from PocketBase's
//! `apis/middlewares.go`: every completed request is turned into one `_logs`
//! row in `<data_dir>/auxiliary.db` with `data.type = "request"`,
//! `data.url`, `data.method`, `data.status`, `data.execTime`, the client IP
//! (when known) and the request's `referer`/`userAgent`.
//!
//! # Behaviour captured from PocketBase v0.42.3
//!
//! - Requests are logged even when they fail; successes are logged at `info`,
//!   failures at `error`.
//! - `Settings.Logs.MaxDays == 0` disables logging completely, and entries
//!   below `Settings.Logs.MinLevel` are dropped before they reach the queue.
//! - Successful requests to `/api/logs*`, to `GET /api/realtime`, to the
//!   OAuth2 redirect and to static/UI files are **not** logged
//!   (`SkipSuccessActivityLog`); their failures still are.
//! - CORS preflight requests terminate before the logger, so they are not
//!   counted.
//! - `/api/health` *is* logged, exactly like upstream.
//! - The message is `"<METHOD> <path-and-query>"`, with the URI
//!   percent-decoded as Go's `url.PathUnescape` does. Upstream does **not**
//!   append the HTTP status to the message; it lives in `data.status`.
//!
//! # Non-blocking, batched writes
//!
//! Requests never touch SQLite: each accepted log is pushed onto a bounded
//! [`tokio::sync::mpsc`] channel and a single background writer task drains it.
//! The writer mirrors the cadence of PocketBase v0.42.3's `initLogger`
//! (`core/base.go`) together with `logger.BatchHandler`
//! (`tools/logger/batch_handler.go`):
//!
//! - the accumulated batch is written as soon as it reaches
//!   [`WRITE_BATCH_SIZE`] (200, Go's `BatchSize`), otherwise
//! - a [`LOG_FLUSH_INTERVAL`] (3s) timer flushes it. Go arms a `time.Ticker`
//!   with that duration and calls `handler.WriteAll(ctx)` on every tick; the
//!   ticker is reset in `BeforeAddFunc` for every accepted log, so an entry is
//!   written ~3s after the *last* queued entry rather than on fixed 3s
//!   boundaries.
//! - on shutdown ([`RequestLogState::shutdown`]) or once every state clone has
//!   been dropped, the pending tail is flushed before the writer exits
//!   (Go's `OnBootstrapClear` handler calls `WriteAll` with `BlockKey`).
//!
//! Every flush is **one** auxiliary write transaction (Go's
//! `AuxRunInTransaction` loop) and stays fire-and-forget for the request: the
//! HTTP path only enqueues. When the channel is full the entry is dropped,
//! matching PocketBase's fire-and-forget logger. The writer borrows a
//! connection from the app's pooled auxiliary handle ([`App::aux_db`], the
//! 20-connection pool PocketBase uses) for each batch instead of pinning a
//! private SQLite connection; read/write errors are only reported through
//! `tracing` (never re-entering the HTTP logger).
//!
//! [`RequestLogState::start_with_interval`] injects a custom cadence so tests
//! can exercise the timer without waiting the real 3s.
//!
//! # Console output
//!
//! PocketBase prints an accepted log from `BatchOptions.BeforeAddFunc` when
//! the app runs in dev mode (`core/base.go` + `core/log_printer.go`). The same
//! entry that is queued here is handed to [`crate::console_log`], which the
//! CLI configures at startup: in dev mode it writes the `INFO `/`└─` tree to
//! stderr, and the console layer is disabled in normal (non-dev) operation.
//! This only affects the console: the `_logs` row and its `data` payload are
//! exactly the upstream ones.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use chrono::Utc;
use ferrobase_core::App;
use ferrobase_core::settings::TrustedProxyConfig;
use ferrobase_jobs::logs::{LogEntry, LogLevel, LogStore};
use tokio::sync::{mpsc, oneshot};

use crate::error::ErrorLogData;

/// Maximum number of queued entries before new logs are dropped.
pub const LOG_QUEUE_CAPACITY: usize = 1024;

/// Maximum number of entries written in one background batch
/// (PocketBase's `BatchOptions.BatchSize: 200` in `core/base.go`).
const WRITE_BATCH_SIZE: usize = 200;

/// How long a queued entry may sit in the batch before the writer flushes it.
///
/// `initLogger` in Go's `core/base.go` arms a `time.Ticker` with this duration
/// and calls `handler.WriteAll(ctx)` on every tick; the ticker is reset for
/// every accepted log, so a lone entry is written ~3s after the *last* one was
/// enqueued.
pub const LOG_FLUSH_INTERVAL: Duration = Duration::from_secs(3);

/// PocketBase caps the stored `url` at 3000 bytes (`apis/middlewares.go`).
const MAX_URL_LEN: usize = 3000;
/// PocketBase uppercases and caps the stored `method` at 50 bytes.
const MAX_METHOD_LEN: usize = 50;
/// PocketBase caps `referer` at 2000 bytes.
const MAX_REFERER_LEN: usize = 2000;
/// PocketBase caps `userAgent` at 2000 bytes.
const MAX_USER_AGENT_LEN: usize = 2000;

/// A control message for the background writer.
///
/// Both variants carry a completion sender so [`RequestLogState::flush`] and
/// [`RequestLogState::shutdown`] can await the write instead of racing with it.
enum WriterControl {
    /// Write the pending batch and keep running.
    Flush(oneshot::Sender<()>),
    /// Write the pending batch, acknowledge and exit the writer loop.
    Shutdown(oneshot::Sender<()>),
}

/// Shared state for the request logging middleware.
///
/// Create it once per router with [`RequestLogState::start`] and install it
/// with [`axum::middleware::from_fn_with_state`].
#[derive(Clone)]
pub struct RequestLogState {
    app: Arc<App>,
    sender: mpsc::Sender<LogEntry>,
    control: mpsc::UnboundedSender<WriterControl>,
}

impl RequestLogState {
    /// Starts the background writer and returns the middleware state.
    ///
    /// The writer task is started eagerly and borrows one connection from the
    /// app's pooled auxiliary handle per batch. Outside a tokio runtime the
    /// queue has no consumer, so every entry is dropped (request handling
    /// itself never fails).
    #[must_use]
    pub fn start(app: Arc<App>) -> Self {
        Self::start_with_interval(app, LOG_FLUSH_INTERVAL)
    }

    /// Starts the background writer with an explicit flush cadence.
    ///
    /// `flush_interval` replaces PocketBase's 3s ticker. Tests inject a short
    /// interval so the timer path is exercised without a 3s wait; production
    /// callers use [`LOG_FLUSH_INTERVAL`].
    #[must_use]
    pub fn start_with_interval(app: Arc<App>, flush_interval: Duration) -> Self {
        let (sender, receiver) = mpsc::channel(LOG_QUEUE_CAPACITY);
        let (control, control_receiver) = mpsc::unbounded_channel();
        let writer_app = Arc::clone(&app);

        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(writer_loop(
                    receiver,
                    control_receiver,
                    writer_app,
                    flush_interval,
                ));
            }
            Err(_) => {
                tracing::warn!(
                    "request logging disabled: no tokio runtime available to start the writer"
                );
                drop(receiver);
                drop(control_receiver);
            }
        }

        Self {
            app,
            sender,
            control,
        }
    }

    /// Writes every queued entry and waits for the write to complete.
    ///
    /// Used by tests and by callers that need a durable snapshot without
    /// stopping the writer.
    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        if self.control.send(WriterControl::Flush(done)).is_ok() {
            let _ = wait.await;
        }
    }

    /// Flushes pending entries, stops the writer and waits until it exited.
    ///
    /// Mirrors Go's `OnBootstrapClear` handler, which calls
    /// `handler.WriteAll(ctx)` with `logger.BlockKey` set so the last batch is
    /// committed before the app is released. Idempotent: once the writer is
    /// gone the control channel is closed and this returns immediately.
    pub async fn shutdown(&self) {
        let (done, wait) = oneshot::channel();
        if self.control.send(WriterControl::Shutdown(done)).is_ok() {
            let _ = wait.await;
        }
    }
}

/// Request-scoped `SkipSuccessActivityLog` marker.
///
/// Mirrors PocketBase's `requestEventKeySkipSuccessActivityLog` (`apis/middlewares.go`):
/// the activity logger installs one marker per request, a middleware/handler
/// flips it, and a *successful* response is then not written to `_logs`.
/// Failures are still logged.
///
/// Routes can opt in declaratively with
/// [`crate::server::Route::skip_success_activity_log`]; handlers can do it per
/// request through [`crate::server::RouteContext::skip_success_activity_log`];
/// request-level middleware can flip
/// [`SkipSuccessActivityLog::from_request`] → [`SkipSuccessActivityLog::mark`].
#[derive(Clone, Debug, Default)]
pub struct SkipSuccessActivityLog(Arc<AtomicBool>);

impl SkipSuccessActivityLog {
    /// Creates an unmarked flag.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the request: successful responses are no longer stored in `_logs`.
    pub fn mark(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether the request opted out of success logging.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Returns the marker installed on `request`, if the activity logger ran.
    #[must_use]
    pub fn from_request(request: &Request) -> Option<&Self> {
        request.extensions().get::<Self>()
    }
}

/// Logs one completed request, mirroring PocketBase's `activityLogger`.
pub async fn middleware(
    State(state): State<RequestLogState>,
    mut request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    // Capture the request-derived data before the handler consumes it. The
    // settings-dependent fields (`MaxDays`, `MinLevel`, `LogIP`, `LogAuthId`,
    // `TrustedProxy`, data-size cap) are resolved *after* the handler runs.
    let meta = RequestMeta::capture(&request);
    // PocketBase's `SkipSuccessActivityLog`: install the per-request marker so
    // a route middleware/handler can flip it while the request is in flight.
    let skip_success = SkipSuccessActivityLog::new();
    request.extensions_mut().insert(skip_success.clone());
    let response = next.run(request).await;

    // Go's `logRequest` reads `event.App.Settings()` after `e.Next()`, so the
    // `PATCH /api/settings` request's own row is filtered with the *post-save*
    // log configuration (and a save that disables logging keeps no row).
    let settings = state.app.settings();
    if settings.logs.max_days <= 0 {
        return response;
    }

    let status = response.status();
    let elapsed = started.elapsed();
    // `ApiError::into_response` attaches the envelope message and validation
    // data; Go logs them as the `error` / `details` attributes.
    let log_error = response
        .extensions()
        .get::<crate::error::ErrorLogData>()
        .cloned();

    let ok_state = is_ok_state(status);
    if ok_state && (skip_success.is_set() || should_skip_success(&meta)) {
        return response;
    }

    let level = if ok_state {
        LogLevel::Info
    } else {
        LogLevel::Error
    };

    let entry = meta.into_entry(status, elapsed, level, log_error, &settings);

    // PocketBase's `initLogger` prints the accepted log from its
    // `BeforeAddFunc` *before* applying `Settings.Logs.MinLevel`, so dev-mode
    // console output is not filtered by the database retention level. The
    // console layer is configured by the CLI (dev only); the `_logs` row and
    // its data payload are unchanged.
    crate::console_log::print_request_entry(&entry);

    if i64::from(level.as_i32()) >= settings.logs.min_level && enqueue(&state.sender, entry) {
        tracing::trace!(status = status.as_u16(), "request log queued");
    }

    response
}

/// Tries to queue one entry, returning `false` when it was dropped.
///
/// A full (or closed) channel never blocks the request; PocketBase's own batch
/// logger is likewise fire-and-forget.
fn enqueue(sender: &mpsc::Sender<LogEntry>, entry: LogEntry) -> bool {
    match sender.try_send(entry) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::debug!("request log dropped: queue is full");
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Drains the queue and persists batches to `auxiliary.db`.
///
/// Mirrors Go's `BatchHandler` plus the `initLogger` ticker: entries accumulate
/// until the batch reaches [`WRITE_BATCH_SIZE`] or the flush timer — re-armed on
/// every accepted entry — expires. Closing every sender, an explicit
/// [`RequestLogState::shutdown`], and a queued [`RequestLogState::flush`] all
/// write the pending tail before returning control to the caller.
///
/// The writer keeps no connection of its own: each flush borrows one from the
/// app's pooled auxiliary handle (see [`App::aux_db`]), so the background task
/// shares PocketBase's 20-connection auxiliary pool with the logs API and the
/// retention jobs.
async fn writer_loop(
    mut receiver: mpsc::Receiver<LogEntry>,
    mut control: mpsc::UnboundedReceiver<WriterControl>,
    app: Arc<App>,
    flush_interval: Duration,
) {
    let mut batch: Vec<LogEntry> = Vec::with_capacity(WRITE_BATCH_SIZE);
    let mut control_open = true;
    let mut deadline: Option<Instant> = None;

    loop {
        // Copy the deadline so the timer future does not borrow the slot the
        // select branches update.
        let timer_deadline = deadline;
        let timer = async move {
            match timer_deadline {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            message = control.recv(), if control_open => {
                match message {
                    Some(WriterControl::Flush(done)) => {
                        deadline = None;
                        drain_ready(&mut receiver, &mut batch);
                        flush_batch(&app, &mut batch).await;
                        let _ = done.send(());
                    }
                    Some(WriterControl::Shutdown(done)) => {
                        drain_ready(&mut receiver, &mut batch);
                        flush_batch(&app, &mut batch).await;
                        let _ = done.send(());
                        break;
                    }
                    // Every `RequestLogState` is gone; keep draining whatever
                    // is still buffered on the entry channel until it closes.
                    None => control_open = false,
                }
            }
            queued = receiver.recv() => {
                match queued {
                    Some(entry) => {
                        batch.push(entry);
                        deadline = Some(Instant::now() + flush_interval);
                        if batch.len() >= WRITE_BATCH_SIZE {
                            // Batch threshold reached: flush without waiting
                            // for the tick, like Go's `Handle` -> `WriteAll`.
                            deadline = None;
                            flush_batch(&app, &mut batch).await;
                        }
                    }
                    None => {
                        // Every sender was dropped: write the tail before the
                        // task ends so a dropped state never loses rows.
                        flush_batch(&app, &mut batch).await;
                        break;
                    }
                }
            }
            () = timer, if !batch.is_empty() => {
                deadline = None;
                // Go's ticker writes everything accumulated when it fires, not
                // only what the writer drained so far.
                drain_ready(&mut receiver, &mut batch);
                flush_batch(&app, &mut batch).await;
            }
        }
    }
}

/// Moves every already-queued entry into `batch`.
///
/// The entry and control channels are independent, so a flush/shutdown request
/// can overtake entries that were enqueued but not yet observed by the writer.
/// Draining first keeps [`RequestLogState::flush`]/[`RequestLogState::shutdown`]
/// inclusive of everything enqueued before the call (Go appends to the batch
/// synchronously, so `WriteAll` sees those entries too).
fn drain_ready(receiver: &mut mpsc::Receiver<LogEntry>, batch: &mut Vec<LogEntry>) {
    while let Ok(entry) = receiver.try_recv() {
        batch.push(entry);
    }
}

/// Writes the accumulated entries as one auxiliary transaction.
///
/// `Settings` is read at write time — like Go, where `runLogsWrite` re-checks
/// `Logs.MaxDays` and `Log.DBExport` applies `Logs.MaxDataSize` while saving:
///
/// - a batch queued before a `PATCH /api/settings` that disabled logging is
///   discarded instead of resurrecting rows the settings save just purged;
/// - the data-size cap applied to a queued entry is the one in effect when it
///   reaches the database.
///
/// The batch runs on a connection borrowed from the pooled auxiliary handle
/// ([`App::aux_db`]), so the writer shares the 20-connection pool with the
/// `/api/logs` API and the retention jobs. A failure is logged and never
/// re-enters the HTTP logger.
async fn flush_batch(app: &App, batch: &mut Vec<LogEntry>) {
    if batch.is_empty() {
        return;
    }

    let settings = app.settings();
    if settings.logs.max_days <= 0 {
        batch.clear();
        return;
    }
    let max_data_size = settings.logs.max_data_size;
    let entries: Vec<LogEntry> = std::mem::take(batch);
    let hook_values: Vec<serde_json::Value> = entries.iter().map(LogEntry::json_value).collect();
    for value in &hook_values {
        if let Err(error) = app.trigger_other_model_create("_logs", value.clone()).await {
            tracing::warn!(%error, "request logging: model hook rejected the batch");
            return;
        }
    }

    let written = app
        .aux_db()
        .with_conn_result(move |connection| {
            let store = LogStore::new(connection).with_max_data_size(max_data_size);
            store.ensure_schema()?;
            store.insert_batch(&entries)
        })
        .await;

    match written {
        Ok(Ok(_)) => {
            for value in hook_values {
                app.trigger_other_model_create_success("_logs", value).await;
            }
        }
        Ok(Err(error)) => {
            for value in &hook_values {
                app.trigger_other_model_create_error("_logs", value.clone(), error.to_string())
                    .await;
            }
            tracing::warn!(%error, "request logging: failed to write logs");
        }
        Err(error) => {
            for value in &hook_values {
                app.trigger_other_model_create_error("_logs", value.clone(), error.to_string())
                    .await;
            }
            tracing::warn!(%error, "request logging: auxiliary database unavailable");
        }
    }
}

/// Request metadata captured before the handler consumes the request.
#[derive(Debug, Clone)]
struct RequestMeta {
    method: String,
    uri: String,
    path: String,
    referer: String,
    user_agent: String,
    /// Request headers captured before the handler consumes the request; the
    /// trusted-proxy resolution happens after the handler so it sees the
    /// post-save settings.
    headers: HeaderMap,
    /// Socket peer address (Go's `RemoteIP`).
    remote_ip: Option<String>,
    auth: String,
    /// Authenticated record id; only stored when `Settings.Logs.LogAuthId` was
    /// enabled *at log time*.
    auth_id: Option<String>,
}

impl RequestMeta {
    /// Captures the fields PocketBase reads in `logRequest`.
    fn capture(request: &Request) -> Self {
        let remote_ip = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|connect_info| connect_info.0.ip().to_string());

        let auth = request.extensions().get::<crate::auth::AuthContext>();
        let auth_name = auth
            .map(|context| context.record.collection_name.clone())
            .unwrap_or_default();
        let auth_id = auth.map(|context| context.record.id.clone());

        Self {
            method: cut_str(
                &request.method().as_str().to_ascii_uppercase(),
                MAX_METHOD_LEN,
            ),
            uri: cut_str(&request.uri().to_string(), MAX_URL_LEN),
            path: request.uri().path().to_owned(),
            referer: cut_str(
                header_str(request.headers(), "referer").unwrap_or(""),
                MAX_REFERER_LEN,
            ),
            user_agent: cut_str(
                header_str(request.headers(), "user-agent").unwrap_or(""),
                MAX_USER_AGENT_LEN,
            ),
            headers: request.headers().clone(),
            remote_ip,
            auth: auth_name,
            auth_id,
        }
    }

    /// Builds the `_logs` row exactly once the response status is known.
    ///
    /// `settings` is read after the handler ran, matching Go's `logRequest`
    /// (the `PATCH /api/settings` row therefore uses the new retention/log-IP
    /// config).
    ///
    /// `created` is stamped here (the event time) instead of letting SQLite's
    /// column default run at flush time: Go's `logger.Log.Time` is the slog
    /// record time, and `Log.DBExport` persists it, so ordering by `created`
    /// keeps matching upstream even when several rows share one flush batch.
    fn into_entry(
        self,
        status: StatusCode,
        elapsed: Duration,
        level: LogLevel,
        log_error: Option<ErrorLogData>,
        settings: &ferrobase_core::Settings,
    ) -> LogEntry {
        let message = format!(
            "{} {}",
            self.method,
            path_unescape(&self.uri).unwrap_or_else(|| self.uri.clone())
        );

        let mut entry = LogEntry::new(level, message)
            .with_created(Utc::now())
            .with_data("type", "request")
            .with_data("url", self.uri)
            .with_data("method", self.method)
            .with_data("referer", self.referer)
            .with_data("userAgent", self.user_agent);
        if let Some(error) = log_error {
            entry = entry
                .with_data("error", error.message)
                .with_data("details", error.details);
        }
        entry = entry
            .with_data("status", status.as_u16())
            .with_data("execTime", elapsed.as_secs_f64() * 1000.0)
            .with_data("auth", self.auth);

        // PocketBase gates both `userIP` and `remoteIP` behind LogIP.
        if settings.logs.log_ip {
            let user_ip =
                real_ip(&self.headers, &settings.trusted_proxy).or_else(|| self.remote_ip.clone());
            if let Some(ip) = user_ip {
                entry = entry.with_data("userIP", ip);
            }
            if let Some(ip) = self.remote_ip {
                entry = entry.with_data("remoteIP", ip);
            }
        }
        if settings.logs.log_auth_id
            && let Some(auth_id) = self.auth_id
        {
            entry = entry.with_data("authId", auth_id);
        }

        entry
    }
}

/// PocketBase treats `200..=399` as a benign/OK completion.
fn is_ok_state(status: StatusCode) -> bool {
    (200..400).contains(&status.as_u16())
}

/// Routes that opt out of success logging (`SkipSuccessActivityLog`).
///
/// Errors on these routes are still logged, matching PocketBase.
fn should_skip_success(meta: &RequestMeta) -> bool {
    let path = meta.path.as_str();

    // `/api/logs*` (list/stats/view/truncate) — avoids self-noise and is
    // bound with `SkipSuccessActivityLog()` upstream.
    path == "/api/logs"
        || path.starts_with("/api/logs/")
        // `GET /api/realtime` is the SSE connection; `POST` is still logged.
        || (meta.method == "GET" && path == "/api/realtime")
        // OAuth2 redirect URLs may contain sensitive query values.
        || path == "/api/oauth2-redirect"
        // Static dashboard assets are served through PocketBase's `Static`
        // handler, which disables success logging to avoid flooding.
        || !path.starts_with("/api/")
}

/// One header value as a string.
fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Resolves the client IP addressed by PocketBase's `RequestEvent.RealIP`:
/// the configured trusted proxy headers first, then the connection address.
pub(crate) fn client_ip(app: &App, request: &Request) -> Option<String> {
    let settings = app.settings();
    real_ip(request.headers(), &settings.trusted_proxy).or_else(|| {
        request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|connect_info| connect_info.0.ip().to_string())
    })
}

/// Resolves the client IP from the configured trusted proxy headers.
///
/// Mirrors `core.RequestEvent.RealIP`: uses the last occurrence of each trusted
/// header, then the rightmost valid IP (or leftmost when
/// `useLeftmostIP` is set). Returns `None` when no trusted header has an IP.
fn real_ip(headers: &HeaderMap, trusted_proxy: &TrustedProxyConfig) -> Option<String> {
    for header in &trusted_proxy.headers {
        let values: Vec<&HeaderValue> = headers.get_all(header.as_str()).iter().collect();
        let Some(value) = values.last() else {
            continue;
        };
        let Ok(raw) = value.to_str() else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }

        let candidates: Vec<&str> = raw.split(',').map(str::trim).collect();
        let found = if trusted_proxy.use_leftmost_ip {
            candidates.iter().find_map(|ip| parse_ip(ip))
        } else {
            candidates.iter().rev().find_map(|ip| parse_ip(ip))
        };
        if found.is_some() {
            return found;
        }
    }

    None
}

/// Parses one IP address, ignoring anything that is not an IP.
fn parse_ip(raw: &str) -> Option<String> {
    raw.parse::<IpAddr>().ok().map(|ip| ip.to_string())
}

/// PocketBase's `cutStr`: appends `"..."` once the value exceeds `max` bytes.
fn cut_str(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_owned();
    }

    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &value[..end])
}

/// Percent-decodes a request URI (Go's `url.PathUnescape`, without `+`).
///
/// Returns `None` for malformed escapes or non-UTF-8 output so callers can
/// fall back to the raw URI, like PocketBase does.
pub(crate) fn path_unescape(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex(*bytes.get(index + 1)?)?;
            let low = hex(*bytes.get(index + 2)?)?;
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }

    String::from_utf8(out).ok()
}

/// Hex digit value used by [`path_unescape`].
fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ApiError;
    use axum::body::Body;
    use axum::http::{Method, Request as HttpRequest, header};
    use http_body_util::BodyExt;
    use rusqlite::Connection;
    use serde_json::Value;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tower::ServiceExt;

    fn sample_request(method: Method, uri: &str) -> Request {
        let mut request = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header(header::USER_AGENT, "ferrobase-test/1.0")
            .header(header::REFERER, "http://localhost/_/")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))));
        request
    }

    fn entry_for(status: u16, elapsed: Duration) -> LogEntry {
        let request = sample_request(Method::GET, "/api/collections/demo/records?page=2");
        let meta = RequestMeta::capture(&request);
        let level = if is_ok_state(StatusCode::from_u16(status).unwrap()) {
            LogLevel::Info
        } else {
            LogLevel::Error
        };
        let settings = ferrobase_core::Settings::default();
        meta.into_entry(
            StatusCode::from_u16(status).unwrap(),
            elapsed,
            level,
            None,
            &settings,
        )
    }

    #[test]
    fn entry_has_pocketbase_request_shape() {
        let entry = entry_for(200, Duration::from_micros(12_500));

        assert_eq!(entry.level, 0);
        assert_eq!(entry.message, "GET /api/collections/demo/records?page=2");
        assert_eq!(entry.data["type"], "request");
        assert_eq!(entry.data["method"], "GET");
        assert_eq!(entry.data["url"], "/api/collections/demo/records?page=2");
        assert_eq!(entry.data["status"], 200);
        assert_eq!(entry.data["userAgent"], "ferrobase-test/1.0");
        assert_eq!(entry.data["referer"], "http://localhost/_/");
        assert_eq!(entry.data["userIP"], "127.0.0.1");
        assert_eq!(entry.data["remoteIP"], "127.0.0.1");

        let exec_time = entry.data["execTime"].as_f64().expect("execTime float");
        assert!((exec_time - 12.5).abs() < f64::EPSILON, "{exec_time}");
        assert!(entry.id.is_empty(), "SQLite must assign the log id");
        // Go's `logger.Log.Time` (event time) becomes `created`.
        assert!(entry.created.ends_with('Z'), "{}", entry.created);
        assert!(entry.created_at().is_some(), "{}", entry.created);
    }

    #[test]
    fn failure_status_logs_at_error_level() {
        let entry = entry_for(404, Duration::from_millis(1));
        assert_eq!(entry.level, 8);
        assert_eq!(entry.data["status"], 404);
        assert_eq!(entry.message, "GET /api/collections/demo/records?page=2");
    }

    #[test]
    fn ok_state_covers_2xx_and_3xx_only() {
        assert!(is_ok_state(StatusCode::OK));
        assert!(is_ok_state(StatusCode::FOUND));
        assert!(!is_ok_state(StatusCode::BAD_REQUEST));
        assert!(!is_ok_state(StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[test]
    fn message_percent_decodes_like_path_unescape() {
        let request = sample_request(Method::GET, "/api/collections/t%C3%A9st/records?q=a%20b");
        let meta = RequestMeta::capture(&request);
        let entry = meta.into_entry(
            StatusCode::OK,
            Duration::from_millis(1),
            LogLevel::Info,
            None,
            &ferrobase_core::Settings::default(),
        );

        assert_eq!(entry.message, "GET /api/collections/tést/records?q=a b");
        // The stored url keeps the original encoding.
        assert_eq!(
            entry.data["url"],
            "/api/collections/t%C3%A9st/records?q=a%20b"
        );

        // A malformed escape falls back to the raw URI.
        assert_eq!(path_unescape("/api/%zz"), None);
        assert_eq!(path_unescape("/api/a+b"), Some("/api/a+b".to_owned()));
    }

    #[test]
    fn success_skip_rules_match_pocketbase() {
        let skip = |method: Method, uri: &str| {
            let request = sample_request(method, uri);
            let meta = RequestMeta::capture(&request);
            should_skip_success(&meta)
        };

        assert!(!skip(Method::GET, "/api/health"));
        assert!(!skip(Method::HEAD, "/api/health"));
        assert!(skip(Method::GET, "/api/logs"));
        assert!(skip(Method::GET, "/api/logs/stats"));
        assert!(skip(Method::GET, "/api/logs/r123"));
        assert!(skip(Method::DELETE, "/api/logs"));
        // The skip flag is bound to the whole `/logs` group upstream; it is
        // only consulted for successful responses, so unknown sub-paths that
        // 404 are still logged (as errors).
        assert!(skip(Method::POST, "/api/logs/nope"));
        assert!(skip(Method::GET, "/api/realtime"));
        assert!(!skip(Method::POST, "/api/realtime"));
        assert!(skip(Method::GET, "/api/oauth2-redirect"));
        assert!(skip(Method::GET, "/_/"));
        assert!(skip(Method::GET, "/_/assets/index.js"));
        assert!(!skip(Method::GET, "/api/collections/posts/records"));
    }

    #[test]
    fn trusted_proxy_headers_pick_rightmost_by_default() {
        let mut request = HttpRequest::builder()
            .uri("/api/health")
            .header("x-forwarded-for", "203.0.113.9, 198.51.100.7")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 1], 8080))));

        let settings = |proxy: TrustedProxyConfig| ferrobase_core::Settings {
            trusted_proxy: proxy,
            logs: ferrobase_core::settings::LogsConfig {
                log_ip: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let entry_for_settings = |settings: &ferrobase_core::Settings| {
            RequestMeta::capture(&request).into_entry(
                StatusCode::OK,
                Duration::from_millis(1),
                LogLevel::Info,
                None,
                settings,
            )
        };

        let proxy = TrustedProxyConfig {
            headers: vec!["X-Forwarded-For".to_owned()],
            use_leftmost_ip: false,
        };
        let entry = entry_for_settings(&settings(proxy));
        assert_eq!(entry.data["userIP"], "198.51.100.7");
        assert_eq!(entry.data["remoteIP"], "10.0.0.1");

        let proxy = TrustedProxyConfig {
            headers: vec!["X-Forwarded-For".to_owned()],
            use_leftmost_ip: true,
        };
        let entry = entry_for_settings(&settings(proxy));
        assert_eq!(entry.data["userIP"], "203.0.113.9");

        // Nothing trusted configured -> falls back to the socket address.
        let entry = entry_for_settings(&settings(TrustedProxyConfig::default()));
        assert_eq!(entry.data["userIP"], "10.0.0.1");

        let request = sample_request(Method::GET, "/api/health");
        let entry = RequestMeta::capture(&request).into_entry(
            StatusCode::OK,
            Duration::from_millis(1),
            LogLevel::Info,
            None,
            &settings(TrustedProxyConfig::default()),
        );
        assert_eq!(entry.data["userIP"], "127.0.0.1");

        // `logIP = false` suppresses both fields but keeps the rest.
        let mut no_ip = ferrobase_core::Settings::default();
        no_ip.logs.log_ip = false;
        let meta = RequestMeta::capture(&request);
        let entry = meta.into_entry(
            StatusCode::OK,
            Duration::from_millis(1),
            LogLevel::Info,
            None,
            &no_ip,
        );
        assert!(entry.data.get("userIP").is_none());
        assert!(entry.data.get("remoteIP").is_none());
    }

    #[test]
    fn oversized_values_are_cut_like_cutstr() {
        let long = "ä".repeat(4000);
        assert_eq!(cut_str(&long, 2000).len(), 2003);
        assert!(cut_str(&long, 2000).ends_with("..."));
        assert_eq!(cut_str("short", 10), "short");
    }

    #[test]
    fn enqueue_drops_instead_of_blocking_when_full() {
        let (sender, _receiver) = mpsc::channel(1);
        let log = || LogEntry::new(LogLevel::Info, "queued");

        assert!(enqueue(&sender, log()));
        assert!(!enqueue(&sender, log()), "full queue must drop, not block");
    }

    /// The production cadence is PocketBase's 3s ticker.
    #[test]
    fn default_flush_interval_matches_pocketbase() {
        assert_eq!(LOG_FLUSH_INTERVAL, Duration::from_secs(3));
        assert_eq!(WRITE_BATCH_SIZE, 200);
    }

    // ---- integration: a real request becomes a readable `/api/logs` row ----

    /// Flush cadence used by most integration tests: short enough that the
    /// timer path is exercised without a real 3s wait.
    const TEST_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

    struct TestApp {
        router: axum::Router,
        app: Arc<App>,
        token: String,
        /// Kept alive (and optionally shut down/flushed) by tests.
        request_log: RequestLogState,
    }

    async fn test_app() -> TestApp {
        test_app_with_interval(TEST_FLUSH_INTERVAL).await
    }

    async fn test_app_with_interval(flush_interval: Duration) -> TestApp {
        test_app_with_interval_and(flush_interval, |_| {}).await
    }

    async fn test_app_with_interval_and(
        flush_interval: Duration,
        configure: impl FnOnce(&mut App),
    ) -> TestApp {
        test_app_with_routes(flush_interval, configure, |_| {}).await
    }

    async fn test_app_with_routes(
        flush_interval: Duration,
        configure: impl FnOnce(&mut App),
        routes: impl FnOnce(&mut crate::server::RouteTable),
    ) -> TestApp {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-request-log-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        configure(&mut app);

        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_logs', '', 'tokenkey_logs', 'logs@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [],
                )?;
                Ok(())
            })
            .await
            .expect("insert superuser");

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .unwrap()
            .auth_token
            .secret
            .clone();
        let claims = ferrobase_auth::jwt::auth_claims("su_logs", collection.id.clone());
        let token = ferrobase_auth::jwt::sign_for(
            claims,
            &format!("tokenkey_logs{secret}"),
            Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();

        let app = Arc::new(app);
        let mut table = crate::server::RouteTable::new();
        routes(&mut table);
        let (router, request_log) = crate::router::router_with_request_log_custom(
            Arc::clone(&app),
            flush_interval,
            Some(table),
        )
        .expect("router");
        TestApp {
            router,
            app,
            token,
            request_log,
        }
    }

    async fn fetch_logs(app: &TestApp) -> Value {
        let response = app
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    // perPage=1000 keeps every row these tests enqueue in the
                    // page so batch/ordering assertions can inspect them (the
                    // endpoint's default page size is 30).
                    .uri("/api/logs?perPage=1000")
                    .header(header::AUTHORIZATION, &app.token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("logs response");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).expect("logs json")
    }

    async fn wait_for_logs(app: &TestApp, expected: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let value = fetch_logs(app).await;
            if value["totalItems"].as_u64().unwrap_or(0) >= expected {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected} log(s); last response: {value}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn request_logs_fire_other_model_create_hooks() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_hook = std::sync::Arc::clone(&seen);
        let app = test_app_with_interval_and(TEST_FLUSH_INTERVAL, move |app| {
            app.hooks_mut()
                .on_model_create
                .bind_tagged("_logs", 0, move |event| {
                    let seen = std::sync::Arc::clone(&seen_hook);
                    let table = event.model.table_name().to_owned();
                    Box::pin(async move {
                        seen.lock().unwrap().push(table);
                        Ok(())
                    })
                });
        })
        .await;

        let response = app
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("health response");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = wait_for_logs(&app, 1).await;
        assert_eq!(*seen.lock().unwrap(), vec!["_logs".to_owned()]);
    }

    #[tokio::test]
    async fn health_request_is_stored_and_readable_via_logs_api() {
        let app = test_app().await;

        let response = app
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/health")
                    .header(header::USER_AGENT, "ferrobase-test/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let logs = wait_for_logs(&app, 1).await;
        // Polling `GET /api/logs` must not log itself.
        assert_eq!(logs["totalItems"], 1);
        let item = &logs["items"][0];
        assert_eq!(item["level"], 0);
        assert_eq!(item["message"], "GET /api/health");
        assert_eq!(item["data"]["type"], "request");
        assert_eq!(item["data"]["method"], "GET");
        assert_eq!(item["data"]["url"], "/api/health");
        assert_eq!(item["data"]["status"], 200);
        assert_eq!(item["data"]["userAgent"], "ferrobase-test/1.0");
        assert!(item["data"]["execTime"].as_f64().is_some());
        assert!(item["created"].as_str().unwrap().ends_with('Z'));
        assert!(item["id"].as_str().unwrap().starts_with('r'));
    }

    #[tokio::test]
    async fn failed_logs_request_is_logged_as_error() {
        let app = test_app().await;

        let response = app
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/logs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let logs = wait_for_logs(&app, 1).await;
        let item = &logs["items"][0];
        assert_eq!(item["level"], 8);
        assert_eq!(item["message"], "GET /api/logs");
        assert_eq!(item["data"]["status"], 401);
    }

    #[tokio::test]
    async fn cors_preflight_is_not_logged() {
        let app = test_app().await;

        let response = app
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/health")
                    .header(header::ORIGIN, "http://example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // Give a hypothetical (incorrect) async logger time to flush.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fetch_logs(&app).await["totalItems"], 0);
    }

    #[tokio::test]
    async fn zero_log_retention_disables_writes() {
        let app = test_app().await;
        let mut settings = (*app.app.settings()).clone();
        settings.logs.max_days = 0;
        app.app.save_settings(settings).await.unwrap();

        let response = app
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fetch_logs(&app).await["totalItems"], 0);
    }

    #[tokio::test]
    async fn min_level_drops_info_request_logs() {
        let app = test_app().await;
        let mut settings = (*app.app.settings()).clone();
        settings.logs.min_level = i64::from(LogLevel::Warn.as_i32());
        app.app.save_settings(settings).await.unwrap();

        let _ = app
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fetch_logs(&app).await["totalItems"], 0);
    }

    /// PATCHes `/api/settings` through the router (superuser token included).
    async fn patch_settings(app: &TestApp, body: &str) -> StatusCode {
        app.router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::PATCH)
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, &app.token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .expect("settings patch")
            .status()
    }

    /// Go's `activityLogger` re-reads `Settings` after the handler ran, so a
    /// settings save that changes `logs.minLevel`/`maxDays` filters (or keeps)
    /// its own request row with the **post-save** configuration.
    #[tokio::test]
    async fn settings_save_self_log_uses_post_save_configuration() {
        let app = test_app().await;

        // Seed one info-level row and wait until the writer persisted it.
        app.router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        wait_for_logs(&app, 1).await;

        // minLevel 0 -> 8: the purge removes the info row and the PATCH's own
        // success row is filtered by the new level.
        assert_eq!(
            patch_settings(&app, r#"{"logs":{"minLevel":8}}"#).await,
            StatusCode::OK
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fetch_logs(&app).await["totalItems"], 0);

        // minLevel 8 -> 0: the PATCH's own success row is recorded.
        assert_eq!(
            patch_settings(&app, r#"{"logs":{"minLevel":0}}"#).await,
            StatusCode::OK
        );
        let logs = wait_for_logs(&app, 1).await;
        assert_eq!(logs["totalItems"], 1);
        assert_eq!(logs["items"][0]["message"], "PATCH /api/settings");

        // maxDays -> 0 disables logging (and wipes previous rows).
        assert_eq!(
            patch_settings(&app, r#"{"logs":{"maxDays":0}}"#).await,
            StatusCode::OK
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fetch_logs(&app).await["totalItems"], 0);

        // maxDays 0 -> 5 re-enables it; the enabling PATCH is recorded.
        assert_eq!(
            patch_settings(&app, r#"{"logs":{"maxDays":5}}"#).await,
            StatusCode::OK
        );
        let logs = wait_for_logs(&app, 1).await;
        assert_eq!(logs["totalItems"], 1);
        assert_eq!(logs["items"][0]["message"], "PATCH /api/settings");
    }

    // ---- batching cadence: 200-entry threshold, timer flush, shutdown ----

    async fn get_health(router: &axum::Router) {
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("health response");
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// One queued entry is not written until the flush timer expires.
    ///
    /// 1s is injected instead of the real 3s: long enough to observe the row is
    /// still pending, short enough to keep the suite fast.
    #[tokio::test]
    async fn entry_waits_for_the_flush_timer() {
        let app = test_app_with_interval(Duration::from_secs(1)).await;
        get_health(&app.router).await;

        assert_eq!(
            fetch_logs(&app).await["totalItems"],
            0,
            "queued entry must not be visible before the tick"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            fetch_logs(&app).await["totalItems"],
            0,
            "the tick was re-armed when the entry was enqueued"
        );

        let logs = wait_for_logs(&app, 1).await;
        assert_eq!(logs["items"][0]["message"], "GET /api/health");
    }

    /// The 200th entry flushes immediately; the timer is 60s away, so a timely
    /// row can only come from the batch-size threshold.
    #[tokio::test]
    async fn batch_size_flushes_without_waiting_for_the_timer() {
        let app = test_app_with_interval(Duration::from_secs(60)).await;
        for _ in 0..WRITE_BATCH_SIZE {
            get_health(&app.router).await;
        }

        let logs = wait_for_logs(&app, WRITE_BATCH_SIZE as u64).await;
        assert_eq!(logs["totalItems"], WRITE_BATCH_SIZE);
        assert_eq!(
            logs["items"].as_array().unwrap().len(),
            WRITE_BATCH_SIZE,
            "one flush of exactly BatchSize rows"
        );
    }

    /// The stored `created` is the event time, not the flush time: two entries
    /// queued into one batch keep distinct timestamps, like Go's
    /// `logger.Log.Time` (which `Log.DBExport` persists as `created`).
    #[tokio::test]
    async fn created_keeps_the_event_time_not_the_flush_time() {
        let app = test_app_with_interval(Duration::from_secs(60)).await;
        get_health(&app.router).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        get_health(&app.router).await;

        app.request_log.flush().await;
        let logs = fetch_logs(&app).await;
        assert_eq!(logs["totalItems"], 2);
        let first = logs["items"][0]["created"].as_str().unwrap();
        let second = logs["items"][1]["created"].as_str().unwrap();
        assert!(
            first < second,
            "created must advance with the event, not the flush: {first} vs {second}"
        );
    }

    /// Splitting a stream across a full batch and a timer flush must preserve
    /// insertion order and neither lose nor duplicate rows.
    #[tokio::test]
    async fn batched_writes_preserve_order_without_loss_or_duplication() {
        let app = test_app_with_interval(Duration::from_millis(150)).await;
        let total = WRITE_BATCH_SIZE + 50;
        for index in 0..total {
            app.router
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .uri(format!("/api/health?seq={index}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
        }

        let logs = wait_for_logs(&app, total as u64).await;
        assert_eq!(logs["totalItems"], total);
        let messages: Vec<&str> = logs["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["message"].as_str().unwrap())
            .collect();
        assert_eq!(messages.len(), total);
        for (index, message) in messages.iter().enumerate() {
            assert_eq!(*message, format!("GET /api/health?seq={index}"));
        }
        let unique: std::collections::HashSet<&str> = messages.iter().copied().collect();
        assert_eq!(unique.len(), total, "no duplicated rows");
    }

    /// The background writer borrows from the app's pooled auxiliary handle
    /// (`App::aux_db`, PocketBase's 20-reader profile) instead of pinning a
    /// private SQLite connection, and keeps the pool profile untouched.
    #[tokio::test]
    async fn log_flushes_use_the_pooled_auxiliary_handle() {
        let app = test_app_with_interval(Duration::from_secs(60)).await;

        // The app opens auxiliary.db with PocketBase's 20-reader pool.
        assert_eq!(app.app.aux_db().read_pool_size(), 20);
        assert_eq!(
            app.app.aux_db().path(),
            app.app.config().data_dir.join("auxiliary.db")
        );

        // Flushing a batch must check a connection out of that pool. The
        // acquisition counter is shared by every clone of the handle, so a
        // writer that opened its own `rusqlite::Connection` would leave it
        // unchanged.
        let before = app.app.aux_db().read_pool_acquisitions();
        get_health(&app.router).await;
        app.request_log.flush().await;
        let after = app.app.aux_db().read_pool_acquisitions();
        assert_eq!(
            after,
            before + 1,
            "one flush must borrow exactly one App::aux_db connection"
        );
        assert_eq!(app.app.aux_db().read_pool_size(), 20);

        // The row is readable through the same pooled handle.
        let total = app
            .app
            .aux_db()
            .with_conn_result(|connection| LogStore::new(connection).total())
            .await
            .expect("aux read")
            .expect("log count");
        assert_eq!(total, 1);
    }

    /// `OnBootstrapClear`-style shutdown writes the pending tail before the
    /// writer stops.
    #[tokio::test]
    async fn shutdown_flushes_pending_entries() {
        let app = test_app_with_interval(Duration::from_secs(60)).await;
        for _ in 0..3 {
            get_health(&app.router).await;
        }
        assert_eq!(fetch_logs(&app).await["totalItems"], 0);

        app.request_log.shutdown().await;
        let logs = fetch_logs(&app).await;
        assert_eq!(logs["totalItems"], 3);
        assert!(
            logs["items"].as_array().unwrap().iter().all(|item| {
                item["message"] == "GET /api/health" && item["data"]["status"] == 200
            })
        );

        // Idempotent: the writer is already gone.
        app.request_log.shutdown().await;
        assert_eq!(fetch_logs(&app).await["totalItems"], 3);
    }

    /// Dropping every state clone (router included) closes both writer
    /// channels; the task must flush the tail before it exits.
    #[tokio::test]
    async fn dropping_the_state_flushes_pending_entries() {
        let app = test_app_with_interval(Duration::from_secs(60)).await;
        for _ in 0..2 {
            get_health(&app.router).await;
        }

        let TestApp {
            router,
            app,
            token: _,
            request_log,
        } = app;
        drop(router);
        drop(request_log);

        let path = app.config().data_dir.join("auxiliary.db");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let connection = Connection::open(&path).unwrap();
            connection.busy_timeout(Duration::from_secs(2)).unwrap();
            let total = LogStore::new(&connection).total().unwrap_or(0);
            if total == 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "dropping the state did not flush the pending rows (total {total})"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A `maxDays = 0` save purges the table; a batch queued before the save
    /// must be discarded instead of resurrecting rows (Go's `runLogsWrite`
    /// re-checks `Logs.MaxDays` at write time).
    #[tokio::test]
    async fn disabling_logs_before_the_timer_discards_the_pending_batch() {
        let app = test_app_with_interval(Duration::from_secs(60)).await;
        get_health(&app.router).await;
        assert_eq!(fetch_logs(&app).await["totalItems"], 0);

        assert_eq!(
            patch_settings(&app, r#"{"logs":{"maxDays":0}}"#).await,
            StatusCode::OK
        );

        app.request_log.flush().await;
        assert_eq!(fetch_logs(&app).await["totalItems"], 0);
    }

    /// `Logs.MaxDataSize` is applied when the batch is written, like Go's
    /// `Log.DBExport`, so a save that lowers the cap also truncates entries
    /// already waiting in the queue.
    #[tokio::test]
    async fn flush_applies_the_current_max_data_size_cap() {
        let app = test_app_with_interval(Duration::from_millis(50)).await;
        assert_eq!(
            patch_settings(&app, r#"{"logs":{"maxDataSize":96}}"#).await,
            StatusCode::OK
        );

        get_health(&app.router).await;
        let logs = wait_for_logs(&app, 2).await;
        let health = logs["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["message"] == "GET /api/health")
            .expect("health log row");
        assert_eq!(
            health["data"]["__pb_truncated__"], true,
            "expected truncated data, got {}",
            health["data"]
        );
    }

    /// Retention and `VACUUM` keep working against the auxiliary database
    /// while the batch writer holds its connection open.
    #[tokio::test]
    async fn retention_and_vacuum_after_a_batched_flush() {
        let app = test_app_with_interval(Duration::from_millis(50)).await;
        for _ in 0..3 {
            get_health(&app.router).await;
        }
        wait_for_logs(&app, 3).await;

        let connection = Connection::open(app.app.config().data_dir.join("auxiliary.db")).unwrap();
        connection.busy_timeout(Duration::from_secs(2)).unwrap();
        let store = LogStore::new(&connection);
        assert_eq!(store.total().unwrap(), 3);

        // `maxDays = 0` is PocketBase's "keep nothing" retention rule.
        assert_eq!(
            store.delete_older_than_days(0, chrono::Utc::now()).unwrap(),
            3
        );
        assert_eq!(store.total().unwrap(), 0);
        store.vacuum().expect("VACUUM after a batched flush");
    }

    // ---- SkipSuccessActivityLog -------------------------------------------

    async fn skip_ok(context: crate::server::RouteContext) -> crate::server::Response {
        context.skip_success_activity_log();
        crate::server::Response::text("ok")
    }

    async fn skip_fail(context: crate::server::RouteContext) -> crate::server::Response {
        context.skip_success_activity_log();
        crate::server::Response::error(ApiError::internal("skipped failure"))
    }

    #[tokio::test]
    async fn skip_success_activity_log_suppresses_only_successful_rows() {
        let app = test_app_with_routes(
            TEST_FLUSH_INTERVAL,
            |_| {},
            |table| {
                table.get("/custom/skip", skip_ok);
                table.get("/custom/skip-fail", skip_fail);
                table
                    .get("/custom/declarative-skip", || async { "ok" })
                    .skip_success_activity_log();
            },
        )
        .await;

        for path in ["/custom/skip", "/custom/declarative-skip"] {
            let response = app
                .router
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }

        // Give a hypothetical (incorrect) async logger time to flush.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fetch_logs(&app).await["totalItems"], 0);

        // Failures on a skipped route are still logged (PocketBase semantics).
        let response = app
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/custom/skip-fail")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let logs = wait_for_logs(&app, 1).await;
        assert_eq!(logs["totalItems"], 1);
        assert_eq!(logs["items"][0]["data"]["status"], 500);
        assert_eq!(logs["items"][0]["message"], "GET /custom/skip-fail");
    }
}
