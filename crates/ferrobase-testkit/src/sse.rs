//! Minimal HTTP/1.0 Server-Sent-Events client for `GET /api/realtime`.
//!
//! PocketBase's realtime API is an SSE stream: the connect response starts with
//! a `PB_CONNECT` frame that carries the client id, `POST /api/realtime` with
//! that id replaces the subscription list, and every broadcast is one more
//! `id:/event:/data:` frame. Building that by hand needs a socket, a header
//! reader and (because axum answers HTTP/1.1 in-process) a chunked-transfer
//! decoder; [`SseClient`] packages it.
//!
//! [`SseClient::connect`] consumes the handshake and the `PB_CONNECT` frame, so
//! [`SseClient::next_event`] only ever returns broadcast frames. The raw connect
//! frame stays available through [`SseClient::connect_event`] for tests that pin
//! its exact bytes.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use http::{HeaderMap, Method};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::Reply;
use crate::TestServer;
use crate::auth;
use crate::client::request;
use crate::error::{FixtureError, FixtureResult};

/// Default wait for the next frame ([`SseClient::next_event_or_default`]).
pub const DEFAULT_EVENT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long [`SseClient::connect`] waits for the handshake and `PB_CONNECT`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// One decoded SSE message.
#[derive(Clone, Debug, Default)]
pub struct SseEvent {
    /// The complete frame text, including the terminating blank line.
    pub raw: String,
    /// The `id:` field (PocketBase sets the client id).
    pub id: Option<String>,
    /// The `event:` field (the realtime topic, or `PB_CONNECT`).
    pub event: Option<String>,
    /// The joined `data:` field(s).
    pub data: Option<String>,
}

impl SseEvent {
    /// Parses one raw `\n\n`-terminated frame.
    #[must_use]
    pub fn parse(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let mut event = Self {
            raw: raw.clone(),
            ..Self::default()
        };
        let mut data_lines: Vec<&str> = Vec::new();
        for line in raw.lines() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let Some((field, value)) = line.split_once(':') else {
                continue;
            };
            // SSE allows one optional space after the colon.
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "id" => event.id = Some(value.to_owned()),
                "event" => event.event = Some(value.to_owned()),
                "data" => data_lines.push(value),
                _ => {}
            }
        }
        if !data_lines.is_empty() {
            event.data = Some(data_lines.join("\n"));
        }
        event
    }

    /// The `event:` name, or `""`.
    #[must_use]
    pub fn event_name(&self) -> &str {
        self.event.as_deref().unwrap_or_default()
    }

    /// The `data:` payload, or `""`.
    #[must_use]
    pub fn data(&self) -> &str {
        self.data.as_deref().unwrap_or_default()
    }

    /// Parses the `data:` payload as JSON.
    ///
    /// # Panics
    ///
    /// Panics with the frame text when the payload is not JSON.
    #[must_use]
    pub fn json(&self) -> Value {
        serde_json::from_str(self.data())
            .unwrap_or_else(|error| panic!("SSE data is not JSON ({error}): {:?}", self.raw))
    }
}

/// An open `GET /api/realtime` SSE connection.
///
/// The socket stays open until [`SseClient::close`] (or `Drop`), which is how
/// the disconnect scenarios unregister the client.
#[derive(Debug)]
pub struct SseClient {
    stream: TcpStream,
    base_url: String,
    head: String,
    /// Undecoded chunked-transfer bytes (empty for a close-delimited body).
    raw: Vec<u8>,
    /// Decoded body bytes not yet returned as a frame.
    decoded: Vec<u8>,
    chunked: bool,
    eof: bool,
    client_id: String,
    connect_event: SseEvent,
}

impl SseClient {
    /// Opens the SSE stream of `server` and consumes the `PB_CONNECT` frame.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError::Io`] when the socket or a read fails, or
    /// [`FixtureError::Stream`] when the response is not an SSE stream.
    pub async fn connect(server: &TestServer) -> FixtureResult<Self> {
        Self::connect_addr(server.addr(), server.base_url()).await
    }

    /// Opens the SSE stream at `addr`, posting subscriptions to `base_url`.
    ///
    /// Use this when the server is not a [`TestServer`] (for example an
    /// externally started process).
    ///
    /// # Errors
    ///
    /// Same conditions as [`SseClient::connect`].
    pub async fn connect_addr(
        addr: SocketAddr,
        base_url: impl Into<String>,
    ) -> FixtureResult<Self> {
        let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
        let mut stream = TcpStream::connect(addr).await?;
        let request = format!(
            "GET /api/realtime HTTP/1.0\r\nHost: {addr}\r\nAccept: text/event-stream\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;

        let mut raw = Vec::new();
        let head_end = loop {
            let mut chunk = [0_u8; 4096];
            let read = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
                .await
                .map_err(|_| {
                    FixtureError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "read the SSE response head",
                    ))
                })??;
            if read == 0 {
                return Err(FixtureError::Stream {
                    status: 0,
                    detail: "the server closed the connection before the response head".to_owned(),
                });
            }
            let scanned_from = raw.len().saturating_sub(3);
            raw.extend_from_slice(&chunk[..read]);
            if let Some(index) = find_subslice(&raw[scanned_from..], b"\r\n\r\n") {
                break scanned_from + index + 4;
            }
        };

        let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
        let body = raw.split_off(head_end);
        let status = status_from(&head);
        if status != 200 || !is_event_stream(&head) {
            return Err(FixtureError::Stream {
                status,
                detail: head,
            });
        }
        let chunked = head
            .to_ascii_lowercase()
            .lines()
            .any(|line| line.starts_with("transfer-encoding:") && line.contains("chunked"));

        let mut client = Self {
            stream,
            base_url: base_url.into(),
            head,
            raw: Vec::new(),
            decoded: Vec::new(),
            chunked,
            eof: false,
            client_id: String::new(),
            connect_event: SseEvent::default(),
        };
        if chunked {
            client.raw = body;
            client.decode_available();
        } else {
            client.decoded = body;
        }

        let connect_event =
            client
                .next_event(HANDSHAKE_TIMEOUT)
                .await
                .ok_or_else(|| FixtureError::Stream {
                    status,
                    detail: "the stream closed before the PB_CONNECT frame".to_owned(),
                })?;
        let client_id = connect_event
            .data
            .as_deref()
            .and_then(|data| serde_json::from_str::<Value>(data).ok())
            .and_then(|payload| {
                payload
                    .get("clientId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .ok_or_else(|| FixtureError::Missing {
                what: "PB_CONNECT clientId",
                body: connect_event.raw.clone(),
            })?;
        client.client_id = client_id;
        client.connect_event = connect_event;
        Ok(client)
    }

    /// The client id from the `PB_CONNECT` frame.
    #[must_use]
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// HTTP status of the connect response.
    #[must_use]
    pub fn status(&self) -> u16 {
        status_from(&self.head)
    }

    /// First value of a connect response header, matched case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then_some(value.trim())
        })
    }

    /// The raw `PB_CONNECT` frame consumed by [`SseClient::connect`].
    #[must_use]
    pub fn connect_event(&self) -> &SseEvent {
        &self.connect_event
    }

    /// Submits `POST /api/realtime` with `topics` for this client.
    ///
    /// The response is returned unchecked (PocketBase answers `204`), so a test
    /// can assert the envelope when it expects a rejected subscribe.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError::Http`] only for transport-level failures; an
    /// HTTP error status is a normal [`Reply`].
    pub async fn subscribe(&self, topics: &[&str]) -> FixtureResult<Reply> {
        self.subscribe_with_token(topics, None).await
    }

    /// [`SseClient::subscribe`] with an auth token for the subscription's
    /// collection rules.
    ///
    /// # Errors
    ///
    /// Same conditions as [`SseClient::subscribe`].
    pub async fn subscribe_with_token(
        &self,
        topics: &[&str],
        token: Option<&str>,
    ) -> FixtureResult<Reply> {
        let mut headers = HeaderMap::new();
        if let Some(token) = token {
            headers = auth::auth_headers(token)?;
        }
        Ok(request(
            &self.base_url,
            Method::POST,
            "/api/realtime",
            Some(json!({
                "clientId": self.client_id,
                "subscriptions": topics,
            })),
            headers,
        )
        .await)
    }

    /// Reads the next broadcast frame, or `None` on timeout/EOF.
    ///
    /// The `PB_CONNECT` frame was already consumed by `connect`, so the first
    /// call returns the first broadcast after a subscribe.
    pub async fn next_event(&mut self, timeout: Duration) -> Option<SseEvent> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(frame) = self.take_frame() {
                return Some(SseEvent::parse(frame));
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

    /// [`SseClient::next_event`] with [`DEFAULT_EVENT_TIMEOUT`].
    pub async fn next_event_or_default(&mut self) -> Option<SseEvent> {
        self.next_event(DEFAULT_EVENT_TIMEOUT).await
    }

    /// Waits for the next frame and fails the test when the timeout elapses.
    ///
    /// # Panics
    ///
    /// Panics with the timeout when no frame arrives.
    pub async fn expect_event(&mut self, timeout: Duration) -> SseEvent {
        self.next_event(timeout)
            .await
            .unwrap_or_else(|| panic!("no SSE frame within {timeout:?}"))
    }

    /// Closes the client side of the stream (the server unregisters the client).
    pub async fn close(mut self) {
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

/// Parses the status code of an HTTP response head.
fn status_from(head: &str) -> u16 {
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

/// Whether the response head declares a `text/event-stream` content type.
fn is_event_stream(head: &str) -> bool {
    head.lines().any(|line| {
        let Some((key, value)) = line.split_once(':') else {
            return false;
        };
        key.trim().eq_ignore_ascii_case("content-type")
            && value
                .trim()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
    })
}

/// Position of `needle` in `haystack`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_broadcast_frame() {
        let event = SseEvent::parse(
            "id:client1\nevent:posts/*\ndata:{\"action\":\"create\"}\n\n".to_owned(),
        );
        assert_eq!(event.id.as_deref(), Some("client1"));
        assert_eq!(event.event_name(), "posts/*");
        assert_eq!(event.json()["action"], json!("create"));
    }

    #[test]
    fn parses_crlf_frames_and_multiple_data_lines() {
        let event = SseEvent::parse("event: x\r\ndata: a\r\ndata: b\r\n\r\n".to_owned());
        assert_eq!(event.event_name(), "x");
        assert_eq!(event.data(), "a\nb");
    }

    #[test]
    fn status_and_content_type_are_read_case_insensitively() {
        let head = "HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        assert_eq!(status_from(head), 200);
        assert!(is_event_stream(head));
        assert!(!is_event_stream(
            "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n"
        ));
    }
}
