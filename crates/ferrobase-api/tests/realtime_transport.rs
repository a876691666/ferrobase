//! Wire-level transport boundary for `POST /api/realtime`.
//!
//! Go's `BindBody` rejects an unsupported/missing `Content-Type` without
//! reading the body. `net/http` buffers at most 4 KiB while parsing the request
//! head, so a body that fits that buffer is fully drained and answered with the
//! generic 400, while anything larger is still unread when the connection
//! closes and the peer observes a reset (status 0). These tests drive a real
//! socket (through [`ferrobase_api::abort_aware_make_service`]) and assert the
//! same observable boundary, plus Go's `ParseForm` 10 MiB cap for
//! `application/x-www-form-urlencoded`.
//!
//! The size list mirrors the oracle audit: 3968, 4032, 4096, 8 KiB, 28 KiB,
//! 32 KiB, 64 KiB, 128 KiB, 256 KiB and 12 MiB.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use ferrobase_api::{abort_aware_make_service, router};
use ferrobase_core::{App, Config};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const GO_GENERIC_400: &str =
    r#"{"data":{},"message":"Something went wrong while processing your request.","status":400}"#;
const GO_BOUNDARY: usize = 4096;

fn unique_dir(label: &str) -> std::path::PathBuf {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-realtime-transport-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

async fn test_router() -> Router {
    let dir = unique_dir("app");
    let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap");
    router(Arc::new(app))
}

/// Starts the real HTTP server and returns its port.
async fn start_server(router: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, abort_aware_make_service(router)).await;
    });
    port
}

struct Captured {
    status: u16,
    body: Vec<u8>,
    /// Response carried `Connection: close` (or the connection closed).
    close: bool,
}

fn parse(raw: &[u8]) -> Captured {
    let Some(head_end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
        return Captured {
            status: 0,
            body: Vec::new(),
            close: true,
        };
    };
    let head = String::from_utf8_lossy(&raw[..head_end]);
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let mut content_length = None;
    let mut chunked = false;
    let mut close = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => content_length = value.trim().parse::<usize>().ok(),
            "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => chunked = true,
            "connection" if value.to_ascii_lowercase().contains("close") => close = true,
            _ => {}
        }
    }
    let rest = &raw[head_end + 4..];
    let body = if chunked {
        dechunk(rest)
    } else if let Some(length) = content_length {
        rest[..length.min(rest.len())].to_vec()
    } else {
        rest.to_vec()
    };
    Captured {
        status,
        body,
        close,
    }
}

fn dechunk(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") else {
            break;
        };
        let size = std::str::from_utf8(&rest[..line_end])
            .ok()
            .and_then(|line| {
                usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).ok()
            })
            .unwrap_or(0);
        if size == 0 || rest.len() < line_end + 2 + size {
            break;
        }
        out.extend_from_slice(&rest[line_end + 2..line_end + 2 + size]);
        rest = &rest[line_end + 2 + size + 2..];
    }
    out
}

/// Sends one raw HTTP/1.1 request and reads the response until EOF/reset.
///
/// The write runs concurrently with the read so multi-megabyte bodies cannot
/// deadlock against a server that aborts the connection early.
async fn post(
    port: u16,
    content_type: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Captured {
    let stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let mut head = format!(
        "POST /api/realtime HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\nConnection: close\r\n"
    );
    if let Some(content_type) = content_type {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    for (name, value) in extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut request = head.into_bytes();
    request.extend_from_slice(body);
    send(stream, request).await
}

/// Sends raw request bytes and reads the response until EOF/reset.
async fn post_raw(port: u16, request: Vec<u8>) -> Captured {
    let stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    send(stream, request).await
}

async fn send(mut stream: TcpStream, request: Vec<u8>) -> Captured {
    let (mut reader, mut writer) = stream.split();
    let mut raw = Vec::new();
    let read = async {
        let _ = tokio::time::timeout(Duration::from_secs(20), reader.read_to_end(&mut raw)).await;
    };
    let write = async {
        let _ = tokio::time::timeout(Duration::from_secs(20), writer.write_all(&request)).await;
    };
    tokio::join!(read, write);
    parse(&raw)
}

fn assert_reset(captured: &Captured, label: &str) {
    assert_eq!(
        captured.status,
        0,
        "{label}: expected no HTTP response (status 0), got {} ({} bytes)",
        captured.status,
        captured.body.len()
    );
    assert!(captured.body.is_empty(), "{label}: unexpected body");
}

/// Go's 4 KiB read buffer boundary: a body of 3968 bytes is buffered and gets
/// the identical 400; 4032 bytes and up are still unread at close and reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_content_type_matches_go_read_buffer_boundary() {
    let port = start_server(test_router().await).await;

    let small = post(port, None, &[], &vec![b'a'; 3968]).await;
    assert_eq!(small.status, 400);
    assert_eq!(String::from_utf8_lossy(&small.body), GO_GENERIC_400);
    assert_eq!(small.body.len(), 88);

    // `text/plain` adds header bytes, so its exact boundary is a little lower;
    // 3962 still fits, 3963 resets.
    let small = post(port, Some("text/plain"), &[], &vec![b'a'; 3962]).await;
    assert_eq!(small.status, 400);
    assert_eq!(String::from_utf8_lossy(&small.body), GO_GENERIC_400);
    let reset = post(port, Some("text/plain"), &[], &vec![b'a'; 3963]).await;
    assert_reset(&reset, "text/plain 3963");

    for size in [
        4032,
        4096,
        8 * 1024,
        28 * 1024,
        32 * 1024,
        64 * 1024,
        128 * 1024,
        256 * 1024,
    ] {
        let captured = post(port, None, &[], &vec![b'a'; size]).await;
        assert_reset(&captured, &format!("no Content-Type {size}"));
    }

    // The oracle's S13 regression: 12 MiB without a Content-Type resets.
    let captured = post(port, None, &[], &vec![b'a'; 12 * 1024 * 1024]).await;
    assert_reset(&captured, "no Content-Type 12 MiB");
}

/// The abort must be deterministic where Go is deterministic: 20 identical
/// trials at the first over-boundary size all reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_unsupported_body_resets_twenty_out_of_twenty() {
    let port = start_server(test_router().await).await;
    for trial in 0..20 {
        let captured = post(port, Some("text/plain"), &[], &vec![b'a'; 4032]).await;
        assert_reset(&captured, &format!("trial {trial}"));
    }
}

/// `application/json` keeps its existing behaviour: the realtime validation
/// envelope even at 12 MiB.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_twelve_mib_still_returns_the_validation_envelope() {
    let port = start_server(test_router().await).await;
    let size = 12 * 1024 * 1024;
    let pad =
        size - r#"{"clientId":""#.len() - 40 - r#"","subscriptions":[""#.len() - r#""]}"#.len();
    let body = format!(
        r#"{{"clientId":"{}","subscriptions":["{}"]}}"#,
        "c".repeat(40),
        "b".repeat(pad)
    );
    let captured = post(port, Some("application/json"), &[], body.as_bytes()).await;
    assert_eq!(captured.status, 400);
    let value: serde_json::Value = serde_json::from_slice(&captured.body).expect("json");
    assert_eq!(
        value["data"]["subscriptions"]["0"]["code"],
        "validation_length_too_long"
    );
    assert_eq!(value["data"]["subscriptions"]["0"]["params"]["max"], 2500);
}

/// Go's `net/http` `maxFormSize` (10 MiB) applied by `request.ParseForm`:
/// a body of exactly 10 MiB + 1 is fully consumed (generic 400), anything
/// longer leaves the remainder unread and aborts the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn form_urlencoded_matches_go_parse_form_ten_mib_cap() {
    let port = start_server(test_router().await).await;
    let form = Some("application/x-www-form-urlencoded");
    let mib = 1024 * 1024;

    let captured = post(port, form, &[], &vec![b'a'; 10 * mib]).await;
    assert_eq!(captured.status, 400);
    let value: serde_json::Value = serde_json::from_slice(&captured.body).expect("json");
    assert_eq!(value["data"]["clientId"]["code"], "validation_required");

    let captured = post(port, form, &[], &vec![b'a'; 10 * mib + 1]).await;
    assert_eq!(captured.status, 400);
    assert_eq!(String::from_utf8_lossy(&captured.body), GO_GENERIC_400);

    for size in [10 * mib + 2, 11 * mib, 32 * mib] {
        let captured = post(port, form, &[], &vec![b'a'; size]).await;
        assert_reset(&captured, &format!("form {size}"));
    }
}

/// The boundary is computed from the parsed head, so unrelated extra headers
/// move it exactly like they move Go's 4 KiB buffer boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extra_head_bytes_move_the_boundary() {
    let port = start_server(test_router().await).await;
    // `X-Probe: abcd` adds 15 bytes of head (name + ": " + value + CRLF),
    // moving the no-Content-Type boundary from 3988 to 3973.
    let captured = post(port, None, &[("X-Probe", "abcd")], &vec![b'a'; 3970]).await;
    assert_eq!(captured.status, 400);
    let captured = post(port, None, &[("X-Probe", "abcd")], &vec![b'a'; 3976]).await;
    assert_reset(&captured, "extra header 3976");
}

/// A body that fits the boundary must still be drained so the connection is
/// usable (no `Connection: close` imposed by undrained data).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fitting_unsupported_body_is_drained() {
    let port = start_server(test_router().await).await;
    let captured = post(port, None, &[], &vec![b'a'; GO_BOUNDARY / 2]).await;
    assert_eq!(captured.status, 400);
    assert_eq!(captured.body.len(), 88);
}
/// Go's `Request.ContentLength == 0` shortcut: a POST without a body (and
/// without a `Content-Length`) leaves the zero-value form, so it fails
/// `clientId` validation instead of the unsupported-content-type 400.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_body_matches_go_validation_error() {
    let port = start_server(test_router().await).await;
    let request = format!(
        "POST /api/realtime HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    let captured = post_raw(port, request.into_bytes()).await;
    assert_eq!(captured.status, 400);
    let value: serde_json::Value = serde_json::from_slice(&captured.body).expect("json");
    assert_eq!(value["data"]["clientId"]["code"], "validation_required");
}

// ---------------------------------------------------------------------------
// Keep-alive / chunked / TLS transport edges
// ---------------------------------------------------------------------------

/// Builds one raw `POST /api/realtime` request.
fn request_bytes(
    port: u16,
    content_type: Option<&str>,
    body: &[u8],
    chunked: bool,
    close: bool,
) -> Vec<u8> {
    let mut head =
        format!("POST /api/realtime HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\n");
    if close {
        head.push_str("Connection: close\r\n");
    }
    if let Some(content_type) = content_type {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    if chunked {
        head.push_str("Transfer-Encoding: chunked\r\n");
    } else {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut wire = head.into_bytes();
    if chunked {
        for chunk in body.chunks(8192) {
            wire.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            wire.extend_from_slice(chunk);
            wire.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b"0\r\n\r\n");
    } else {
        wire.extend_from_slice(body);
    }
    wire
}

/// One persistent connection. Writes and reads run concurrently so a
/// multi-megabyte body cannot deadlock against a server that closes early.
struct Live<S: AsyncRead + AsyncWrite + Unpin> {
    reader: tokio::io::ReadHalf<S>,
    writer: tokio::io::WriteHalf<S>,
    buf: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Live<S> {
    fn new(stream: S) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader,
            writer,
            buf: Vec::new(),
        }
    }

    async fn send(&mut self, request: Vec<u8>) -> Captured {
        let Self {
            reader,
            writer,
            buf,
        } = self;
        let write = async {
            let _ = tokio::time::timeout(Duration::from_secs(20), writer.write_all(&request)).await;
        };
        let read = read_one(reader, buf);
        let ((), captured) = tokio::join!(write, read);
        captured
    }

    async fn health(&mut self, port: u16) -> u16 {
        let request =
            format!("GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").into_bytes();
        self.send(request).await.status
    }
}

/// Reads exactly one `Content-Length` response from a persistent connection.
async fn read_one<S: AsyncRead + Unpin>(reader: &mut S, buf: &mut Vec<u8>) -> Captured {
    loop {
        if let Some(captured) = take_response(buf) {
            return captured;
        }
        let mut scratch = [0u8; 16 * 1024];
        match reader.read(&mut scratch).await {
            Ok(0) | Err(_) => {
                return Captured {
                    status: 0,
                    body: Vec::new(),
                    close: true,
                };
            }
            Ok(read) => buf.extend_from_slice(&scratch[..read]),
        }
    }
}

fn take_response(buf: &mut Vec<u8>) -> Option<Captured> {
    let head_end = buf.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())?;
    let mut content_length = None;
    let mut close = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => content_length = value.trim().parse::<usize>().ok(),
            "connection" if value.to_ascii_lowercase().contains("close") => close = true,
            _ => {}
        }
    }
    let body_start = head_end + 4;
    let length = content_length.unwrap_or(0);
    if buf.len() < body_start + length {
        return None;
    }
    let body = buf[body_start..body_start + length].to_vec();
    buf.drain(..body_start + length);
    Some(Captured {
        status,
        body,
        close,
    })
}

fn assert_keep_alive_400(captured: &Captured, label: &str) {
    assert_eq!(captured.status, 400, "{label}: status");
    assert_eq!(captured.body.len(), 88, "{label}: generic 400 body");
    assert!(!captured.close, "{label}: must stay reusable");
}

fn assert_close_400(captured: &Captured, label: &str) {
    assert_eq!(captured.status, 400, "{label}: status");
    assert_eq!(captured.body.len(), 88, "{label}: generic 400 body");
    assert!(captured.close, "{label}: must ask for Connection: close");
}

/// Keep-alive: Go drains up to `maxPostHandlerReadBytes` (256 KiB) after the
/// 400 and reuses the connection; a bigger body is dropped with
/// `Connection: close`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_alive_unsupported_body_matches_go_post_handler_drain() {
    let port = start_server(test_router().await).await;

    for size in [3968usize, 4032, 4096, 64 * 1024, 256 * 1024] {
        let mut live = Live::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        let captured = live
            .send(request_bytes(port, None, &vec![b'a'; size], false, false))
            .await;
        assert_keep_alive_400(&captured, &format!("no-ct {size}"));
        assert_eq!(live.health(port).await, 200, "no-ct {size}: reusable");
    }

    for size in [256 * 1024 + 1, 1 << 20, 12 << 20] {
        let mut live = Live::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        let captured = live
            .send(request_bytes(port, None, &vec![b'a'; size], false, false))
            .await;
        assert_close_400(&captured, &format!("no-ct {size}"));
        assert_eq!(live.health(port).await, 0, "no-ct {size}: closed");
    }
}

/// Chunked wire bodies: Go's chunked reader keeps `body.hdr` non-nil, so even
/// `Connection: close` requests are drained up to `maxPostHandlerReadBytes`
/// and always receive the 400. Keep-alive uses the same 256 KiB tolerance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunked_unsupported_body_matches_go_drain_semantics() {
    let port = start_server(test_router().await).await;

    for size in [4096usize, 64 * 1024, 256 * 1024] {
        let mut live = Live::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        let captured = live
            .send(request_bytes(port, None, &vec![b'a'; size], true, false))
            .await;
        assert_keep_alive_400(&captured, &format!("chunked keep-alive {size}"));
        assert_eq!(live.health(port).await, 200, "chunked {size}: reusable");
    }

    for size in [1 << 20, 2 << 20] {
        let mut live = Live::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        let captured = live
            .send(request_bytes(port, None, &vec![b'a'; size], true, false))
            .await;
        assert_close_400(&captured, &format!("chunked keep-alive {size}"));
        assert_eq!(live.health(port).await, 0, "chunked {size}: closed");
    }

    for size in [4096usize, 64 * 1024, 256 * 1024, 1 << 20, 2 << 20] {
        let mut live = Live::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        let captured = live
            .send(request_bytes(port, None, &vec![b'a'; size], true, true))
            .await;
        assert_close_400(&captured, &format!("chunked close {size}"));
    }
}

/// Form-urlencoded on a keep-alive connection: `ParseForm` stops at
/// `maxFormSize + 1`; the generic 400 stays reusable while the unread
/// remainder fits `maxPostHandlerReadBytes`, otherwise the connection closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_alive_urlencoded_matches_go_parse_form_and_drain() {
    let port = start_server(test_router().await).await;
    let form = Some("application/x-www-form-urlencoded");

    let mut live = Live::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    let captured = live
        .send(request_bytes(
            port,
            form,
            &vec![b'a'; 10 * 1024 * 1024],
            false,
            false,
        ))
        .await;
    assert_eq!(captured.status, 400);
    assert_eq!(captured.body.len(), 158, "validation envelope");
    assert!(!captured.close);
    assert_eq!(live.health(port).await, 200);

    let mut live = Live::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    let captured = live
        .send(request_bytes(
            port,
            form,
            &vec![b'a'; 10 * 1024 * 1024 + 1],
            false,
            false,
        ))
        .await;
    assert_keep_alive_400(&captured, "form 10 MiB + 1");
    assert_eq!(live.health(port).await, 200);

    let mut live = Live::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    let captured = live
        .send(request_bytes(
            port,
            form,
            &vec![b'a'; 11 * 1024 * 1024],
            false,
            false,
        ))
        .await;
    assert_close_400(&captured, "form 11 MiB");
    assert_eq!(live.health(port).await, 0);
}

/// Accepts the server's self-signed certificate.
#[derive(Debug)]
struct NoVerifier;

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn install_crypto_provider() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Starts the HTTPS listener through the production acceptor wrapper
/// (`abort_aware_acceptor`), with a generated self-signed certificate.
async fn start_tls_server(router: Router) -> u16 {
    install_crypto_provider();

    let key = rcgen::KeyPair::generate().expect("certificate key");
    let params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).expect("params");
    let certificate = params.self_signed(&key).expect("self-signed certificate");
    let config = axum_server::tls_rustls::RustlsConfig::from_pem(
        certificate.pem().into_bytes(),
        key.serialize_pem().into_bytes(),
    )
    .await
    .expect("tls config");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(config);
        let _ = axum_server::from_tcp(listener)
            .expect("axum-server")
            .acceptor(ferrobase_api::abort_aware_acceptor(acceptor))
            .serve(router.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .await;
    });
    port
}

async fn tls_connect(port: u16) -> tokio_rustls::client::TlsStream<TcpStream> {
    install_crypto_provider();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("default protocol versions")
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(NoVerifier))
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    connector
        .connect(
            ServerName::try_from("localhost").expect("server name"),
            stream,
        )
        .await
        .expect("tls handshake")
}

/// TLS uses the same per-connection abort handle as plain HTTP
/// (`abort_aware_acceptor`): `Connection: close` bodies above the 4 KiB buffer
/// abort with no HTTP response, while keep-alive bodies follow the 256 KiB
/// drain/reuse rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_listener_matches_plain_abort_and_keep_alive_rules() {
    let port = start_tls_server(test_router().await).await;

    let mut live = Live::new(tls_connect(port).await);
    let captured = live
        .send(request_bytes(port, None, &vec![b'a'; 3968], false, true))
        .await;
    assert_close_400(&captured, "TLS close 3968");

    for size in [4096usize, 28 * 1024] {
        let mut live = Live::new(tls_connect(port).await);
        let captured = live
            .send(request_bytes(port, None, &vec![b'a'; size], false, true))
            .await;
        assert_eq!(
            captured.status, 0,
            "TLS close {size}: expected no HTTP response"
        );
        assert!(captured.body.is_empty(), "TLS close {size}: body");
    }

    for size in [64 * 1024usize, 256 * 1024] {
        let mut live = Live::new(tls_connect(port).await);
        let captured = live
            .send(request_bytes(port, None, &vec![b'a'; size], false, false))
            .await;
        assert_keep_alive_400(&captured, &format!("TLS keep-alive {size}"));
        assert_eq!(live.health(port).await, 200, "TLS {size}: reusable");
    }

    let mut live = Live::new(tls_connect(port).await);
    let captured = live
        .send(request_bytes(
            port,
            None,
            &vec![b'a'; 256 * 1024 + 1],
            false,
            false,
        ))
        .await;
    assert_close_400(&captured, "TLS keep-alive 256 KiB + 1");
    assert_eq!(live.health(port).await, 0);

    let mut live = Live::new(tls_connect(port).await);
    let captured = live
        .send(request_bytes(
            port,
            None,
            &vec![b'a'; 64 * 1024],
            true,
            true,
        ))
        .await;
    assert_close_400(&captured, "TLS chunked close 64 KiB");

    // Valid JSON is read in full and keeps its validation envelope.
    let size = 12 * 1024 * 1024usize;
    let pad =
        size - r#"{"clientId":""#.len() - 40 - r#"","subscriptions":[""#.len() - r#""]}"#.len();
    let body = format!(
        r#"{{"clientId":"{}","subscriptions":["{}"]}}"#,
        "c".repeat(40),
        "b".repeat(pad)
    );
    let mut live = Live::new(tls_connect(port).await);
    let captured = live
        .send(request_bytes(
            port,
            Some("application/json"),
            body.as_bytes(),
            false,
            false,
        ))
        .await;
    assert_eq!(captured.status, 400);
    assert_eq!(captured.body.len(), 227, "TLS JSON 12 MiB envelope");
    assert!(!captured.close);
    assert_eq!(live.health(port).await, 200);
}
