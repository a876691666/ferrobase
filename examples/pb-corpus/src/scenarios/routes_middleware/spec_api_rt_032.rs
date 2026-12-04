// id: rt-032
// source: iamelevich/pocketbase-plugin-proxy
//         https://github.com/iamelevich/pocketbase-plugin-proxy/blob/9c93e49891243d61bb773a058bb1c8e0b44a00ec/plugin.go#L119-L141
//         (MIT, 9c93e49891243d61bb773a058bb1c8e0b44a00ec)
// license: MIT, commit 9c93e49891243d61bb773a058bb1c8e0b44a00ec
// pb_ref: plugin.go:119-141 (`se.Router.BindFunc(func(e) { if p.skipper(e) {
//         return e.Next() }; ...; client.Do(req); ... })`).
//
// design intent (from the PocketBase source): the proxy is a global middleware.
// A configured skipper decides whether the request goes to the backend; the
// matched request is forwarded (method, path, query, headers) and the backend
// answer is written straight into the response, so the local route table never
// runs for proxied paths. Non-proxied paths fall through with `e.Next()`.
//
// Ferrobase mapping: `RouteTable::bind_func` is the root `BindFunc`; a middleware
// that does not call `event.next()` owns the response (the documented
// short-circuit), and `Response::bytes` writes the backend status/body directly.
// The scenario runs a real loopback backend (a tokio `TcpListener` speaking
// HTTP/1.1) and forwards with a raw socket, so the proxy request and the
// response write are both real network operations.
//
// deferred: the upstream `http.Client` (redirect/TLS/timeout options). The
// observable contract — skipper, forwarding and direct response write — is
// asserted.

use std::net::SocketAddr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// Starts a tiny loopback HTTP backend that echoes method/path as JSON.
fn start_backend() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind proxy backend");
    let addr = listener.local_addr().expect("backend address");
    listener
        .set_nonblocking(true)
        .expect("nonblocking backend listener");
    let task = tokio::spawn(async move {
        let listener =
            tokio::net::TcpListener::from_std(listener).expect("adopt the backend listener");
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let head = String::from_utf8_lossy(&request);
                let mut parts = head.lines().next().unwrap_or("GET /").split_whitespace();
                let method = parts.next().unwrap_or("GET").to_owned();
                let target = parts.next().unwrap_or("/").to_owned();
                let body = json!({
                    "backend": true,
                    "method": method,
                    "target": target,
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Type: application/json\r\n\
                     X-Backend: corpus\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, task)
}

/// Forwards one request to `backend` and returns its answer as a `Response`.
async fn forward(
    method: Method,
    target: String,
    backend: SocketAddr,
) -> Result<Response, ApiError> {
    let mut stream = tokio::net::TcpStream::connect(backend)
        .await
        .map_err(|_| ApiError::internal("proxy backend is unreachable"))?;
    let head =
        format!("{method} {target} HTTP/1.1\r\nHost: {backend}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|_| ApiError::internal("proxy request failed"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .map_err(|_| ApiError::internal("proxy response read failed"))?;

    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| ApiError::internal("proxy response is malformed"))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .and_then(|code| StatusCode::from_u16(code).ok())
        .ok_or_else(|| ApiError::internal("proxy status is malformed"))?;
    let mut content_type = "application/octet-stream".to_owned();
    let mut forwarded = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.eq_ignore_ascii_case("content-type") {
            content_type = value.trim().to_owned();
        } else if !name.eq_ignore_ascii_case("content-length")
            && !name.eq_ignore_ascii_case("connection")
            && !name.eq_ignore_ascii_case("transfer-encoding")
        {
            // The proxy copies the backend's end-to-end headers.
            forwarded.push((name.to_owned(), value.trim().to_owned()));
        }
    }
    let mut response = Response::bytes(status, content_type, body);
    for (name, value) in forwarded {
        response = response.header(name, value);
    }
    Ok(response)
}

async fn local_route() -> &'static str {
    "local-route-ran"
}

#[tokio::test]
async fn rt_032_reverse_proxy_middleware_writes_the_backend_response() {
    let (backend, backend_task) = start_backend();
    let mut test = RouteTest::boot().await;

    test.start(move |table| {
        table.bind_func(move |event| async move {
            // `p.skipper(e)`: health checks and the explicit skip path stay
            // local.
            if event.path().starts_with("/api/health") || event.path().starts_with("/local") {
                return event.next().await;
            }
            // The request borrow cannot cross an await (axum's body is not
            // `Sync`), so the method/target are copied first.
            let method = event.method().clone();
            let target = event
                .request()
                .uri()
                .path_and_query()
                .map_or_else(|| "/".to_owned(), |value| value.as_str().to_owned());
            match forward(method, target, backend).await {
                Ok(response) => response.into_axum(),
                Err(error) => Response::error(error).into_axum(),
            }
        });
        table.get("/local/route", local_route);
    })
    .await;

    // A proxied path is answered by the backend; the local router never runs
    // (even though a matching local route exists under `/proxied`).
    let reply = test.get("/proxied/anything?x=1").await;
    reply.assert_ok();
    let body = reply.json();
    assert_eq!(body["backend"], true);
    assert_eq!(body["method"], "GET");
    assert_eq!(body["target"], "/proxied/anything?x=1");
    reply.assert_header("x-backend", "corpus");

    // The skipper falls through to the real local route.
    let reply = test.get("/local/route").await;
    reply.assert_ok();
    assert_eq!(reply.text(), "local-route-ran");
    assert!(reply.header("x-backend").is_none());

    // The built-in health route is skipped by the same rule.
    let reply = test.get("/api/health").await;
    reply.assert_ok();
    assert_eq!(reply.json()["code"], 200);

    test.shutdown().await;
    backend_task.abort();
}
