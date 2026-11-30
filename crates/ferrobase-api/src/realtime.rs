//! `/api/realtime` SSE connect and subscription endpoints.

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_realtime::{
    AuthIdentity, BrokerError, CLIENT_IP_METADATA_KEY, Client, OAUTH2_SUBSCRIPTION_IP_METADATA_KEY,
    OAUTH2_TOPIC, RealtimeSse, SubscribeForm, ValidationError, sse_response_headers,
};
use serde_json::json;

use crate::auth::AuthContext;
use crate::error::ApiError;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Smallest body size at which Ferrobase stops draining an unsupported
/// `/api/realtime` payload. Go's `BindBody` rejects the content type without
/// reading the body; `net/http` then tries to consume at most
/// `maxPostHandlerReadBytes` (256 KiB) before closing. In practice the client
/// observes a reset once the body no longer fits in the socket buffers, which
/// the oracle audit measured at roughly 1 KiB. Matching Go's *observable*
/// transport behaviour matters more than the exact kernel-dependent boundary:
/// small bodies still reach the identical 400 response.
const UNSUPPORTED_CONTENT_TYPE_DRAIN_LIMIT: u64 = 1024;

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
    let auth = request.extensions().get::<AuthContext>().cloned();
    // Captured before the request body is consumed.
    let client_ip = crate::request_log::client_ip(&app, &request);

    let form = match read_subscribe_form(request).await {
        Ok(form) => form,
        // Go leaves the unsupported payload unread; `net/http` aborts the
        // connection, so the client sees a reset instead of the 400 body.
        Err(ReadFormError::UnreadBody) => {
            let mut response = bad_request().into_response();
            // Tell hyper/net-http-style layers this connection cannot be
            // reused: the unread payload will be discarded when it closes.
            response.headers_mut().insert(
                axum::http::header::CONNECTION,
                axum::http::HeaderValue::from_static("close"),
            );
            return response;
        }
        Err(ReadFormError::BadRequest) => return bad_request().into_response(),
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

    let auth_identity = auth
        .as_ref()
        .map(|auth| AuthIdentity::new(auth.record.collection_id.clone(), auth.record.id.clone()));

    match app.realtime_broker().update_subscriptions(
        validated.client_id(),
        validated.subscriptions(),
        auth_identity,
    ) {
        // The broker stored the new auth identity (or cleared it for a guest
        // request); per-subscription access checks read it directly.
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

enum ReadFormError {
    /// The request was read and the generic 400 must be returned.
    BadRequest,
    /// The unsupported body was deliberately left unread so the HTTP layer
    /// closes the connection instead of draining a multi-megabyte payload.
    UnreadBody,
}

/// Binds `POST /api/realtime`'s body like Go's `e.BindBody(form)`:
///
/// - an empty body (`Content-Length: 0`) leaves the zero-value form, so
///   validation rejects the missing `clientId`;
/// - `application/json` uses case-insensitive field names;
/// - `application/x-www-form-urlencoded` and `multipart/form-data` bind the
///   form tags, with repeated `subscriptions` fields collected in order;
/// - any other content type is a 400, like Go's `ErrUnsupportedContentType`.
async fn read_subscribe_form(request: Request) -> Result<SubscribeForm, ReadFormError> {
    use axum::http::header;

    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let content_length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let empty_body = content_length == Some(0);

    if empty_body {
        return Ok(SubscribeForm::default());
    }

    if content_type.starts_with("multipart/form-data") {
        return read_multipart_form(request)
            .await
            .map_err(|()| ReadFormError::BadRequest);
    }

    let supported = content_type.starts_with("application/json")
        || content_type.starts_with("application/x-www-form-urlencoded");
    if !supported {
        // Go rejects the content type before `BindBody` reads anything. For a
        // payload that cannot be buffered by the sockets, the connection is
        // reset while the client is still writing; only drain small bodies so
        // they receive Go's identical 400 response.
        let drainable =
            content_length.is_some_and(|length| length <= UNSUPPORTED_CONTENT_TYPE_DRAIN_LIMIT);
        if !drainable {
            return Err(ReadFormError::UnreadBody);
        }
    }

    let body = to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|_| ReadFormError::BadRequest)?;

    if content_type.starts_with("application/json") {
        SubscribeForm::from_json(&body).map_err(|_| ReadFormError::BadRequest)
    } else if content_type.starts_with("application/x-www-form-urlencoded") {
        Ok(SubscribeForm::from_pairs(&parse_urlencoded(&body)))
    } else {
        Err(ReadFormError::BadRequest)
    }
}

async fn read_multipart_form(request: Request) -> Result<SubscribeForm, ()> {
    use axum::extract::{FromRequest, Multipart};

    let mut multipart = Multipart::from_request(request, &())
        .await
        .map_err(|_| ())?;
    let mut pairs = Vec::new();

    while let Some(field) = multipart.next_field().await.map_err(|_| ())? {
        let Some(name) = field.name().map(str::to_owned) else {
            continue;
        };
        if field.file_name().is_some() {
            // The realtime form has no file fields; drain and ignore.
            let _ = field.bytes().await.map_err(|_| ())?;
            continue;
        }
        let value = field.text().await.map_err(|_| ())?;
        pairs.push((name, value));
    }

    Ok(SubscribeForm::from_pairs(&pairs))
}

/// Minimal `application/x-www-form-urlencoded` decoder (Go's `ParseForm`).
fn parse_urlencoded(body: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(body);

    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

/// Decodes `%XX` escapes and `+` in a form component.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16);
                let low = (bytes[index + 2] as char).to_digit(16);
                match (high, low) {
                    (Some(high), Some(low)) => {
                        out.push((high * 16 + low) as u8);
                        index += 3;
                    }
                    _ => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }

    String::from_utf8_lossy(&out).into_owned()
}

fn bad_request() -> ApiError {
    ApiError::bad_request("Something went wrong while processing your request.")
}

fn validation_error(error: ValidationError) -> ApiError {
    let field = error.field();
    let mut item = serde_json::Map::new();
    item.insert("code".to_owned(), json!(error.code()));
    item.insert("message".to_owned(), json!(error.message()));
    if let Some((min, max)) = error.length_bounds() {
        item.insert("params".to_owned(), json!({ "max": max, "min": min }));
    }
    let item = serde_json::Value::Object(item);

    let data = match error.index() {
        Some(index) => json!({ field: { index.to_string(): item } }),
        None => json!({ field: item }),
    };

    ApiError::new(
        StatusCode::BAD_REQUEST,
        "Something went wrong while processing your request.",
        data,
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

    async fn post_subscribe(
        content_type: Option<&str>,
        body: Body,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = HttpRequest::builder().method("POST").uri("/api/realtime");
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let response = test_router()
            .await
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(&bytes).unwrap_or_default()
        };
        (status, value)
    }

    #[tokio::test]
    async fn subscribe_empty_body_is_a_validation_error() {
        // Go's `BindBody` returns nil for `ContentLength == 0`, leaving the
        // zero-value form, so the request fails `clientId` validation.
        // `oneshot` bypasses the HTTP client, so set the header a real
        // empty request carries.
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_LENGTH, "0")
                    .body(Body::from(""))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["data"]["clientId"]["code"], "validation_required");
    }

    #[tokio::test]
    async fn subscribe_accepts_case_insensitive_json_names() {
        let (status, value) = post_subscribe(
            Some("application/json; charset=utf-8"),
            Body::from(r#"{"CLIENTID":"nope","SUBSCRIPTIONS":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["message"], "Missing or invalid client id.");
    }

    #[tokio::test]
    async fn subscribe_accepts_urlencoded_and_multipart_forms() {
        let (status, value) = post_subscribe(
            Some("application/x-www-form-urlencoded"),
            Body::from("clientId=nope&subscriptions=users%2F1"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["message"], "Missing or invalid client id.");

        let boundary = "ferrobase-test-boundary";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"clientId\"\r\n\r\nnope\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"subscriptions\"\r\n\r\nusers/1\r\n\
             --{boundary}--\r\n"
        );
        let (status, value) = post_subscribe(
            Some(&format!("multipart/form-data; boundary={boundary}")),
            Body::from(body),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["message"], "Missing or invalid client id.");
    }

    #[tokio::test]
    async fn subscribe_rejects_unsupported_content_types() {
        let (status, value) = post_subscribe(
            Some("text/plain"),
            Body::from(r#"{"clientId":"nope","subscriptions":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["data"], json!({}));
        assert_eq!(
            value["message"],
            "Something went wrong while processing your request."
        );
    }

    /// Unsupported/missing content types above ~1 KiB are left unread so the
    /// connection is aborted (Go's `net/http` behaviour); small payloads are
    /// drained and receive the identical 400.
    #[tokio::test]
    async fn subscribe_unsupported_large_body_is_not_drained() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .header(header::CONTENT_LENGTH, 12 * 1024 * 1024)
                    .body(Body::from(vec![b'x'; 12 * 1024 * 1024]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.headers().get(header::CONNECTION).unwrap(),
            "close",
            "large unsupported payload must abort the connection"
        );

        // Same body size with JSON keeps the normal 400 response (and is
        // drained), matching the oracle's `application/json` contract.
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, 12 * 1024 * 1024)
                    .body(Body::from(vec![b'x'; 12 * 1024 * 1024]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get(header::CONNECTION).is_none());

        // A small unsupported payload is drained and answered like Go.
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .header(header::CONTENT_LENGTH, 512)
                    .body(Body::from(vec![b'x'; 512]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get(header::CONNECTION).is_none());
    }

    #[tokio::test]
    async fn subscribe_keeps_go_validation_envelopes() {
        let (status, value) = post_subscribe(
            Some("application/json"),
            Body::from(format!(
                r#"{{"clientId":"{}","subscriptions":["{}"]}}"#,
                "x".repeat(256),
                "y".repeat(2501)
            )),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // `clientId` is validated before `subscriptions`, like Go's
        // `ValidateStruct` field order.
        assert_eq!(
            value["data"]["clientId"]["code"],
            "validation_length_out_of_range"
        );
        assert_eq!(
            value["data"]["clientId"]["message"],
            "The length must be between 1 and 255."
        );
        assert_eq!(
            value["data"]["clientId"]["params"],
            json!({"max": 255, "min": 1})
        );
    }
}
