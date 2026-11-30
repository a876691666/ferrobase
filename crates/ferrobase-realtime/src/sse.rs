//! `axum` integration: an SSE body stream that owns a realtime client.
//!
//! Enabled by the default `axum` feature. The adapter is deliberately thin: it
//! does not know about HTTP routing, auth or access rules, it only
//!
//! 1. registers the client in the [`Broker`] (when created with
//!    [`RealtimeSse::new`] / [`RealtimeSse::connect`]);
//! 2. takes ownership of the client's message receiver;
//! 3. yields one SSE frame per message (see [`crate::message::Message`]);
//! 4. enforces the [`ClientSession`] idle/max-lifetime timers (ending the stream
//!    when one fires);
//! 5. unregisters and discards the client when the stream is dropped.
//!
//! # Contract
//!
//! - The stream ends (`None`) when the session expires, the client is discarded
//!   (for example by [`crate::broker::SlowClientPolicy::Disconnect`]), or the
//!   receiver is closed.
//! - Dropping the stream (including dropping the [`axum::body::Body`] built by
//!   [`RealtimeSse::into_body`]) removes the client from the broker.
//! - Frames are byte-for-byte compatible with PocketBase's
//!   `Message.WriteSSE` (see [`crate::message`]).
//! - A frame counts as delivered when it is dequeued, which is when the idle
//!   timer is reset. Go resets the timer after `WriteSSE` + `Flush`; an HTTP
//!   body adapter cannot observe the socket write, so the dequeue point is the
//!   closest transport-independent equivalent.
//! - Response headers used by `realtimeConnect` are available from
//!   [`sse_response_headers`].
//!
//! # Example
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use axum::response::Response;
//! # use ferrobase_realtime::{Broker, Client, RealtimeSse, sse_response_headers};
//! fn connect(broker: Arc<Broker>, client: Arc<Client>) -> Response {
//!     let stream = RealtimeSse::connect(broker, client).expect("fresh client");
//!     let mut response = Response::new(stream.into_body());
//!     *response.headers_mut() = sse_response_headers();
//!     response
//! }
//! ```

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderName};
use axum::http::{HeaderMap, HeaderValue};
use bytes::Bytes;
use futures_core::Stream;
use tokio::sync::mpsc;
use tokio::time::{Instant, Sleep, sleep_until};

use crate::broker::Broker;
use crate::client::Client;
use crate::error::SseError;
use crate::message::Message;
use crate::session::ClientSession;

/// Response headers set by `realtimeConnect` before streaming.
///
/// `Content-Type: text/event-stream`, `Cache-Control: no-store` and
/// `X-Accel-Buffering: no` (the last one disables nginx proxy buffering, see the
/// comment in `apis/realtime.go`).
pub fn sse_response_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    headers
}

/// SSE stream for one realtime client.
///
/// See the [module docs](self) for the adapter contract.
pub struct RealtimeSse {
    broker: Arc<Broker>,
    client: Arc<Client>,
    receiver: mpsc::Receiver<Message>,
    session: ClientSession,
    sleep: Pin<Box<Sleep>>,
    done: bool,
}

impl RealtimeSse {
    /// Registers `client` and starts streaming its messages.
    ///
    /// The caller is expected to subscribe the client and (optionally) send
    /// application-specific messages after this call. Use
    /// [`RealtimeSse::connect`] to also emit the `PB_CONNECT` frame.
    ///
    /// Returns [`SseError::ReceiverAlreadyTaken`] when the client is already
    /// owned by another connection.
    pub fn new(broker: Arc<Broker>, client: Arc<Client>) -> Result<Self, SseError> {
        let receiver = client
            .take_receiver()
            .ok_or_else(|| SseError::ReceiverAlreadyTaken {
                client_id: client.id().to_owned(),
            })?;

        broker.register(Arc::clone(&client));

        let session = ClientSession::defaults();
        let deadline = session.next_deadline();

        Ok(Self {
            broker,
            client,
            receiver,
            session,
            sleep: Box::pin(sleep_until(deadline)),
            done: false,
        })
    }

    /// Registers `client`, enqueues the `PB_CONNECT` frame and starts streaming.
    ///
    /// This is the exact order used by `realtimeConnect`: register, send
    /// `PB_CONNECT`, then enter the delivery loop.
    pub fn connect(broker: Arc<Broker>, client: Arc<Client>) -> Result<Self, SseError> {
        let stream = Self::new(broker, client)?;
        let client_id = stream.client.id().to_owned();

        stream
            .client
            .send(Message::pb_connect(&client_id))
            .map_err(|source| SseError::ConnectMessage { client_id, source })?;

        Ok(stream)
    }

    /// Replaces the session timers.
    ///
    /// Must be called before the stream is polled; it resets the sleep deadline
    /// from the new session's [`ClientSession::next_deadline`].
    pub fn with_session(mut self, session: ClientSession) -> Self {
        let deadline = session.next_deadline();
        self.session = session;
        self.sleep.as_mut().reset(deadline);
        self
    }

    /// The session driving the idle/max-lifetime timers.
    pub fn session(&self) -> &ClientSession {
        &self.session
    }

    /// The client owned by this stream.
    pub fn client(&self) -> &Arc<Client> {
        &self.client
    }

    /// Converts the adapter into an [`axum::body::Body`].
    ///
    /// Dropping the body unregisters and discards the client.
    pub fn into_body(self) -> Body {
        Body::from_stream(self)
    }

    fn finish(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        self.broker.unregister(self.client.id());
    }
}

impl Stream for RealtimeSse {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        if this.done {
            return Poll::Ready(None);
        }

        // Expired sessions end before draining any buffered frame, matching
        // Go's timer-driven `cancelRequest()`.
        if this.session.expire_now(Instant::now()).is_some() {
            this.finish();
            return Poll::Ready(None);
        }

        // A disconnected client (slow-client policy, explicit unregister, ...)
        // ends the stream immediately.
        if this.client.is_discarded() {
            this.finish();
            return Poll::Ready(None);
        }

        let mut incoming = None;
        let mut channel_closed = false;

        match this.receiver.poll_recv(context) {
            Poll::Ready(Some(message)) => incoming = Some(message),
            Poll::Ready(None) => channel_closed = true,
            Poll::Pending => {}
        }

        if let Some(message) = incoming {
            this.session.touch();
            let deadline = this.session.next_deadline();
            this.sleep.as_mut().reset(deadline);
            return Poll::Ready(Some(Ok(message.to_sse_bytes(this.client.id()))));
        }

        if channel_closed {
            this.finish();
            return Poll::Ready(None);
        }

        match this.sleep.as_mut().poll(context) {
            Poll::Ready(()) => {
                let _ = this.session.expire_now(Instant::now());
                this.finish();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl std::fmt::Debug for RealtimeSse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RealtimeSse")
            .field("client_id", &self.client.id())
            .field("session", &self.session.state())
            .field("done", &self.done)
            .finish()
    }
}

impl Drop for RealtimeSse {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_core::Stream;
    use http_body_util::BodyExt;
    use tokio::time::advance;

    use super::*;
    use crate::broker::SlowClientPolicy;
    use crate::message::PB_CONNECT;
    use crate::session::DEFAULT_IDLE_TIMEOUT;

    async fn next_frame(stream: &mut RealtimeSse) -> Option<Bytes> {
        std::future::poll_fn(|context| Pin::new(&mut *stream).poll_next(context))
            .await
            .map(|item| item.expect("infallible item"))
    }

    fn frame_text(frame: &Bytes) -> String {
        String::from_utf8(frame.to_vec()).expect("utf8 frame")
    }

    #[tokio::test(start_paused = true)]
    async fn connect_emits_pb_connect_and_registers() {
        let broker = Arc::new(Broker::new());
        let client = Client::new().shared();

        let mut stream =
            RealtimeSse::connect(Arc::clone(&broker), Arc::clone(&client)).expect("stream");

        assert_eq!(broker.total_clients(), 1);
        assert!(!client.is_discarded());

        let frame = next_frame(&mut stream).await.expect("pb_connect frame");
        let expected = format!(
            "id:{id}\nevent:{PB_CONNECT}\ndata:{{\"clientId\":\"{id}\"}}\n\n",
            id = client.id()
        );
        assert_eq!(frame_text(&frame), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn streams_broadcast_frames_in_order() {
        let broker = Arc::new(Broker::new());
        let client = Client::new().shared();
        client.subscribe(["users/rec1"]);

        let mut stream =
            RealtimeSse::new(Arc::clone(&broker), Arc::clone(&client)).expect("stream");

        broker
            .broadcast("users/rec1?", "one", SlowClientPolicy::Drop)
            .await;
        broker
            .broadcast("users/rec1?", "two", SlowClientPolicy::Drop)
            .await;

        let first = next_frame(&mut stream).await.expect("first frame");
        assert_eq!(
            frame_text(&first),
            format!("id:{}\nevent:users/rec1\ndata:one\n\n", client.id())
        );

        let second = next_frame(&mut stream).await.expect("second frame");
        assert_eq!(
            frame_text(&second),
            format!("id:{}\nevent:users/rec1\ndata:two\n\n", client.id())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn idle_timeout_ends_stream_and_unregisters() {
        let broker = Arc::new(Broker::new());
        let client = Client::new().shared();
        let mut stream =
            RealtimeSse::new(Arc::clone(&broker), Arc::clone(&client)).expect("stream");

        advance(DEFAULT_IDLE_TIMEOUT + Duration::from_secs(1)).await;

        assert!(next_frame(&mut stream).await.is_none());
        assert!(client.is_discarded());
        assert_eq!(broker.total_clients(), 0);
        // The stream stays finished.
        assert!(next_frame(&mut stream).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn max_lifetime_ends_stream_even_when_active() {
        let broker = Arc::new(Broker::new());
        let client = Client::new().shared();
        client.subscribe(["users/rec1"]);

        let session = ClientSession::new(Duration::from_secs(300), Duration::from_secs(10));
        let mut stream = RealtimeSse::new(Arc::clone(&broker), Arc::clone(&client))
            .expect("stream")
            .with_session(session);

        // Keep the connection busy, but the max lifetime must still end it.
        for index in 0..2 {
            broker
                .broadcast(
                    "users/rec1?",
                    format!("{index}").into_bytes(),
                    SlowClientPolicy::Drop,
                )
                .await;
            assert!(next_frame(&mut stream).await.is_some());
            advance(Duration::from_secs(5)).await;
        }

        assert!(next_frame(&mut stream).await.is_none());
        assert_eq!(broker.total_clients(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_policy_ends_stream() {
        let broker = Arc::new(Broker::new());
        let client = Client::with_capacity(1).shared();
        client.subscribe(["users/rec1"]);

        let mut stream =
            RealtimeSse::new(Arc::clone(&broker), Arc::clone(&client)).expect("stream");

        // Nobody reads between the two broadcasts, so the second one trips the
        // disconnect policy.
        broker
            .broadcast("users/rec1?", "1", SlowClientPolicy::Disconnect)
            .await;
        let report = broker
            .broadcast("users/rec1?", "2", SlowClientPolicy::Disconnect)
            .await;
        assert_eq!(report.disconnected, 1);

        // The client was discarded, so the stream ends without draining.
        assert!(next_frame(&mut stream).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_stream_unregisters() {
        let broker = Arc::new(Broker::new());
        let client = Client::new().shared();

        let stream = RealtimeSse::new(Arc::clone(&broker), Arc::clone(&client)).expect("stream");
        assert_eq!(broker.total_clients(), 1);

        drop(stream);
        assert_eq!(broker.total_clients(), 0);
        assert!(client.is_discarded());
    }

    #[tokio::test(start_paused = true)]
    async fn second_receiver_is_rejected() {
        let broker = Arc::new(Broker::new());
        let client = Client::new().shared();

        let _stream = RealtimeSse::new(Arc::clone(&broker), Arc::clone(&client)).expect("stream");
        let error = RealtimeSse::new(Arc::clone(&broker), Arc::clone(&client))
            .expect_err("receiver already taken");
        assert!(matches!(error, SseError::ReceiverAlreadyTaken { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn axum_body_yields_frames_and_unregisters_on_drop() {
        let broker = Arc::new(Broker::new());
        let client = Client::new().shared();

        let body = RealtimeSse::connect(Arc::clone(&broker), Arc::clone(&client))
            .expect("stream")
            .into_body();

        let mut body = body;
        let frame = body.frame().await.expect("frame").expect("frame payload");
        let data = match frame.into_data() {
            Ok(data) => data,
            Err(_) => panic!("expected a data frame"),
        };
        assert!(frame_text(&data).starts_with(&format!("id:{}\nevent:PB_CONNECT\n", client.id())));
        assert_eq!(broker.total_clients(), 1);

        drop(body);
        assert_eq!(broker.total_clients(), 0);
        assert!(client.is_discarded());
    }

    #[test]
    fn response_headers_match_realtime_connect() {
        let headers = sse_response_headers();

        assert_eq!(headers[CONTENT_TYPE], "text/event-stream");
        assert_eq!(headers[CACHE_CONTROL], "no-store");
        assert_eq!(headers["x-accel-buffering"], "no");
    }
}
