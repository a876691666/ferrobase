//! Router and M0 endpoints.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use ferrobase_core::App;
use serde::Serialize;
use serde_json::{Value, json};

use crate::error::ApiError;

/// Builds the application router.
///
/// M0 exposes `/api/health`; the fallback, CORS and security headers match
/// PocketBase's defaults so the later route groups can be mounted unchanged.
pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/api/health", get(health).options(preflight))
        .fallback(not_found)
        .layer(middleware::from_fn(security_headers))
        .layer(middleware::from_fn(cors))
        .with_state(app)
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    message: &'static str,
    code: u16,
    data: Value,
}

/// `GET /api/health`
///
/// For guests/superusers without a valid token PocketBase returns
/// `{"code":200,"message":"API is healthy.","data":{}}`. The superuser-only
/// `canBackup`/`realIP` fields are implemented with auth in M3.
async fn health(State(_app): State<Arc<App>>) -> Response {
    (
        StatusCode::OK,
        Json(HealthResponse {
            message: "API is healthy.",
            code: 200,
            data: json!({}),
        }),
    )
        .into_response()
}

/// Explicit OPTIONS handler: without it Axum's `MethodRouter` appends an
/// `Allow` header to the CORS preflight response, which PocketBase does not send.
async fn preflight() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// PocketBase's catch-all 404 envelope (`ErrFileNotFound`).
async fn not_found() -> Response {
    ApiError::file_not_found().into_response()
}

/// PocketBase's default CORS middleware (`apis/middlewares_cors.go`).
///
/// Defaults: allow `*`, methods `GET,HEAD,PUT,PATCH,POST,DELETE`, no
/// credentials. `Vary: Origin` is added to every response, and preflight
/// requests terminate with `204 No Content` without running the inner chain.
async fn cors(request: Request, next: Next) -> Response {
    let origin = request.headers().get(header::ORIGIN).cloned();
    let requested_headers = request
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .cloned();
    let preflight = request.method() == Method::OPTIONS;

    let mut response = if preflight {
        Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .expect("static response")
    } else {
        next.run(request).await
    };

    let headers = response.headers_mut();
    headers.append(header::VARY, HeaderValue::from_static("Origin"));

    if origin.is_some() {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );

        if preflight {
            // Axum's method router adds `Allow` to OPTIONS responses; PocketBase
            // returns a bare 204 for CORS preflight, so drop it.
            headers.remove(header::ALLOW);
            headers.append(
                header::VARY,
                HeaderValue::from_static("Access-Control-Request-Method"),
            );
            headers.append(
                header::VARY,
                HeaderValue::from_static("Access-Control-Request-Headers"),
            );
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET,HEAD,PUT,PATCH,POST,DELETE"),
            );
            if let Some(value) = requested_headers {
                headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, value);
            }
        }
    }

    response
}

/// PocketBase's default security headers (`apis/middlewares.go`).
async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();

    headers.insert(
        "x-xss-protection",
        HeaderValue::from_static("1; mode=block"),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );

    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn test_router() -> Router {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        router(Arc::new(app))
    }

    async fn body_json(response: Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[tokio::test]
    async fn health_contract() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        assert_eq!(
            response.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(
            body_json(response).await,
            json!({"code": 200, "message": "API is healthy.", "data": {}})
        );
    }

    #[tokio::test]
    async fn unknown_route_matches_pocketbase_404() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .uri("/api/does-not-exist")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(response).await,
            json!({
                "status": 404,
                "message": "File not found.",
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn cors_adds_vary_and_wildcard_origin() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header(header::ORIGIN, "http://example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        assert_eq!(response.headers().get(header::VARY).unwrap(), "Origin");
    }

    #[tokio::test]
    async fn cors_preflight_returns_204_without_inner_chain() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/health")
                    .header(header::ORIGIN, "http://example.com")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .unwrap(),
            "GET,HEAD,PUT,PATCH,POST,DELETE"
        );
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                .unwrap(),
            "authorization"
        );
        assert!(response.headers().get(header::ALLOW).is_none());
    }
}
