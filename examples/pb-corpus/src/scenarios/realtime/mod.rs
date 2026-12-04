//! realtime scenarios: the `OnRealtime*` hook family.
//!
//! PocketBase's realtime API is a Server-Sent-Events stream: `GET
//! /api/realtime` registers a client and writes `PB_CONNECT`, `POST
//! /api/realtime` replaces its subscriptions, and every broadcast is one SSE
//! frame per matching subscription. Ferrobase serves the same endpoints from
//! `ferrobase-api`, so the scenarios drive the real router on a loopback socket
//! ([`ferrobase_testkit::TestServer`]) and assert the wire bytes, not just hook
//! calls.
//!
//! # Helpers
//!
//! [`SseConnection`] is a minimal HTTP/1.0 SSE client: it sends `GET
//! /api/realtime`, keeps the socket open, and returns one complete `\n\n`
//! terminated frame at a time (decoding hyper's chunked transfer encoding when
//! present). [`post_subscribe`] submits `POST /api/realtime` through the same
//! loopback server, and [`register_user`]/[`login_token`] seed a `users` record
//! the auth scenarios can subscribe with.
//!
//! # Documented differences
//!
//! * `RealtimeConnectEvent` exposes `client_id`/`subscriptions`/`request`, not
//!   PocketBase's `IdleTimeout`/`MaxTimeout`: the timers live in
//!   `ferrobase_realtime::ClientSession` (5 min / 30 min).
//! * `RealtimeSubscribeEvent` does not carry the request's auth identity, so
//!   there is no `e.HasSuperuserAuth()` equivalent on the event; the scenarios
//!   that need a gate record the difference instead of inventing the slot.
//! * Ferrobase has no realtime *disconnect* hook (PocketBase has none either);
//!   the client id plus `App::realtime_broker()` are the compensation surface.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::boot_with_app;
use ferrobase_schema::{Collection, Field};
use ferrobase_testkit::{Reply, TestApp, TestServer};
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[path = "rte-001.rs"]
pub mod rte_001;
#[path = "rte-002.rs"]
pub mod rte_002;
#[path = "rte-003.rs"]
pub mod rte_003;
#[path = "rte-004.rs"]
pub mod rte_004;
#[path = "rte-005.rs"]
pub mod rte_005;
#[path = "rte-006.rs"]
pub mod rte_006;
#[path = "spec_realtime_001.rs"]
pub mod spec_realtime_001;
#[path = "spec_realtime_002.rs"]
pub mod spec_realtime_002;
#[path = "spec_realtime_003.rs"]
pub mod spec_realtime_003;
#[path = "spec_realtime_004.rs"]
pub mod spec_realtime_004;
#[path = "spec_realtime_005.rs"]
pub mod spec_realtime_005;
#[path = "spec_realtime_006.rs"]
pub mod spec_realtime_006;
#[path = "spec_realtime_007.rs"]
pub mod spec_realtime_007;
#[path = "spec_realtime_008.rs"]
pub mod spec_realtime_008;
#[path = "spec_realtime_009.rs"]
pub mod spec_realtime_009;
#[path = "spec_realtime_010.rs"]
pub mod spec_realtime_010;
#[path = "spec_realtime_011.rs"]
pub mod spec_realtime_011;

/// How long a scenario waits for one SSE frame or a registry change.
pub(super) const WAIT: Duration = Duration::from_secs(2);

/// Starts the real router on an ephemeral loopback port.
pub(super) async fn start_server(app: &TestApp) -> TestServer {
    TestServer::start(app)
        .await
        .expect("start the pb-corpus realtime test server")
}

/// Opens the SSE connection of `server` and returns the live frame reader.
pub(super) async fn start_sse(server: &TestServer) -> SseConnection {
    SseConnection::open(server.addr()).await
}

/// Extracts the `clientId` of a `PB_CONNECT` frame.
pub(super) fn connect_client_id(frame: &str) -> String {
    frame_data(frame)["clientId"]
        .as_str()
        .expect("the PB_CONNECT frame carries the client id")
        .to_owned()
}

/// Parses the `data:` line of an SSE frame as JSON.
pub(super) fn frame_data(frame: &str) -> serde_json::Value {
    frame
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .and_then(|data| serde_json::from_str(data).ok())
        .unwrap_or_else(|| panic!("the SSE frame carries a JSON data line: {frame:?}"))
}

/// Creates a base collection with `configure` applied before it is saved.
///
/// [`crate::create_base`] is the "every rule is public" shortcut. The spec
/// scenarios need `listRule` and `viewRule` to differ (wildcard vs record
/// topics) and one collection to be auth-gated, so this helper keeps the
/// collection visible until the caller has set the rule slots.
pub(super) async fn create_with_rules(
    app: &TestApp,
    name: &str,
    fields: Vec<Field>,
    configure: impl FnOnce(&mut Collection),
) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    for field in fields {
        collection.add_field(field);
    }
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    configure(&mut collection);
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the realtime scenario collection");
    app.app()
        .collection(name)
        .expect("the saved collection is cached")
}

/// Sends one request through the router with an optional raw auth token.
pub(super) async fn request_with_token(
    app: &TestApp,
    method: Method,
    path: &str,
    body: Option<serde_json::Value>,
    token: Option<&str>,
) -> Reply {
    let mut headers = HeaderMap::new();
    if let Some(token) = token {
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(token).expect("auth token is a valid header value"),
        );
    }
    app.oneshot(method, path, body, headers).await
}

/// One open `GET /api/realtime` response.
///
/// The socket stays open after the head is read, so the caller can pull frames
/// while the broker broadcasts. `Drop` (or [`SseConnection::close`]) closes it,
/// which is how the disconnect scenarios unregister the client.
pub(super) struct SseConnection {
    stream: TcpStream,
    head: String,
    /// Undecoded chunked-transfer bytes (empty for a close-delimited body).
    raw: Vec<u8>,
    /// Decoded body bytes not yet returned as a frame.
    decoded: Vec<u8>,
    chunked: bool,
    eof: bool,
}

impl SseConnection {
    /// Sends `GET /api/realtime` and reads the response head.
    pub(super) async fn open(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect(addr)
            .await
            .expect("connect the pb-corpus realtime test server");
        let request = format!(
            "GET /api/realtime HTTP/1.0\r\nHost: {addr}\r\nAccept: text/event-stream\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("send the realtime connect request");

        let mut raw = Vec::new();
        let head_end = loop {
            let mut chunk = [0_u8; 4096];
            let read = stream
                .read(&mut chunk)
                .await
                .expect("read the realtime response head");
            assert!(
                read > 0,
                "the server closed the connection before the response head"
            );
            let scanned_from = raw.len().saturating_sub(3);
            raw.extend_from_slice(&chunk[..read]);
            if let Some(index) = find_subslice(&raw[scanned_from..], b"\r\n\r\n") {
                break scanned_from + index + 4;
            }
        };

        let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
        let body = raw.split_off(head_end);
        let lower = head.to_ascii_lowercase();
        let chunked = lower
            .lines()
            .any(|line| line.starts_with("transfer-encoding:") && line.contains("chunked"));

        let mut connection = Self {
            stream,
            head,
            raw: Vec::new(),
            decoded: Vec::new(),
            chunked,
            eof: false,
        };
        if chunked {
            connection.raw = body;
            connection.decode_available();
        } else {
            connection.decoded = body;
        }
        connection
    }

    /// HTTP status of the connect response.
    pub(super) fn status(&self) -> u16 {
        self.head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .expect("the response head starts with an HTTP status line")
    }

    /// First value of a response header, matched case-insensitively.
    ///
    /// The connect scenario asserts the three headers `realtimeConnect` writes
    /// (`Content-Type`, `Cache-Control`, `X-Accel-Buffering`); the SSE body
    /// reader otherwise only exposes the status line.
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then_some(value.trim())
        })
    }

    /// Reads the next complete SSE frame, failing on timeout/EOF.
    pub(super) async fn next_frame(&mut self) -> String {
        self.next_frame_within(WAIT)
            .await
            .expect("an SSE frame before the timeout")
    }

    /// Reads the next complete SSE frame, or `None` on timeout/EOF.
    pub(super) async fn next_frame_within(&mut self, wait: Duration) -> Option<String> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(frame) = self.take_frame() {
                return Some(frame);
            }
            if self.eof {
                return None;
            }
            let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
            let mut chunk = [0_u8; 4096];
            match tokio::time::timeout(remaining, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) => {
                    self.eof = true;
                    return None;
                }
                Ok(Ok(read)) => {
                    if self.chunked {
                        self.raw.extend_from_slice(&chunk[..read]);
                        self.decode_available();
                    } else {
                        self.decoded.extend_from_slice(&chunk[..read]);
                    }
                }
                Ok(Err(error)) => panic!("read a realtime frame: {error}"),
                Err(_) => return None,
            }
        }
    }

    /// Closes the client side of the stream (the server unregisters the client).
    pub(super) async fn close(mut self) {
        let _ = self.stream.shutdown().await;
    }

    /// Removes one `\n\n`-terminated frame from the decoded buffer.
    fn take_frame(&mut self) -> Option<String> {
        let end = find_subslice(&self.decoded, b"\n\n")? + 2;
        let frame: Vec<u8> = self.decoded.drain(..end).collect();
        Some(String::from_utf8_lossy(&frame).into_owned())
    }

    /// Decodes every complete chunk in `raw` into `decoded`.
    fn decode_available(&mut self) {
        loop {
            let Some(line_end) = find_subslice(&self.raw, b"\r\n") else {
                return;
            };
            let size_text = String::from_utf8_lossy(&self.raw[..line_end]).into_owned();
            let Ok(size) = usize::from_str_radix(size_text.trim(), 16) else {
                return;
            };
            let body_start = line_end + 2;
            if self.raw.len() < body_start + size + 2 {
                return;
            }
            self.decoded
                .extend_from_slice(&self.raw[body_start..body_start + size]);
            self.raw.drain(..body_start + size + 2);
            if size == 0 {
                self.eof = true;
                return;
            }
        }
    }
}

/// Submits PocketBase's `POST /api/realtime` subscription form.
pub(super) async fn post_subscribe(
    server: &TestServer,
    client_id: &str,
    subscriptions: &[&str],
    token: Option<&str>,
) -> Reply {
    let mut headers = HeaderMap::new();
    if let Some(token) = token {
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(token).expect("auth token is a valid header value"),
        );
    }
    server
        .request(
            Method::POST,
            "/api/realtime",
            Some(json!({
                "clientId": client_id,
                "subscriptions": subscriptions,
            })),
            headers,
        )
        .await
}

/// Registers a `users` record through the real signup endpoint and returns its
/// id.
pub(super) async fn register_user(app: &TestApp, email: &str) -> String {
    let reply = crate::post_json(
        app,
        "/api/collections/users/records",
        json!({
            "email": email,
            "password": "corpus-secret-123",
            "passwordConfirm": "corpus-secret-123",
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "signup response: {}", reply.text());
    reply.json()["id"]
        .as_str()
        .expect("signup response carries the record id")
        .to_owned()
}

/// Logs a `users` record in and returns its auth token.
pub(super) async fn login_token(app: &TestApp, email: &str) -> String {
    let reply = crate::post_json(
        app,
        "/api/collections/users/auth-with-password",
        json!({ "identity": email, "password": "corpus-secret-123" }),
    )
    .await;
    assert_eq!(reply.status, 200, "login response: {}", reply.text());
    reply.json()["token"]
        .as_str()
        .expect("login response carries the token")
        .to_owned()
}

/// Polls `condition` until it is true or [`WAIT`] elapses.
pub(super) async fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the realtime registry did not reach the expected state within {WAIT:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Position of `needle` in `haystack`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
