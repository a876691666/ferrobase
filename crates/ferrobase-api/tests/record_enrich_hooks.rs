//! Record enrich hook (`on_record_enrich`) integration tests.
//!
//! The enrich hook fires after the response record was hydrated, expanded,
//! visibility-filtered and field-picked, immediately before serialization. A
//! handler may add or rewrite fields; the mutation is visible in the response
//! only and is never persisted. A handler error aborts the response with the
//! `Failed to enrich ...` 500 envelope.

mod common;

use common::boot_app;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::router;
use ferrobase_core::App;
use ferrobase_record::Record;
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn test_app() -> App {
    boot_app("app").await
}

async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    common::base_collection(app, name, fields).await
}

async fn send(app: &Arc<App>, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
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
async fn enrich_mutation_is_visible_in_create_view_list_and_update_responses_only() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "enrich_items", vec![Field::text("title")]).await;

    // Bind with the collection id (not the name) to prove the record-domain
    // tag set is `[name, id]`.
    app.hooks_mut()
        .on_record_enrich
        .bind_tagged(collection.id.clone(), 0, |event| {
            let title = event.record.get_str("title");
            event.record.set("title", format!("{title}!"));
            event
                .record
                .set_custom("enrichedBy", Value::String("hook".to_owned()));
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/enrich_items/records",
        json!({"title": "created"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(created["title"], "created!");
    assert_eq!(created["enrichedBy"], "hook");
    assert_eq!(created["collectionName"], "enrich_items");
    let id = created["id"].as_str().expect("created id").to_owned();
    // The enrich mutation must not be persisted.
    let stored = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("load record")
        .expect("record exists");
    assert_eq!(stored.get_str("title"), "created");
    assert!(stored.custom().get("enrichedBy").is_none());

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/enrich_items/records/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "view response: {viewed}");
    assert_eq!(viewed["title"], "created!");

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/enrich_items/records",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {listed}");
    assert_eq!(listed["items"][0]["title"], "created!");

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/enrich_items/records/{id}"),
        json!({"title": "updated"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "updated!");
    let stored = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("load record")
        .expect("record exists");
    assert_eq!(stored.get_str("title"), "updated");
}

#[tokio::test]
async fn enrich_hook_error_returns_failed_to_enrich_500_for_single_and_list() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "enrich_error", vec![Field::text("title")]).await;
    let mut record = Record::new(collection.clone());
    record.set("title", "one");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");
    let id = record.id().to_owned();

    app.hooks_mut()
        .on_record_enrich
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("denied")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/enrich_error/records/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "response: {body}"
    );
    assert_eq!(body["message"], "Failed to enrich record.");

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/enrich_error/records",
        Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "response: {body}"
    );
    assert_eq!(body["message"], "Failed to enrich records.");
}

#[tokio::test]
async fn enrich_hook_is_not_fired_for_other_collections() {
    let mut app = test_app().await;
    base_collection(&app, "enrich_tagged", vec![Field::text("title")]).await;
    base_collection(&app, "enrich_other", vec![Field::text("title")]).await;

    app.hooks_mut()
        .on_record_enrich
        .bind_tagged("enrich_tagged", 0, |event| {
            event.record.set("title", "tagged");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, other) = send(
        &app,
        Method::POST,
        "/api/collections/enrich_other/records",
        json!({"title": "plain"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other["title"], "plain");

    let (status, tagged) = send(
        &app,
        Method::POST,
        "/api/collections/enrich_tagged/records",
        json!({"title": "plain"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tagged["title"], "tagged");
}

#[tokio::test]
async fn enrich_keeps_a_fields_filtered_response_shape() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "enrich_fields", vec![Field::text("title")]).await;
    let mut record = Record::new(collection.clone());
    record.set("title", "kept");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");

    app.hooks_mut()
        .on_record_enrich
        .bind_tagged("enrich_fields", 0, |event| {
            let title = event.record.get_str("title");
            event.record.set("title", format!("{title}!"));
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/enrich_fields/records?fields=title",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {listed}");
    let item = &listed["items"][0];
    assert_eq!(item["title"], "kept!");
    assert!(
        item.get("id").is_none(),
        "the fields selection must not gain an id back: {item}"
    );
    assert!(
        item.get("collectionId").is_none(),
        "the fields selection must not gain API helper keys back: {item}"
    );
}
