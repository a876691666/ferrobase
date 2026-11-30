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
//! # Non-blocking writes
//!
//! Requests never touch SQLite: each log is pushed onto a bounded
//! [`tokio::sync::mpsc`] channel and a single background writer task drains it,
//! batches entries and inserts them via [`LogStore`]. When the channel is full
//! the entry is dropped, matching PocketBase's fire-and-forget logger. The
//! auxiliary database is opened lazily on the first write, and open/write
//! errors are only reported through `tracing` (never re-entering the HTTP
//! logger).

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use ferrobase_core::App;
use ferrobase_core::settings::TrustedProxyConfig;
use ferrobase_jobs::logs::{LogEntry, LogLevel, LogStore};
use rusqlite::Connection;
use tokio::sync::mpsc;

use crate::error::ErrorLogData;

/// Maximum number of queued entries before new logs are dropped.
pub const LOG_QUEUE_CAPACITY: usize = 1024;

/// Maximum number of entries written in one background batch.
const WRITE_BATCH_SIZE: usize = 200;

/// How long the writer waits for a concurrently locked auxiliary database.
const AUXILIARY_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// PocketBase caps the stored `url` at 3000 bytes (`apis/middlewares.go`).
const MAX_URL_LEN: usize = 3000;
/// PocketBase uppercases and caps the stored `method` at 50 bytes.
const MAX_METHOD_LEN: usize = 50;
/// PocketBase caps `referer` at 2000 bytes.
const MAX_REFERER_LEN: usize = 2000;
/// PocketBase caps `userAgent` at 2000 bytes.
const MAX_USER_AGENT_LEN: usize = 2000;

/// One queued row plus the `Settings.Logs.MaxDataSize` snapshot in effect when
/// the request completed.
#[derive(Debug)]
struct PendingLog {
    entry: LogEntry,
    max_data_size: i64,
}

/// Shared state for the request logging middleware.
///
/// Create it once per router with [`RequestLogState::start`] and install it
/// with [`axum::middleware::from_fn_with_state`].
#[derive(Clone)]
pub struct RequestLogState {
    app: Arc<App>,
    sender: mpsc::Sender<PendingLog>,
}

impl RequestLogState {
    /// Starts the background writer and returns the middleware state.
    ///
    /// The writer task is started eagerly but opens `auxiliary.db` lazily on
    /// the first entry. Outside a tokio runtime the queue has no consumer, so
    /// every entry is dropped (request handling itself never fails).
    #[must_use]
    pub fn start(app: Arc<App>) -> Self {
        let (sender, receiver) = mpsc::channel(LOG_QUEUE_CAPACITY);
        let data_dir = app.config().data_dir.clone();

        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(writer_loop(receiver, data_dir));
            }
            Err(_) => {
                tracing::warn!(
                    "request logging disabled: no tokio runtime available to start the writer"
                );
                drop(receiver);
            }
        }

        Self { app, sender }
    }
}

/// Logs one completed request, mirroring PocketBase's `activityLogger`.
pub async fn middleware(
    State(state): State<RequestLogState>,
    request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    // Capture the request-derived data before the handler consumes it. The
    // settings-dependent fields (`MaxDays`, `MinLevel`, `LogIP`, `LogAuthId`,
    // `TrustedProxy`, data-size cap) are resolved *after* the handler runs.
    let meta = RequestMeta::capture(&request);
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
    if ok_state && should_skip_success(&meta) {
        return response;
    }

    let level = if ok_state {
        LogLevel::Info
    } else {
        LogLevel::Error
    };
    if i64::from(level.as_i32()) < settings.logs.min_level {
        return response;
    }

    let entry = meta.into_entry(status, elapsed, level, log_error, &settings);
    let queued = PendingLog {
        entry,
        max_data_size: settings.logs.max_data_size,
    };
    if enqueue(&state.sender, queued) {
        tracing::trace!(status = status.as_u16(), "request log queued");
    }

    response
}

/// Tries to queue one entry, returning `false` when it was dropped.
///
/// A full (or closed) channel never blocks the request; PocketBase's own batch
/// logger is likewise fire-and-forget.
fn enqueue(sender: &mpsc::Sender<PendingLog>, log: PendingLog) -> bool {
    match sender.try_send(log) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::debug!("request log dropped: queue is full");
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Drains the queue and persists batches to `auxiliary.db`.
async fn writer_loop(mut receiver: mpsc::Receiver<PendingLog>, data_dir: PathBuf) {
    let mut connection: Option<Connection> = None;

    while let Some(first) = receiver.recv().await {
        let mut batch = vec![first];
        while batch.len() < WRITE_BATCH_SIZE {
            match receiver.try_recv() {
                Ok(log) => batch.push(log),
                Err(_) => break,
            }
        }

        let max_data_size = batch[0].max_data_size;
        let entries: Vec<LogEntry> = batch.into_iter().map(|pending| pending.entry).collect();

        if connection.is_none() {
            match open_auxiliary(&data_dir) {
                Ok(opened) => connection = Some(opened),
                Err(error) => {
                    // Never re-enter the HTTP request logger from here.
                    tracing::warn!(%error, "request logging: failed to open auxiliary database");
                    continue;
                }
            }
        }

        let conn = connection.take().expect("connection was just checked");
        let written = tokio::task::spawn_blocking(move || {
            let result = LogStore::new(&conn)
                .with_max_data_size(max_data_size)
                .insert_batch(&entries);
            (conn, result)
        })
        .await;

        match written {
            Ok((conn, Ok(_))) => connection = Some(conn),
            Ok((conn, Err(error))) => {
                tracing::warn!(%error, "request logging: failed to write logs");
                connection = Some(conn);
            }
            Err(error) => {
                tracing::warn!(%error, "request logging: writer task failed");
            }
        }
    }
}

/// Opens (and migrates) the auxiliary database used by `_logs`.
fn open_auxiliary(data_dir: &Path) -> ferrobase_jobs::Result<Connection> {
    let connection = Connection::open(data_dir.join("auxiliary.db"))?;
    connection.busy_timeout(AUXILIARY_BUSY_TIMEOUT)?;
    LogStore::new(&connection).ensure_schema()?;
    Ok(connection)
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
    use axum::body::Body;
    use axum::http::{Method, Request as HttpRequest, header};
    use http_body_util::BodyExt;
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

        let settings = |proxy: TrustedProxyConfig| {
            let mut settings = ferrobase_core::Settings::default();
            settings.trusted_proxy = proxy;
            settings.logs.log_ip = true;
            settings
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
        let log = || PendingLog {
            entry: LogEntry::new(LogLevel::Info, "queued"),
            max_data_size: 0,
        };

        assert!(enqueue(&sender, log()));
        assert!(!enqueue(&sender, log()), "full queue must drop, not block");
    }

    // ---- integration: a real request becomes a readable `/api/logs` row ----

    struct TestApp {
        router: axum::Router,
        app: Arc<App>,
        token: String,
    }

    async fn test_app() -> TestApp {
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
        let router = crate::router(Arc::clone(&app));
        TestApp { router, app, token }
    }

    async fn fetch_logs(app: &TestApp) -> Value {
        let response = app
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/logs")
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
}
