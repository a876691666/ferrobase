//! PocketBase-compatible global request body limit (`pbBodyLimit`).
//!
//! These tests drive the real router (no socket) through the 32 MiB boundary on
//! several route families and assert the wire-visible contract captured from
//! the Go oracle:
//!
//! * `32 MiB - 1` and exactly `32 MiB` reach the handler (validation semantics
//!   unchanged: 400 for malformed JSON, 200 for bodyless GETs, ...),
//! * `32 MiB + 1` is rejected by the global middleware with Go's
//!   `{"data":{},"message":"Request entity too large.","status":413}` envelope
//!   (62 bytes) and `Connection: close`,
//! * routes that rebind/unbind `pbBodyLimit` keep their own limits: record
//!   create/update add the collection's file/JSON/editor field sizes, batch and
//!   backup upload are unlimited,
//! * a body without `Content-Length` (chunked) is limited while streaming.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use ferrobase_api::router;
use ferrobase_core::{App, Config};
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

const LIMIT: usize = 32 * 1024 * 1024;
/// Exact Go response bytes (`router.NewApiError(413, "Request entity too large", nil)`).
const GO_413_BODY: &str = r#"{"data":{},"message":"Request entity too large.","status":413}"#;

fn unique_dir(label: &str) -> std::path::PathBuf {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-body-limit-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

/// Builds a router whose public directory serves `/` (a static route that never
/// reads the request body, so the limit must come from the global middleware).
async fn static_router() -> Router {
    let dir = unique_dir("static");
    let public = dir.join("pb_public");
    std::fs::create_dir_all(&public).expect("create public dir");
    std::fs::write(
        public.join("index.html"),
        "<!doctype html><title>spa</title>",
    )
    .expect("write index");

    let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true).with_public_dir(&public);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap");
    router(Arc::new(app))
}

async fn router_with_collection(collection_config: impl FnOnce(&mut Collection)) -> Router {
    router_with_collection_and_rule(collection_config, None).await
}

async fn router_with_collection_and_rule(
    collection_config: impl FnOnce(&mut Collection),
    create_rule: Option<&str>,
) -> Router {
    let data_dir = unique_dir("collection");
    let config = Config::new(&data_dir, "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap");

    let mut collection = Collection::new_base("probe");
    collection_config(&mut collection);
    collection.create_rule = create_rule.map(str::to_owned);
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");
    router(Arc::new(app))
}

async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    content_length: Option<u64>,
    body: Body,
) -> Response {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(length) = content_length {
        builder = builder.header(header::CONTENT_LENGTH, length);
    }
    router
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response")
}

/// Sends `size` bytes of an incompressible-ish payload with an explicit
/// `Content-Length` (what hyper would derive on the wire).
async fn send_sized(router: &Router, method: Method, uri: &str, size: usize) -> Response {
    let payload = Bytes::from(vec![b'x'; size]);
    send(router, method, uri, Some(size as u64), Body::from(payload)).await
}

async fn body_bytes(response: Response) -> Bytes {
    response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
}

async fn body_json(response: Response) -> serde_json::Value {
    serde_json::from_slice(&body_bytes(response).await).expect("json body")
}

async fn assert_go_413(response: Response) {
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "application/json"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONNECTION)
            .unwrap()
            .to_str()
            .unwrap(),
        "close"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap(),
        GO_413_BODY.len().to_string()
    );
    // Security headers are applied by the outer middleware, like Go's
    // `securityHeaders` which runs before `pbBodyLimit`.
    assert_eq!(
        response
            .headers()
            .get("x-content-type-options")
            .unwrap()
            .to_str()
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        body_bytes(response).await,
        Bytes::from_static(GO_413_BODY.as_bytes())
    );
}

#[tokio::test]
async fn boundary_bodies_keep_handler_semantics_and_reject_at_plus_one() {
    let router = static_router().await;
    let payload = Bytes::from(vec![b'x'; LIMIT + 1]);

    // `POST /api/realtime` parses the body: malformed JSON is the generic 400
    // both below and exactly at the limit (the defect's 400-vs-413 case).
    for size in [LIMIT - 1, LIMIT] {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/realtime")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, size as u64)
            .body(Body::from(payload.slice(..size)))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "size {size}");
        assert_eq!(
            body_json(response).await,
            json!({
                "status": 400,
                "message": "Something went wrong while processing your request.",
                "data": {},
            }),
            "size {size}"
        );
    }
    let response = send(
        &router,
        Method::POST,
        "/api/realtime",
        Some((LIMIT + 1) as u64),
        Body::from(payload.clone()),
    )
    .await;
    assert_go_413(response).await;

    // A bodyless handler (health) never executes for an oversized body.
    for size in [LIMIT - 1, LIMIT] {
        let response = send_sized(&router, Method::GET, "/api/health", size).await;
        assert_eq!(response.status(), StatusCode::OK, "size {size}");
    }
    let response = send(
        &router,
        Method::GET,
        "/api/health",
        Some((LIMIT + 1) as u64),
        Body::from(payload),
    )
    .await;
    assert_go_413(response).await;
}

#[tokio::test]
async fn static_routes_are_limited_like_go() {
    let router = static_router().await;
    for size in [LIMIT - 1, LIMIT] {
        let response = send_sized(&router, Method::GET, "/", size).await;
        assert_eq!(response.status(), StatusCode::OK, "size {size}");
        assert_eq!(
            body_bytes(response).await,
            Bytes::from_static(b"<!doctype html><title>spa</title>")
        );
    }
    // No body is read by the static handler, so the limit is enforced from the
    // declared length alone.
    let response = send(
        &router,
        Method::GET,
        "/",
        Some((LIMIT + 1) as u64),
        Body::empty(),
    )
    .await;
    assert_go_413(response).await;
}

/// Go's `net/http` suppresses the body of a `HEAD` response, and because no
/// body is written it also omits `Content-Length`. Axum's `Json` response
/// would otherwise advertise the 62-byte 413 envelope.
#[tokio::test]
async fn head_413_omits_content_length() {
    let router = static_router().await;
    let response = send_sized(&router, Method::HEAD, "/api/settings", LIMIT + 1).await;

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "application/json"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONNECTION)
            .unwrap()
            .to_str()
            .unwrap(),
        "close"
    );
    assert!(
        response.headers().get(header::CONTENT_LENGTH).is_none(),
        "HEAD 413 must not advertise the suppressed body: {:?}",
        response.headers()
    );
}

#[tokio::test]
async fn declared_oversize_is_rejected_before_the_body_is_read() {
    let router = static_router().await;
    for (method, uri) in [
        (Method::POST, "/api/realtime"),
        (Method::POST, "/api/collections"),
        (Method::PUT, "/api/collections/import"),
        (Method::GET, "/api/files/collection/record/file.txt"),
        (Method::POST, "/api/files/token"),
    ] {
        // The body is empty; only the declared length is oversized. A handler
        // that ran would not return the 413 envelope.
        let response = send(
            &router,
            method.clone(),
            uri,
            Some((LIMIT + 1) as u64),
            Body::empty(),
        )
        .await;
        assert_go_413(response).await;
    }
}

#[tokio::test]
async fn record_create_uses_the_collection_dynamic_limit() {
    let router = router_with_collection(|collection| {
        // Go's `FileField.CalculateMaxBodySize` adds maxSize * maxSelect; the
        // default is 5 MiB for a single file, so the route's limit is 37 MiB.
        collection.add_field(Field::file("doc", 0));
    })
    .await;

    let payload = Bytes::from(vec![b'x'; LIMIT + 1]);
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/collections/probe/records")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, (LIMIT + 1) as u64)
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    // Past the global 32 MiB but below the 37 MiB dynamic limit: the handler
    // reads the body and reports its malformed JSON (Go does the same).
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(response).await,
        json!({
            "status": 400,
            "message": "Something went wrong while processing your request.",
            "data": {},
        })
    );

    // One byte past 37 MiB is rejected by the route's middleware.
    let response = send(
        &router,
        Method::POST,
        "/api/collections/probe/records",
        Some((37 * 1024 * 1024 + 1) as u64),
        Body::empty(),
    )
    .await;
    assert_go_413(response).await;

    // A missing collection is a 404 before the limit applies (Go's
    // `dynamicCollectionBodyLimit` looks the collection up first).
    let response = send(
        &router,
        Method::POST,
        "/api/collections/missing/records",
        Some((LIMIT + 1) as u64),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await,
        json!({
            "status": 404,
            "message": "Missing or invalid collection context.",
            "data": {},
        })
    );
}

/// Regression guard for axum's extractor body limit: `Multipart` falls back to
/// its built-in 2 MB default when no `DefaultBodyLimit` extension is present, so
/// a multi-megabyte file upload would fail with a generic 400 even though the
/// route's real limit is larger. The global middleware must be the only limit.
#[tokio::test]
async fn multipart_upload_above_axums_default_limit_still_succeeds() {
    let router = router_with_collection_and_rule(
        |collection| collection.add_field(Field::file("doc", 0)),
        Some(""),
    )
    .await;

    const FILE_SIZE: usize = 4 * 1024 * 1024;
    let boundary = "----ferrobase-body-limit-test";
    let mut body = Vec::with_capacity(FILE_SIZE + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"big.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend(std::iter::repeat_n(b'\0', FILE_SIZE));
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/collections/probe/records")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header(header::CONTENT_LENGTH, body.len() as u64)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert!(
        json["doc"]
            .as_str()
            .is_some_and(|name| name.ends_with(".bin")),
        "uploaded file missing from {json}"
    );
}

#[tokio::test]
async fn batch_and_backup_upload_are_exempt_from_the_global_limit() {
    let router = static_router().await;

    let response = send(
        &router,
        Method::POST,
        "/api/batch",
        Some((LIMIT + 1) as u64),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(response).await,
        json!({
            "status": 403,
            "message": "Batch requests are not allowed.",
            "data": {},
        })
    );

    let response = send(
        &router,
        Method::POST,
        "/api/backups/upload",
        Some((40 * 1024 * 1024) as u64),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        body_json(response).await,
        json!({
            "status": 401,
            "message": "The request requires valid record authorization token.",
            "data": {},
        })
    );
}

fn chunked_body(chunk_size: usize, total: usize) -> Body {
    let chunks: Vec<Result<Bytes, std::io::Error>> = (0..total)
        .step_by(chunk_size)
        .map(|offset| {
            let length = chunk_size.min(total - offset);
            Ok(Bytes::from(vec![b' '; length]))
        })
        .collect();
    Body::from_stream(futures_util::stream::iter(chunks))
}

#[tokio::test]
async fn streamed_body_over_the_limit_is_413_and_small_remainder_keeps_the_connection() {
    let router = static_router().await;
    // No Content-Length: the limit must trip while streaming. The remainder
    // (one byte) fits Go's 256 KiB drain budget, so no `Connection: close`.
    // `/api/realtime` parses its unauthenticated body before any auth check, so
    // the bytes are actually read.
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/realtime")
        .header(header::CONTENT_TYPE, "application/json")
        .body(chunked_body(1024 * 1024, LIMIT + 1))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(response.headers().get(header::CONNECTION).is_none());
    assert_eq!(
        body_bytes(response).await,
        Bytes::from_static(GO_413_BODY.as_bytes())
    );
}

#[tokio::test]
async fn streamed_body_with_large_remainder_closes_the_connection() {
    let router = static_router().await;
    // 1 MiB past the limit: more than Go's `maxPostHandlerReadBytes`, so the
    // connection cannot be reused and the response says so.
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/realtime")
        .header(header::CONTENT_TYPE, "application/json")
        .body(chunked_body(1024 * 1024, LIMIT + 1024 * 1024))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(response.headers().get(header::CONNECTION).unwrap(), "close");
}
