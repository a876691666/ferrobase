//! Per-connection transport control used to reproduce Go's abort boundary.
//!
//! `net/http` gives every connection a 4 KiB `bufio.Reader` and, when the
//! request cannot be handled, closes the connection while part of the request
//! body is still unread. The kernel then answers the peer with a TCP RST
//! instead of a FIN, so the client observes a connection reset (status 0) even
//! though the handler produced a response.
//!
//! Ferrobase has to reproduce that boundary exactly for `/api/realtime`
//! subscriptions carrying an unsupported or missing `Content-Type`
//! (Go's `BindBody` returns `ErrUnsupportedContentType` before reading the
//! body). The decision itself lives in [`crate::realtime`]; this module only
//! exposes the transport pieces it needs:
//!
//! * [`go_request_head_len`] — the number of bytes Go would have consumed from
//!   the socket while parsing the request head. Go buffers at most 4 KiB, so a
//!   body fits exactly when `body_len <= 4096 - head_len`.
//! * [`request_keep_alive`] and [`GO_MAX_POST_HANDLER_READ_BYTES`] — Go's
//!   connection-reuse rules. On a keep-alive connection `net/http` drains up to
//!   `maxPostHandlerReadBytes` (256 KiB) of a rejected body so the connection
//!   can be reused; only a larger remainder is dropped (`Connection: close`).
//!   `Connection: close` requests keep the 4 KiB abort boundary.
//! * [`ConnectionAbort`] — a handle stored in the request extensions by
//!   [`abort_aware_make_service`] (plain HTTP) and [`abort_aware_acceptor`]
//!   (TLS). Calling [`ConnectionAbort::abort`] sets `SO_LINGER` (on/0) and
//!   shuts the socket down before hyper writes the response. The peer therefore
//!   never receives the 400; it observes a reset (or EOF) just like Go's
//!   unread-body abort. Aborting before the response is what makes the path
//!   deterministic: hyper always performs a graceful write-side shutdown when a
//!   response says `Connection: close`, which would otherwise deliver the 400
//!   whenever the payload had already been read into hyper's own buffers.
//!
//! The handle is `Clone` and is inserted per connection by
//! [`abort_aware_make_service`] / [`abort_aware_acceptor`]; routers driven
//! without a socket (unit tests using `tower::ServiceExt::oneshot`) simply do
//! not have it and fall back to the dry 400 + `Connection: close` response.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::serve::IncomingStream;
use http::Version;
use tokio::net::TcpListener;

/// Go's `net/http` request read buffer (`bufio.NewReaderSize(r, 4096)`).
pub(crate) const GO_HTTP1_READ_BUFFER: usize = 4096;

/// Go's `net/http` `maxPostHandlerReadBytes`: the number of request-body bytes
/// a handler may leave unread and still keep the connection alive
/// (`net/http` drains them after the response).
pub(crate) const GO_MAX_POST_HANDLER_READ_BYTES: usize = 256 << 10;

/// Whether `net/http` would keep this request's connection alive after the
/// response (`response.closeAfterReply == false`).
///
/// Go's rule is: HTTP/1.1 keeps the connection alive unless the request asked
/// for `Connection: close`; HTTP/1.0 closes unless the request asked for
/// `Connection: keep-alive`. HTTP/2 has no `Connection` header and the stream
/// is always reused.
pub(crate) fn request_keep_alive(request: &Request) -> bool {
    let mut wants_close = false;
    let mut wants_keep_alive = false;
    for value in request.headers().get_all(http::header::CONNECTION) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for token in value.split(',') {
            let token = token.trim();
            if token.eq_ignore_ascii_case("close") {
                wants_close = true;
            } else if token.eq_ignore_ascii_case("keep-alive") {
                wants_keep_alive = true;
            }
        }
    }
    match request.version() {
        Version::HTTP_10 => wants_keep_alive && !wants_close,
        Version::HTTP_09 => false,
        _ => !wants_close,
    }
}

/// Length of the request head (request line + headers + the final CRLF) as it
/// appeared on the wire, reconstructed from the parsed request.
///
/// Header order and casing do not affect the total length, so a parsed
/// `HeaderMap` is enough. Values are counted as sent (the probe/curl style with
/// a single space after the colon).
pub(crate) fn go_request_head_len(request: &Request) -> usize {
    let version = match request.version() {
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_11 => "HTTP/1.1",
        // Not used by the HTTP/2 path: there is no 4 KiB bufio boundary there.
        _ => "HTTP/2.0",
    };
    let request_line =
        request.method().as_str().len() + 1 + request.uri().to_string().len() + 1 + version.len();

    let headers: usize = request
        .headers()
        .iter()
        .map(|(name, value)| name.as_str().len() + 2 + value.as_bytes().len() + 2)
        .sum();

    request_line + 2 + headers + 2
}

/// Maximum body size (in bytes) that Go would still have fully buffered in its
/// 4 KiB read buffer by the time the handler rejects the content type.
///
/// Returns `None` for HTTP/2, which has no comparable read-buffer boundary.
pub(crate) fn go_unsupported_body_limit(request: &Request) -> Option<usize> {
    if !matches!(request.version(), Version::HTTP_10 | Version::HTTP_11) {
        return None;
    }
    let head = go_request_head_len(request);
    Some(GO_HTTP1_READ_BUFFER.saturating_sub(head))
}

/// Handle to the socket of the connection that serves a request.
///
/// `None` state (tests without a socket) makes [`ConnectionAbort::abort`] a
/// no-op; the handler still answers with the same 400 response.
#[derive(Clone, Debug, Default)]
pub struct ConnectionAbort {
    #[cfg(unix)]
    socket: Option<std::sync::Arc<AbortSocket>>,
}

#[cfg(unix)]
#[derive(Debug)]
struct AbortSocket {
    fd: std::os::fd::OwnedFd,
}

impl ConnectionAbort {
    /// Duplicates the socket descriptor of `stream` so the connection can be
    /// aborted later from inside a handler. The original descriptor stays owned
    /// by hyper; `SO_LINGER` is a property of the socket, not of the duplicate.
    pub fn from_tcp(stream: &tokio::net::TcpStream) -> Self {
        #[cfg(unix)]
        {
            use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

            // SAFETY: `stream` owns a valid socket descriptor for the duration
            // of the call; `dup` either returns a new descriptor or -1.
            let duplicated = unsafe { libc::dup(stream.as_raw_fd()) };
            if duplicated < 0 {
                return Self::default();
            }
            // SAFETY: `duplicated` is a fresh descriptor owned by us.
            let fd = unsafe { OwnedFd::from_raw_fd(duplicated) };
            Self {
                socket: Some(std::sync::Arc::new(AbortSocket { fd })),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = stream;
            Self::default()
        }
    }

    /// Whether this connection can be aborted (i.e. it is backed by a socket).
    pub fn is_available(&self) -> bool {
        #[cfg(unix)]
        {
            self.socket.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Aborts the connection before the handler response can be written.
    ///
    /// `SO_LINGER` with a zero timeout makes the final close reset the socket
    /// when data is still buffered, and `shutdown(SHUT_RDWR)` ends the exchange
    /// deterministically even when hyper already buffered the payload: the peer
    /// reads EOF (or a reset, if it was still sending) and never sees the 400.
    /// Called before the response is returned.
    pub fn abort(&self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            if let Some(socket) = &self.socket {
                let linger = libc::linger {
                    l_onoff: 1,
                    l_linger: 0,
                };
                // SAFETY: `fd` is a live socket descriptor and `linger` has the
                // size passed to `setsockopt`.
                unsafe {
                    libc::setsockopt(
                        socket.fd.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_LINGER,
                        (&linger as *const libc::linger).cast(),
                        std::mem::size_of::<libc::linger>() as libc::socklen_t,
                    );
                    // Finish the exchange before hyper gets a chance to write
                    // the response: stop reading (the rest of the payload is
                    // discarded) and send the FIN now, while nothing is queued
                    // on the write side. Hyper's graceful shutdown is reached
                    // anyway, so closing the write side here is what makes the
                    // abort deterministic: the peer never sees the 400.
                    libc::shutdown(socket.fd.as_raw_fd(), libc::SHUT_RDWR);
                }
            }
        }
    }
}

/// `make_service` for [`axum::serve`] that installs a [`ConnectionAbort`] (and
/// `ConnectInfo`) for every connection.
///
/// The plain-HTTP `serve` path uses this so `/api/realtime` can abort oversized
/// unsupported bodies exactly like Go. The TLS path uses the analogous
/// [`abort_aware_acceptor`].
#[derive(Clone)]
pub struct AbortAwareMakeService {
    router: Router,
}

impl<'a> tower::Service<IncomingStream<'a, TcpListener>> for AbortAwareMakeService {
    type Response = Router;
    type Error = Infallible;
    type Future = std::future::Ready<Result<Router, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, incoming: IncomingStream<'a, TcpListener>) -> Self::Future {
        let abort = ConnectionAbort::from_tcp(incoming.io());
        let remote_addr = *incoming.remote_addr();
        let router = self
            .router
            .clone()
            .layer(axum::Extension(abort))
            .layer(axum::Extension(ConnectInfo(remote_addr)));
        std::future::ready(Ok(router))
    }
}

/// Builds the abort-aware `make_service` used by `axum::serve`.
pub fn abort_aware_make_service(router: Router) -> AbortAwareMakeService {
    AbortAwareMakeService { router }
}

/// `axum_server::accept::Accept` wrapper that installs a [`ConnectionAbort`]
/// into every connection's service.
///
/// `axum_server` hands the accepted TCP stream to the acceptor *before* the TLS
/// handshake, so this is the only place where the TLS path can capture a
/// duplicate of the socket. The wrapper is generic over the inner acceptor:
/// the local-certificate (`tls_rustls::RustlsAcceptor`) and ACME
/// (`rustls_acme::axum::AxumAcceptor`) servers are both wrapped with it.
#[derive(Clone)]
pub struct AbortAwareAcceptor<A> {
    inner: A,
}

impl<A> AbortAwareAcceptor<A> {
    /// Wraps `inner`.
    pub fn new(inner: A) -> Self {
        Self { inner }
    }
}

/// Wraps an `axum_server` acceptor with [`AbortAwareAcceptor`].
pub fn abort_aware_acceptor<A>(inner: A) -> AbortAwareAcceptor<A> {
    AbortAwareAcceptor::new(inner)
}

/// Service wrapper that inserts the connection's [`ConnectionAbort`] into each
/// request's extensions.
#[derive(Clone)]
pub struct AbortService<S> {
    inner: S,
    abort: ConnectionAbort,
}

impl<S, B> tower::Service<http::Request<B>> for AbortService<S>
where
    S: tower::Service<http::Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: http::Request<B>) -> Self::Future {
        request.extensions_mut().insert(self.abort.clone());
        self.inner.call(request)
    }
}

impl<A, S> axum_server::accept::Accept<tokio::net::TcpStream, S> for AbortAwareAcceptor<A>
where
    A: axum_server::accept::Accept<tokio::net::TcpStream, S>,
    A::Future: Send + 'static,
    A::Stream: Send + 'static,
    A::Service: Send + 'static,
    S: Send + 'static,
{
    type Stream = A::Stream;
    type Service = AbortService<A::Service>;
    type Future = Pin<
        Box<
            dyn Future<Output = std::io::Result<(A::Stream, AbortService<A::Service>)>>
                + Send
                + 'static,
        >,
    >;

    fn accept(&self, stream: tokio::net::TcpStream, service: S) -> Self::Future {
        let abort = ConnectionAbort::from_tcp(&stream);
        let future = self.inner.accept(stream, service);
        Box::pin(async move {
            let (stream, service) = future.await?;
            Ok((
                stream,
                AbortService {
                    inner: service,
                    abort,
                },
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;

    fn head_len(request: HttpRequest<Body>) -> usize {
        go_request_head_len(&request)
    }

    #[test]
    fn head_length_matches_the_wire_shape() {
        // The exact probe request used by the differential harness for a
        // Content-Length body of 3988 bytes: 108 bytes of head, so the last
        // body byte that fits Go's 4 KiB buffer is 4096 - 108 = 3988.
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/api/realtime")
            .header("Host", "127.0.0.1:62001")
            .header("Accept", "*/*")
            .header("Connection", "close")
            .header("Content-Length", "3988")
            .body(Body::empty())
            .unwrap();
        assert_eq!(head_len(request), 108);
    }

    #[test]
    fn unsupported_body_limit_is_four_kib_minus_the_head() {
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/api/realtime")
            .header("Host", "127.0.0.1:62001")
            .header("Accept", "*/*")
            .header("Connection", "close")
            .header("Content-Length", "3988")
            .body(Body::empty())
            .unwrap();
        assert_eq!(go_unsupported_body_limit(&request), Some(3988));
    }

    #[test]
    fn each_extra_header_byte_moves_the_boundary() {
        let short = HttpRequest::builder()
            .method("POST")
            .uri("/api/realtime")
            .header("Host", "127.0.0.1:62001")
            .header("Content-Length", "1")
            .body(Body::empty())
            .unwrap();
        let long = HttpRequest::builder()
            .method("POST")
            .uri("/api/realtime")
            .header("Host", "127.0.0.1:62001")
            .header("Content-Length", "1")
            .header("X-Padding", "1234")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            go_unsupported_body_limit(&short).unwrap() - go_unsupported_body_limit(&long).unwrap(),
            "X-Padding: 1234\r\n".len()
        );
    }

    #[test]
    fn http2_has_no_buffer_boundary() {
        let request = HttpRequest::builder()
            .version(Version::HTTP_2)
            .method("POST")
            .uri("/api/realtime")
            .body(Body::empty())
            .unwrap();
        assert_eq!(go_unsupported_body_limit(&request), None);
    }
}
