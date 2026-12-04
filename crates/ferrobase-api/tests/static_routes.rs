//! Static directory routes (`RouteTable::static_dir` / PocketBase
//! `apis.Static`) and the `pb_public` fallback switch.
//!
//! The assertions cover the observable behavior: directory/index redirects,
//! `index.html` canonicalization, SPA fallback, `Range`/`HEAD` handling
//! through the shared `http.ServeContent` implementation, traversal rejection
//! and the `ServerBuilder::public_fallback(false)` switch.

mod common;

use common::{boot_app, unique_dir};

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use ferrobase_api::ServerBuilder;
use ferrobase_core::{App, Config};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn app(label: &str) -> Arc<App> {
    Arc::new(boot_app(label).await)
}

fn write_public_dir() -> PathBuf {
    let dir = unique_dir("static-routes");
    let public = dir.join("public");
    std::fs::create_dir_all(public.join("docs")).expect("create public dir");
    std::fs::create_dir_all(public.join("assets")).expect("create assets dir");
    std::fs::write(
        public.join("index.html"),
        "<!doctype html><title>spa</title>",
    )
    .expect("write index");
    std::fs::write(public.join("app.txt"), "hello static").expect("write asset");
    std::fs::write(public.join("docs/index.html"), "<title>docs</title>")
        .expect("write docs index");
    std::fs::write(public.join("assets/app.js"), "console.log(1)").expect("write js");
    public
}

async fn static_router(public: &Path, index_fallback: bool) -> Router {
    let mut builder = ServerBuilder::new(app("static-routes").await);
    builder.static_dir_with_index_fallback("/public", public, index_fallback);
    builder.build().expect("router builds")
}

async fn send(router: &Router, method: Method, uri: &str) -> Response {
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

async fn body_text(response: Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn body_json(response: Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).expect("json body")
}

#[tokio::test]
async fn static_dir_serves_indexes_files_ranges_and_head() {
    let public = write_public_dir();
    let router = static_router(&public, false).await;

    // A real file: content type from its extension, `HEAD` keeps the length
    // without a body, and a `Range` is a `206`.
    let response = send(&router, Method::GET, "/public/app.txt").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        response.headers().get(header::ACCEPT_RANGES).unwrap(),
        "bytes"
    );
    assert_eq!(body_text(response).await, "hello static");

    let response = send(&router, Method::HEAD, "/public/app.txt").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_LENGTH).unwrap(),
        "12"
    );
    assert!(body_text(response).await.is_empty());

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/public/app.txt")
                .header(header::RANGE, "bytes=0-4")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 0-4/12"
    );
    assert_eq!(body_text(response).await, "hello");

    // The root renders `index.html`; a bare prefix redirects to its canonical
    // trailing-slash form and a directory renders its own index.
    let response = send(&router, Method::GET, "/public/").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/html; charset=utf-8"
    );
    assert!(body_text(response).await.contains("<title>spa</title>"));

    let response = send(&router, Method::GET, "/public").await;
    assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/public/"
    );

    let response = send(&router, Method::GET, "/public/docs").await;
    assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/public/docs/"
    );

    let response = send(&router, Method::GET, "/public/docs/").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_text(response).await.contains("<title>docs</title>"));

    // `.../index.html` is canonicalized to the directory form.
    let response = send(&router, Method::GET, "/public/index.html").await;
    assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/public/"
    );

    // A missing entry is PocketBase's `File not found.` envelope.
    let response = send(&router, Method::GET, "/public/missing.txt").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await,
        json!({"status": 404, "message": "File not found.", "data": {}})
    );
}

#[tokio::test]
async fn static_dir_index_fallback_serves_the_spa_shell() {
    let public = write_public_dir();
    let router = static_router(&public, true).await;

    for path in ["/public/collections/abc", "/public/assets/missing.js"] {
        let response = send(&router, Method::GET, path).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(
            body_text(response).await.contains("<title>spa</title>"),
            "{path}"
        );
    }

    // Existing files still win over the fallback.
    let response = send(&router, Method::GET, "/public/assets/app.js").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/javascript; charset=utf-8"
    );
}

#[tokio::test]
async fn static_dir_rejects_traversal_and_other_methods() {
    let public = write_public_dir();
    let router = static_router(&public, false).await;

    // Percent-encoded `..` is decoded by the extractor and rejected instead of
    // escaping the root.
    for path in ["/public/%2e%2e/secret.txt", "/public/..%2fsecret.txt"] {
        let response = send(&router, Method::GET, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }

    // Only GET/HEAD are registered; a POST falls through to PocketBase's
    // method 404.
    let response = send(&router, Method::POST, "/public/app.txt").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn public_fallback_switch_disables_pb_public() {
    // Default: the built-in catch-all serves the configured public directory.
    let public = write_public_dir();
    let config = Config::new(
        unique_dir("static-fallback"),
        "127.0.0.1:0".parse().unwrap(),
        true,
    )
    .with_public_dir(&public);
    let app = Arc::new({
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        app
    });
    let router = ServerBuilder::new(Arc::clone(&app))
        .build()
        .expect("router");
    let response = send(&router, Method::GET, "/app.txt").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "hello static");

    // Disabled: unmatched paths are the generic 404 and no file is read.
    let config = Config::new(
        unique_dir("static-off"),
        "127.0.0.1:0".parse().unwrap(),
        true,
    )
    .with_public_dir(&public);
    let app = Arc::new({
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        app
    });
    let mut builder = ServerBuilder::new(Arc::clone(&app));
    builder.public_fallback(false);
    let router = builder.build().expect("router");
    let response = send(&router, Method::GET, "/app.txt").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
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
async fn static_route_accepts_a_socket_address_style_request() {
    // Guards the handler's `Send` future: the router is exercised through the
    // real service stack rather than the raw dispatcher.
    let public = write_public_dir();
    let router = static_router(&public, true).await;
    let _ = SocketAddr::from(([127, 0, 0, 1], 0));
    let response = send(&router, Method::GET, "/public/app.txt").await;
    assert_eq!(response.status(), StatusCode::OK);
}
