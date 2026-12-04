//! rt-023 — a per-route request body limit (`apis.BodyLimit`).
//!
//! source: pocketbase/pocketbase
//!         https://github.com/pocketbase/pocketbase (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//!         apis/middlewares_body_limit.go#L21-L40
//! go: `BodyLimit(limitBytes)` returns a route middleware: a declared body over
//!     the limit is rejected with the 413 envelope "Request entity too large.";
//!     the bind helpers also stop streaming at the limit; `limitBytes <= 0`
//!     removes the route limit.
//!
//! Ferrobase maps it to `Route::body_limit`, which the dispatcher enforces
//! before the handler (declared `Content-Length`) and again while
//! `RouteContext::bytes` collects the body.

use super::*;

/// Echoes the collected body, proving the handler only runs within the limit.
async fn echo_body(mut context: RouteContext) -> Result<Response, ApiError> {
    let body = context.bytes().await?;
    Ok(Response::bytes(
        StatusCode::OK,
        "application/octet-stream",
        body,
    ))
}

// id: rt-023
#[tokio::test]
async fn rt_023_per_route_body_limit_returns_413() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table.post("/api/upload", echo_body).body_limit(16);
    })
    .await;

    // At the limit the handler still runs and sees the exact bytes.
    let reply = test
        .send_raw(
            Method::POST,
            "/api/upload",
            b"0123456789abcdef".to_vec(),
            &[("content-type", "application/octet-stream")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.body, b"0123456789abcdef");

    // One byte over the limit: the PocketBase 413 envelope, not an axum
    // plain-text rejection.
    let reply = test
        .send_raw(
            Method::POST,
            "/api/upload",
            b"0123456789abcdefg".to_vec(),
            &[("content-type", "application/octet-stream")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        reply.json(),
        json!({
            "status": 413,
            "message": "Request entity too large.",
            "data": {},
        })
    );

    test.shutdown().await;
}
