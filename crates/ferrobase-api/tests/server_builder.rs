//! P0 coverage for the embedder-facing [`ServerBuilder`] / [`RouteTable`].
//!
//! These tests build the real router (built-in routes + middleware stack) and
//! drive it through `tower::ServiceExt`, so they verify behavior rather than
//! only the data model:
//!
//! * custom `GET`/`POST` routes and group prefixes are mounted,
//! * explicit `RouteAuth` policies are enforced,
//! * duplicate/wildcard/reserved conflicts return `BuildError` (never panic),
//! * a custom fallback has the lowest priority,
//! * custom routes inherit the global CORS/security/body-limit layers.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response as AxumResponse;
use ferrobase_api::router_with_custom;
use ferrobase_api::server::{
    BuildError, Response, RouteAuth, RouteContext, RouteTable, ServerBuilder,
};
use ferrobase_core::{App, Config};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// PocketBase's global body limit.
const BODY_LIMIT: usize = 32 * 1024 * 1024;

fn unique_dir(label: &str) -> std::path::PathBuf {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-server-builder-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

async fn test_app(label: &str) -> Arc<App> {
    let dir = unique_dir(label);
    let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap");
    Arc::new(app)
}

async fn router_with(configure: impl FnOnce(&mut RouteTable)) -> Router {
    let app = test_app("router").await;
    router_with_custom(app, configure).expect("router should build")
}

async fn send(router: &Router, method: Method, uri: &str) -> AxumResponse {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response")
}

async fn body_text(response: AxumResponse) -> String {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn body_json(response: AxumResponse) -> Value {
    serde_json::from_str(&body_text(response).await).expect("json body")
}

async fn ping() -> &'static str {
    "pong"
}

async fn created() -> (StatusCode, &'static str) {
    (StatusCode::CREATED, "created")
}

async fn fallback() -> (StatusCode, &'static str) {
    (StatusCode::IM_A_TEAPOT, "fallback")
}

async fn context_echo(context: RouteContext) -> Response {
    Response::json(json!({
        "path": context.path(),
        "method": context.method().as_str(),
        "id": context.path_param("id"),
        "authenticated": context.auth().is_some(),
    }))
}

#[tokio::test]
async fn custom_get_and_post_are_mounted() {
    let router = router_with(|table| {
        table.get("/custom/ping", ping).named("custom_ping");
        table.post("/custom/create", created);
    })
    .await;

    let response = send(&router, Method::GET, "/custom/ping").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "pong");

    let response = send(&router, Method::POST, "/custom/create").await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(body_text(response).await, "created");

    // The built-in surface is still mounted next to the custom routes.
    let response = send(&router, Method::GET, "/api/health").await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn groups_prefix_and_nest_routes() {
    let router = router_with(|table| {
        let mut api = table.group("/custom");
        api.get("/ping", ping);
        let mut nested = api.group("/v1");
        nested.post("/echo", created);
    })
    .await;

    let response = send(&router, Method::GET, "/custom/ping").await;
    assert_eq!(response.status(), StatusCode::OK);

    let response = send(&router, Method::POST, "/custom/v1/echo").await;
    assert_eq!(response.status(), StatusCode::CREATED);

    let response = send(&router, Method::GET, "/custom/v1/echo").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn route_context_exposes_path_params_and_auth() {
    let router = router_with(|table| {
        table.get("/custom/authored/{id}", context_echo);
    })
    .await;

    let response = send(&router, Method::GET, "/custom/authored/42").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({
            "path": "/custom/authored/42",
            "method": "GET",
            "id": "42",
            "authenticated": false,
        })
    );
}

#[tokio::test]
async fn explicit_auth_policies_are_enforced_and_reported() {
    let app = test_app("auth").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().get("/custom/open", ping);
    builder
        .route_table()
        .get("/custom/record", ping)
        .with_auth(RouteAuth::Record);
    builder
        .route_table()
        .get("/custom/admin", ping)
        .with_auth(RouteAuth::Superuser);

    let manifest = builder.manifest();
    assert_eq!(
        manifest
            .find(&Method::GET, "/custom/open")
            .expect("open entry")
            .auth,
        RouteAuth::None
    );
    assert_eq!(
        manifest
            .find(&Method::GET, "/custom/record")
            .expect("record entry")
            .auth,
        RouteAuth::Record
    );
    assert_eq!(
        manifest
            .find(&Method::GET, "/custom/admin")
            .expect("admin entry")
            .auth,
        RouteAuth::Superuser
    );
    assert!(
        manifest
            .find(&Method::GET, "/api/health")
            .expect("builtin entry")
            .builtin
    );

    let router = builder.build().expect("router should build");

    let response = send(&router, Method::GET, "/custom/open").await;
    assert_eq!(response.status(), StatusCode::OK);

    let response = send(&router, Method::GET, "/custom/record").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        body_json(response).await,
        json!({
            "status": 401,
            "message": "The request requires valid record authorization token.",
            "data": {},
        })
    );

    let response = send(&router, Method::GET, "/custom/admin").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn duplicate_route_returns_build_error_not_panic() {
    let app = test_app("duplicate").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().get("/custom/dup", ping);
    builder.route_table().get("/custom/dup", ping);

    let error = builder.build().expect_err("duplicate route must fail");
    assert_eq!(
        error,
        BuildError::DuplicateRoute {
            method: "GET".to_owned(),
            path: "/custom/dup".to_owned(),
        }
    );
}

#[tokio::test]
async fn wildcard_name_mismatch_returns_build_error() {
    let app = test_app("wildcard").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().get("/custom/{id}", ping);
    builder.route_table().post("/custom/{name}", created);

    let error = builder.build().expect_err("wildcard mismatch must fail");
    assert!(matches!(error, BuildError::WildcardNameMismatch { .. }));
}

#[tokio::test]
async fn reserved_paths_are_rejected() {
    // Explicit reservation.
    let app = test_app("reserved-explicit").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().reserve("/internal");
    builder.route_table().get("/internal/secret", ping);
    let error = builder.build().expect_err("reserved path must fail");
    assert!(matches!(error, BuildError::ReservedPath { .. }));

    // Built-in API paths are reserved automatically by the server builder.
    let app = test_app("reserved-builtin").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().get("/api/health", ping);
    let error = builder.build().expect_err("builtin path must be reserved");
    assert!(matches!(error, BuildError::ReservedPath { .. }));
}

#[tokio::test]
async fn custom_fallback_has_the_lowest_priority() {
    let router = router_with(|table| {
        table.get("/custom/hit", ping);
        table.fallback(fallback);
    })
    .await;

    let response = send(&router, Method::GET, "/custom/hit").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "pong");

    let response = send(&router, Method::GET, "/custom/miss").await;
    assert_eq!(response.status(), StatusCode::IM_A_TEAPOT);
    assert_eq!(body_text(response).await, "fallback");
}

#[tokio::test]
async fn unsupported_method_on_custom_route_uses_pocketbase_404() {
    let router = router_with(|table| {
        table.get("/custom/get-only", ping);
    })
    .await;

    let response = send(&router, Method::POST, "/custom/get-only").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response.headers().get(header::ALLOW).is_none());
    assert_eq!(
        body_json(response).await,
        json!({
            "status": 404,
            "message": "The requested resource wasn't found.",
            "data": {},
        })
    );
}

#[tokio::test]
async fn custom_routes_receive_global_layers() {
    let router = router_with(|table| {
        table.get("/custom/layered", ping);
    })
    .await;

    // CORS + security headers (the same layers the built-in routes receive).
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/custom/layered")
                .header(header::ORIGIN, "http://example.com")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .expect("CORS header"),
        "*"
    );
    assert_eq!(
        response.headers().get(header::VARY).expect("Vary"),
        "Origin"
    );
    assert_eq!(
        response
            .headers()
            .get("x-content-type-options")
            .expect("security header"),
        "nosniff"
    );
    assert_eq!(
        response
            .headers()
            .get("x-frame-options")
            .expect("frame header"),
        "SAMEORIGIN"
    );

    // CORS preflight short-circuits before the route, like the built-in routes.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/custom/layered")
                .header(header::ORIGIN, "http://example.com")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .expect("methods"),
        "GET,HEAD,PUT,PATCH,POST,DELETE"
    );

    // Global 32 MiB body limit: a declared oversized Content-Length is rejected
    // before the method router/handler runs.
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/custom/layered")
                .header(header::CONTENT_LENGTH, BODY_LIMIT + 1)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        body_json(response).await,
        json!({
            "status": 413,
            "message": "Request entity too large.",
            "data": {},
        })
    );
}
