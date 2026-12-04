//! Error-bridge tests: the `From` conversions in `ferrobase_core::Error` and
//! `ferrobase_api::ApiError`, and the HTTP envelopes they render.
//!
//! PocketBase has three error classes (`tools/router/error.go` `ToApiError`):
//! a typed `*ApiError` keeps its envelope, a validation tree wrapped with
//! `BadRequestError` keeps the field `data`, and any other error becomes the
//! default `400` with empty `data`. These tests pin each conversion to that
//! contract, first on the error value and then through a real hook response.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::ApiError;
use ferrobase_api::router;
use ferrobase_core::{App, Error};
use ferrobase_record::RecordError;
use ferrobase_schema::{Field, ValidationError};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// PocketBase's `router.defaultErrorMessage(400)`.
const DEFAULT_400_MESSAGE: &str = "Something went wrong while processing your request.";

/// Asserts the `Error::Api` shape the hook trigger points render.
fn assert_api_error(error: Error, status: u16, message: &str, data: Value) {
    match error {
        Error::Api {
            status: actual_status,
            message: actual_message,
            data: actual_data,
        } => {
            assert_eq!(actual_status, status);
            assert_eq!(actual_message, message);
            assert_eq!(actual_data, data);
        }
        other => panic!("expected an Error::Api, got {other:?}"),
    }
}

#[test]
fn each_source_error_converts_to_pocketbase_status_and_envelope() {
    // 1. A typed API error keeps its status/message/data verbatim (Go's
    //    `*ApiError` reaches the router unchanged).
    assert_api_error(
        Error::from(ApiError::new(
            StatusCode::FORBIDDEN,
            "nope",
            json!({"reason": "x"}),
        )),
        403,
        "Nope.",
        json!({"reason": "x"}),
    );

    // 2. A schema validation error becomes the default 400 with the field leaf
    //    in `data` (Go's `BadRequestError("", validation.Errors{...})`).
    assert_api_error(
        Error::from(ValidationError::new("validation_required", "cannot be blank").at("email")),
        400,
        DEFAULT_400_MESSAGE,
        json!({"email": {"code": "validation_required", "message": "Cannot be blank."}}),
    );

    // An unkeyed validation error keeps `data: {}` like Go's safeErrorsData.
    assert_api_error(
        Error::from(ValidationError::new(
            "validation_required",
            "cannot be blank",
        )),
        400,
        DEFAULT_400_MESSAGE,
        json!({}),
    );

    // 3. A bare JSON parse failure is PocketBase's default 400.
    let json_error = serde_json::from_str::<Value>("{").expect_err("invalid json");
    assert_api_error(Error::from(json_error), 400, DEFAULT_400_MESSAGE, json!({}));

    // 4. A record-model failure is PocketBase's default 400 too.
    assert_api_error(
        Error::from(RecordError::UnknownField("missing".to_owned())),
        400,
        DEFAULT_400_MESSAGE,
        json!({}),
    );
}

#[test]
fn convenience_constructors_match_the_converted_shapes() {
    assert!(matches!(Error::hook("boom"), Error::Hook(message) if message == "boom"));

    assert_api_error(
        Error::validation_field("email", "validation_invalid_email", "invalid email"),
        400,
        DEFAULT_400_MESSAGE,
        json!({"email": {"code": "validation_invalid_email", "message": "Invalid email."}}),
    );
}

/// Boots a throw-away app and binds a record-create request hook returning the
/// error produced by `make_error`.
async fn app_with_hooked_error(
    label: &str,
    make_error: impl Fn() -> Error + Send + Sync + 'static,
) -> Arc<App> {
    let mut app = common::boot_app(label).await;
    common::base_collection(&app, label, vec![Field::text("title")]).await;
    app.hooks_mut()
        .on_record_create_request
        .bind(move |_event| {
            let error = make_error();
            Box::pin(async move { Err(error) })
        });
    Arc::new(app)
}

/// Drives one JSON request through the real router.
async fn post_json(app: &Arc<App>, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    let response = router(Arc::clone(app))
        .oneshot(request)
        .await
        .expect("router response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json response")
    };
    (status, value)
}

#[tokio::test]
async fn validation_error_from_renders_the_field_envelope_over_http() {
    let app = app_with_hooked_error("error_map_validation", || {
        Error::from(ValidationError::new("validation_required", "cannot be blank").at("title"))
    })
    .await;

    let (status, body) = post_json(
        &app,
        "/api/collections/error_map_validation/records",
        json!({"title": "never written"}),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["status"], json!(400));
    assert_eq!(body["message"], json!(DEFAULT_400_MESSAGE));
    assert_eq!(
        body["data"],
        json!({"title": {"code": "validation_required", "message": "Cannot be blank."}}),
        "unexpected envelope: {body}"
    );
}

#[tokio::test]
async fn api_error_from_keeps_the_verbatim_envelope_over_http() {
    let app = app_with_hooked_error("error_map_api", || {
        Error::from(ApiError::new(
            StatusCode::FORBIDDEN,
            "nope",
            json!({"reason": "x", "field": "title"}),
        ))
    })
    .await;

    let (status, body) = post_json(
        &app,
        "/api/collections/error_map_api/records",
        json!({"title": "never written"}),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(
        body,
        json!({
            "status": 403,
            "message": "Nope.",
            "data": {"reason": "x", "field": "title"},
        })
    );
}
