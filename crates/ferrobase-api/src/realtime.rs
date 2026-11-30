//! `/api/realtime` SSE connect and subscription endpoints.

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_realtime::{
    BrokerError, CLIENT_IP_METADATA_KEY, Client, OAUTH2_SUBSCRIPTION_IP_METADATA_KEY, OAUTH2_TOPIC,
    RealtimeSse, SubscribeForm, ValidationError, sse_response_headers,
};
use serde_json::json;

use crate::auth::AuthContext;
use crate::error::ApiError;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Dispatches GET (SSE), POST (subscribe) and OPTIONS.
pub(crate) async fn dispatch(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::GET => connect(State(app), request).await,
        Method::POST => subscribe(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

async fn connect(State(app): State<Arc<App>>, request: Request) -> Response {
    let client = Arc::new(Client::new());
    // PocketBase stores the connection IP so the OAuth2 redirect relay can
    // compare it with the redirect request IP.
    if let Some(ip) = crate::request_log::client_ip(&app, &request) {
        client.set_metadata(CLIENT_IP_METADATA_KEY, serde_json::json!(ip));
    }
    if let Some(auth) = request.extensions().get::<AuthContext>() {
        client.set_auth_id(Some(auth.record.id.clone()));
        client.set_metadata("fbSuperuser", serde_json::json!(auth.record.is_superuser()));
        client.set_metadata(
            "fbAuthCollection",
            serde_json::json!(auth.record.collection_id),
        );
    }

    match RealtimeSse::connect(app.realtime_broker(), client) {
        Ok(stream) => {
            let mut response = Response::new(stream.into_body());
            *response.status_mut() = StatusCode::OK;
            *response.headers_mut() = sse_response_headers();
            response
        }
        Err(error) => {
            tracing::error!(%error, "failed to initialize realtime SSE stream");
            ApiError::internal("Failed to initialize SSE connection.").into_response()
        }
    }
}

async fn subscribe(State(app): State<Arc<App>>, request: Request) -> Response {
    let auth_id = request
        .extensions()
        .get::<AuthContext>()
        .map(|auth| auth.record.id.clone());
    // Captured before the request body is consumed.
    let client_ip = crate::request_log::client_ip(&app, &request);
    let body = match to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => return bad_request().into_response(),
    };

    let form = match SubscribeForm::from_json(&body) {
        Ok(form) => form,
        Err(_) => return bad_request().into_response(),
    };

    let validated = match form.into_validated() {
        Ok(form) => form,
        Err(error) => return validation_error(error).into_response(),
    };

    // Store the IP of the first `@oauth2` subscription request so the redirect
    // relay can fall back to it when the connection IP changed (PocketBase
    // `realtimeSetSubscriptions`).
    let subscriptions = validated.subscriptions().to_vec();
    if subscriptions.len() == 1
        && subscriptions[0] == OAUTH2_TOPIC
        && let Ok(client) = app.realtime_broker().client_by_id(validated.client_id())
        && client.subscription_count() == 0
        && let Some(ip) = client_ip
    {
        client.set_metadata(OAUTH2_SUBSCRIPTION_IP_METADATA_KEY, json!(ip));
    }

    match app.realtime_broker().update_subscriptions(
        validated.client_id(),
        validated.subscriptions(),
        auth_id,
    ) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(BrokerError::ClientNotFound { .. }) => ApiError::new(
            StatusCode::NOT_FOUND,
            "Missing or invalid client id.",
            json!({}),
        )
        .into_response(),
        Err(BrokerError::AuthMismatch) => {
            ApiError::forbidden("The current and the previous request authorization don't match.")
                .into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "realtime subscription update failed");
            ApiError::internal("Something went wrong while processing your request.")
                .into_response()
        }
    }
}

fn bad_request() -> ApiError {
    ApiError::bad_request("Something went wrong while processing your request.")
}

fn validation_error(error: ValidationError) -> ApiError {
    let (message, field_message) = match &error {
        ValidationError::ClientIdRequired => ("Cannot be blank.", None),
        ValidationError::ClientIdTooLong { .. } => (
            "Must be between 1 and 255 in length.",
            Some(("clientId", None)),
        ),
        ValidationError::TooManySubscriptions { .. } => (
            "Must be between 0 and 1000 in length.",
            Some(("subscriptions", None)),
        ),
        ValidationError::SubscriptionTooLong { index, .. } => (
            "Must be between 0 and 2500 in length.",
            Some(("subscriptions", Some(*index))),
        ),
    };

    let field = error.field();
    let code = error.code();
    let mut data = serde_json::Map::new();

    match field_message {
        Some((_, Some(index))) => {
            data.insert(
                field.to_owned(),
                json!({ index.to_string(): { "code": code, "message": message } }),
            );
        }
        _ => {
            data.insert(
                field.to_owned(),
                json!({ "code": code, "message": message }),
            );
        }
    }

    ApiError::new(
        StatusCode::BAD_REQUEST,
        "Something went wrong while processing your request.",
        serde_json::Value::Object(data),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use crate::router;

    async fn test_router() -> axum::Router {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-realtime-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();
        router(Arc::new(app))
    }

    #[tokio::test]
    async fn connect_returns_sse_headers() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/realtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");
    }

    #[tokio::test]
    async fn connect_emits_pb_connect_frame() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/realtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let mut body = response.into_body();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .expect("frame timeout")
            .expect("frame")
            .unwrap();
        let bytes = frame.into_data().unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.starts_with("id:"));
        assert!(text.contains("\nevent:PB_CONNECT\ndata:{\"clientId\":\""));
    }

    #[tokio::test]
    async fn subscribe_unknown_client_is_404() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"clientId":"nope","subscriptions":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            r#"{"data":{},"message":"Missing or invalid client id.","status":404}"#
        );
    }

    #[tokio::test]
    async fn subscribe_blank_client_is_validation_error() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"subscriptions":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            value["message"],
            "Something went wrong while processing your request."
        );
        assert_eq!(value["data"]["clientId"]["code"], "validation_required");
        assert_eq!(value["data"]["clientId"]["message"], "Cannot be blank.");
    }
}
