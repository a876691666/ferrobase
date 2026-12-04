//! W18: collection create/update `before` hooks run ahead of validation.
//!
//! PocketBase's save pipeline is `OnModelCreate`/`OnModelUpdate` (which trigger
//! `OnCollectionCreate`/`OnCollectionUpdate` at priority `-99`) → validate →
//! `OnModelCreateExecute`/`OnModelUpdateExecute` (`core/db.go:252-310`,
//! `core/collection_model.go:52-68`). Ferrobase keeps the schema/rule validation
//! in the API layer, so the handlers run the whole pipeline through one
//! `App::save_collection_with_validation` call: the before hooks first, the
//! API's validation stage next, and the validate/execute slots afterwards. These
//! tests pin that order, the validation envelope a before-hook mutation can
//! still trigger, the after-error slot it fires, and the no-hook regression
//! path.

mod common;

use common::boot_app;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::router;
use ferrobase_core::{App, ChainEvent, CollectionErrorEvent};
use ferrobase_schema::Field;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn test_app() -> App {
    boot_app("app").await
}

async fn base_collection(app: &App, name: &str, fields: Vec<Field>) {
    common::base_collection_restricted(app, name, fields).await;
}

/// A superuser `AuthContext`, injected into the request extensions like the
/// auth middleware would after a successful token load.
fn superuser() -> AuthContext {
    AuthContext {
        record: AuthRecord {
            id: "su_test".to_owned(),
            collection_id: "su_collection_id".to_owned(),
            collection_name: "_superusers".to_owned(),
        },
        token: String::new(),
    }
}

async fn send(
    app: &Arc<App>,
    method: Method,
    uri: &str,
    body: Option<String>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(match body {
            Some(body) => Body::from(body),
            None => Body::empty(),
        })
        .expect("request");
    request.extensions_mut().insert(superuser());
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

type Order = Arc<Mutex<Vec<&'static str>>>;

/// Binds an order recorder. The model slots are PocketBase chains and must
/// continue with `event.next()`; on the collection lifecycle slots (where the
/// chain cursor is a no-op) the call is harmless.
macro_rules! record_phase {
    ($app:expr, $order:expr, $hook:ident, $phase:literal) => {{
        let order = Arc::clone(&$order);
        $app.hooks_mut().$hook.bind(move |event| {
            let order = Arc::clone(&order);
            Box::pin(async move {
                order.lock().unwrap().push($phase);
                event.next().await
            })
        });
    }};
}

#[tokio::test]
async fn create_hook_fires_before_the_collection_validate_hook() {
    let mut app = test_app().await;

    let order: Order = Arc::new(Mutex::new(Vec::new()));
    record_phase!(app, order, on_collection_create, "collection-create");
    record_phase!(app, order, on_model_create, "model-create");
    record_phase!(app, order, on_collection_validate, "collection-validate");
    record_phase!(app, order, on_model_validate, "model-validate");
    record_phase!(app, order, on_model_create_execute, "model-create-execute");
    record_phase!(
        app,
        order,
        on_collection_create_execute,
        "collection-create-execute"
    );
    record_phase!(
        app,
        order,
        on_collection_after_create_success,
        "collection-create-success"
    );

    let app = Arc::new(app);
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "order_created", "type": "base", "fields": []}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {body}");
    assert_eq!(body["name"], "order_created");

    assert_eq!(
        *order.lock().unwrap(),
        vec![
            "collection-create",
            "model-create",
            "collection-validate",
            "model-validate",
            "model-create-execute",
            "collection-create-execute",
            "collection-create-success",
        ],
        "OnCollectionCreate must run before the validate stage, like PocketBase's \
         OnModelCreate -> validate -> OnModelCreateExecute chain"
    );
    assert!(app.collection("order_created").is_some());
}

#[tokio::test]
async fn create_hook_rename_conflict_keeps_the_validation_envelope_and_fires_one_error() {
    let mut app = test_app().await;
    base_collection(&app, "order_existing", vec![Field::text("title")]).await;

    // The hook runs before validation now, so its mutation is what the name
    // uniqueness check sees.
    app.hooks_mut().on_collection_create.bind(|event| {
        event.collection.name = "order_existing".to_owned();
        Box::pin(async { Ok(()) })
    });

    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&errors);
    app.hooks_mut().on_collection_after_create_error.bind(
        move |event: &mut CollectionErrorEvent| {
            let captured = Arc::clone(&captured);
            let message = event.message.clone();
            Box::pin(async move {
                captured.lock().unwrap().push(message);
                Ok(())
            })
        },
    );

    let app = Arc::new(app);
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "order_fresh", "type": "base", "fields": []}).to_string()),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create collection.");
    assert_eq!(
        body["data"]["name"]["code"], "validation_collection_name_exists",
        "response: {body}"
    );

    let errors = errors.lock().unwrap();
    assert_eq!(
        errors.len(),
        1,
        "on_collection_create_error must fire exactly once: {errors:?}"
    );
    assert!(
        errors[0].contains("Collection name must be unique"),
        "the error event must carry the validation failure, got {:?}",
        errors[0]
    );

    assert!(app.collection("order_fresh").is_none());
    assert!(app.collection("order_existing").is_some());
}

#[tokio::test]
async fn update_hook_fires_before_the_collection_validate_hook() {
    let mut app = test_app().await;
    base_collection(&app, "order_update_target", vec![Field::text("title")]).await;

    let order: Order = Arc::new(Mutex::new(Vec::new()));
    record_phase!(app, order, on_collection_update, "collection-update");
    record_phase!(app, order, on_model_update, "model-update");
    record_phase!(app, order, on_collection_validate, "collection-validate");
    record_phase!(app, order, on_model_validate, "model-validate");
    record_phase!(app, order, on_model_update_execute, "model-update-execute");
    record_phase!(
        app,
        order,
        on_collection_update_execute,
        "collection-update-execute"
    );

    let app = Arc::new(app);
    let (status, body) = send(
        &app,
        Method::PATCH,
        "/api/collections/order_update_target",
        Some(json!({"listRule": ""}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {body}");

    assert_eq!(
        *order.lock().unwrap(),
        vec![
            "collection-update",
            "model-update",
            "collection-validate",
            "model-validate",
            "model-update-execute",
            "collection-update-execute",
        ],
        "OnCollectionUpdate must run before the validate stage, like PocketBase's \
         OnModelUpdate -> validate -> OnModelUpdateExecute chain"
    );
}

#[tokio::test]
async fn update_hook_rename_conflict_keeps_the_validation_envelope_and_fires_one_error() {
    let mut app = test_app().await;
    base_collection(&app, "order_update_target", vec![Field::text("title")]).await;
    base_collection(&app, "order_update_other", vec![Field::text("title")]).await;

    let order: Order = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&order);
    app.hooks_mut().on_collection_update.bind(move |event| {
        event.collection.name = "order_update_other".to_owned();
        let log = Arc::clone(&log);
        Box::pin(async move {
            log.lock().unwrap().push("collection-update");
            Ok(())
        })
    });

    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&errors);
    app.hooks_mut().on_collection_after_update_error.bind(
        move |event: &mut CollectionErrorEvent| {
            let captured = Arc::clone(&captured);
            let message = event.message.clone();
            Box::pin(async move {
                captured.lock().unwrap().push(message);
                Ok(())
            })
        },
    );

    let app = Arc::new(app);
    let (status, body) = send(
        &app,
        Method::PATCH,
        "/api/collections/order_update_target",
        Some(json!({"listRule": ""}).to_string()),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to update collection.");
    assert_eq!(
        body["data"]["name"]["code"], "validation_collection_name_exists",
        "response: {body}"
    );
    assert_eq!(
        *order.lock().unwrap(),
        vec!["collection-update"],
        "the update hook ran before the API-level validation rejected the rename"
    );
    let errors = errors.lock().unwrap();
    assert_eq!(
        errors.len(),
        1,
        "on_collection_update_error must fire exactly once: {errors:?}"
    );

    let stored = app
        .collection("order_update_target")
        .expect("stored collection");
    assert_eq!(stored.name, "order_update_target");
}

#[tokio::test]
async fn create_and_read_back_without_hooks_is_unchanged() {
    let app = Arc::new(test_app().await);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(
            json!({
                "name": "order_plain",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(created["name"], "order_plain");
    let id = created["id"].as_str().expect("created id").to_owned();

    let (status, viewed) = send(&app, Method::GET, "/api/collections/order_plain", None).await;
    assert_eq!(status, StatusCode::OK, "view response: {viewed}");
    assert_eq!(viewed["id"], id.as_str());
    assert_eq!(viewed["name"], "order_plain");

    let (status, listed) = send(&app, Method::GET, "/api/collections?perPage=200", None).await;
    assert_eq!(status, StatusCode::OK, "list response: {listed}");
    assert!(
        listed["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|collection| collection["name"] == "order_plain"),
        "the created collection must be visible in the list: {listed}"
    );
}
