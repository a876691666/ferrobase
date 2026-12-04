//! Typed hook errors (`Error::api`) through the HTTP surface.
//!
//! PocketBase handlers can reject a request with an exact envelope
//! (`e.ForbiddenError()`, `router.NewApiError(404, ...)`). Ferrobase mirrors that
//! with [`ferrobase_core::Error::Api`]: every hook trigger point must render the
//! typed status/message/`data` verbatim, and only fall back to its stage
//! envelope for a plain [`ferrobase_core::Error::Hook`].
//!
//! These tests pin one trigger point per stage family — request, record before,
//! record/model lifecycle, single-record query, list query and enrich — plus the
//! unchanged plain-error envelope.

mod common;

use common::boot_app;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::router;
use ferrobase_core::{App, Error};
use ferrobase_record::Record;
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn test_app() -> App {
    boot_app("app").await
}

async fn base_collection(app: &App, name: &str) -> Arc<Collection> {
    common::base_collection(app, name, vec![Field::text("title")]).await
}

fn actor() -> AuthContext {
    AuthContext {
        record: AuthRecord {
            id: "actor_record_01".to_owned(),
            collection_id: "actor_collection_id".to_owned(),
            collection_name: "hook_users".to_owned(),
        },
        token: String::new(),
    }
}

async fn send(
    app: &Arc<App>,
    method: Method,
    uri: &str,
    body: Value,
    auth: Option<AuthContext>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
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

/// Seeds one record through the service API, before any hook is bound.
async fn seed_record(app: &App, collection: &Arc<Collection>, title: &str) -> String {
    let mut record = Record::new(Arc::clone(collection));
    record.set("title", title);
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");
    record.id().to_owned()
}

#[tokio::test]
async fn record_request_hook_typed_error_is_verbatim() {
    let mut app = test_app().await;
    base_collection(&app, "typed_request").await;
    app.hooks_mut().on_record_create_request.bind(|_event| {
        Box::pin(async {
            Err(Error::api(
                403,
                "nope",
                json!({"reason": "x", "field": "title"}),
            ))
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/typed_request/records",
        json!({"title": "never written"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "x", "field": "title"}));
    assert_eq!(body["status"], 403);

    // Nothing ran: the request never reached the create pipeline.
    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/typed_request/records",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["totalItems"], 0);
}

#[tokio::test]
async fn record_before_hook_typed_error_is_verbatim() {
    let mut app = test_app().await;
    base_collection(&app, "typed_before").await;
    app.hooks_mut()
        .on_record_create
        .bind(|_event| Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "x"}))) }));
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    app.hooks_mut().on_record_create_error.bind(move |event| {
        let log = Arc::clone(&log);
        let text = event.error.clone();
        Box::pin(async move {
            log.lock().unwrap().push(text);
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/typed_before/records",
        json!({"title": "never written"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "x"}));

    // PocketBase hands the after-error handlers the original error, so the
    // event carries the handler's message (not the operation envelope).
    assert_eq!(seen.lock().unwrap().as_slice(), ["nope".to_owned()]);
}

#[tokio::test]
async fn record_before_hook_typed_404_is_verbatim() {
    let mut app = test_app().await;
    base_collection(&app, "typed_before_404").await;
    app.hooks_mut().on_record_create.bind(|_event| {
        Box::pin(async { Err(Error::api(404, "gone", json!({"reason": "missing"}))) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/typed_before_404/records",
        json!({"title": "never written"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "response: {body}");
    assert_eq!(body["message"], "Gone.");
    assert_eq!(body["data"], json!({"reason": "missing"}));
}

#[tokio::test]
async fn plain_record_before_hook_error_keeps_the_envelope() {
    let mut app = test_app().await;
    base_collection(&app, "plain_before").await;
    app.hooks_mut()
        .on_record_create
        .bind(|_event| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/plain_before/records",
        json!({"title": "never written"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");
    assert_eq!(body["data"], json!({}));
}

#[tokio::test]
async fn record_model_hook_typed_error_is_verbatim() {
    let mut app = test_app().await;
    base_collection(&app, "typed_model").await;
    app.hooks_mut().on_model_create.bind(|_event| {
        Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "model"}))) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/typed_model/records",
        json!({"title": "never written"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "model"}));

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/typed_model/records",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["totalItems"], 0);
}

#[tokio::test]
async fn record_list_query_hook_typed_error_is_verbatim() {
    let mut app = test_app().await;
    base_collection(&app, "typed_list_query").await;
    app.hooks_mut()
        .on_records_list_query
        .bind(|_event| Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "list"}))) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/typed_list_query/records",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "list"}));
}

#[tokio::test]
async fn record_view_query_hook_typed_error_overrides_the_default_404() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "typed_view_query").await;
    let id = seed_record(&app, &collection, "stored").await;
    app.hooks_mut()
        .on_record_view_query
        .bind(|_event| Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "view"}))) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/typed_view_query/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "view"}));
}

#[tokio::test]
async fn record_enrich_hook_typed_error_overrides_the_default_500() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "typed_enrich").await;
    let id = seed_record(&app, &collection, "stored").await;
    app.hooks_mut().on_record_enrich.bind(|_event| {
        Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "enrich"}))) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/typed_enrich/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "enrich"}));
}

#[tokio::test]
async fn plain_enrich_hook_error_keeps_the_500_envelope() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "plain_enrich").await;
    let id = seed_record(&app, &collection, "stored").await;
    app.hooks_mut()
        .on_record_enrich
        .bind(|_event| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/plain_enrich/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "response: {body}"
    );
    assert_eq!(body["message"], "Failed to enrich record.");
}

#[tokio::test]
async fn request_hook_typed_error_applies_to_the_actor_context() {
    let mut app = test_app().await;
    base_collection(&app, "typed_actor").await;
    app.hooks_mut()
        .on_record_create_request
        .bind(|_event| Box::pin(async { Err(Error::api(401, "who", json!({"reason": "auth"}))) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/typed_actor/records",
        json!({"title": "never written"}),
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "response: {body}");
    assert_eq!(body["message"], "Who.");
    assert_eq!(body["data"], json!({"reason": "auth"}));
}
