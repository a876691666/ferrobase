//! Model lifecycle hook (`on_model_*`) integration tests.
//!
//! PocketBase's `OnModelValidate`/`OnModelCreate`/`OnModelCreateExecute`/
//! `OnModelAfter*Success`/`OnModelAfter*Error` family must fire from the shared
//! record pipeline in addition to the existing `on_record_*` slots, exactly
//! once per operation for both HTTP and `RecordService`, tagged with the
//! collection name **and** id (PocketBase's `Record.HookTags()`, which
//! `baseModelEventData.Tags()` delegates to) and with a deterministic order
//! relative to the record hooks. The two layers share one record value
//! (`core/record_model.go:75-90`): a mutation made by the record slot is visible
//! to the model slots and is what the save persists, and — since the model
//! slots are PocketBase chains (`core/db.go:262-336`) — a mutation made on the
//! model event before `e.Next()` is written too. A model handler that returns
//! without `e.Next()` stops the save body.

mod common;

use common::boot_app;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::router;
use ferrobase_core::{App, ChainEvent, ModelErrorEvent, ModelEvent};
use ferrobase_record::Record;
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// One captured model hook event, flattened for assertions.
#[derive(Clone, Debug)]
struct Seen {
    phase: &'static str,
    collection: String,
    id: String,
    title: Option<String>,
    error: Option<String>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

fn title_of(record: &Record) -> Option<String> {
    let title = record.get_str("title");
    if title.is_empty() { None } else { Some(title) }
}

fn capture_model(event: &mut ModelEvent, phase: &'static str) -> Seen {
    let record = event.model.as_record();
    Seen {
        phase,
        collection: event.table_name().to_owned(),
        id: event.model.model_id().to_owned(),
        title: record.and_then(title_of),
        error: None,
    }
}

fn capture_model_error(event: &mut ModelErrorEvent, phase: &'static str) -> Seen {
    let record = event.model.as_record();
    Seen {
        phase,
        collection: event.table_name().to_owned(),
        id: event.model.model_id().to_owned(),
        title: record.and_then(title_of),
        error: Some(event.error.clone()),
    }
}

/// Binds a recorder to a model slot. The delete execute slot is a PocketBase
/// chain (and the request/collection-backed model slots are chains too), so the
/// recorder continues it with `event.next()`; stopping it would skip the save /
/// delete body.
macro_rules! bind_model_event {
    ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture_model(event, $phase);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                event.next().await
            })
        });
    }};
}

macro_rules! bind_model_error {
    ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture_model_error(event, $phase);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }};
}

macro_rules! bind_model_event_tagged {
    ($app:expr, $tag:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut()
            .$hook
            .bind_tagged($tag.clone(), 0, move |event| {
                let log = Arc::clone(&log);
                let seen = capture_model(event, $phase);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    // Every model create/update/delete/validate/execute slot is
                    // a PocketBase chain: an observer must continue it, or the
                    // save body would be skipped.
                    event.next().await
                })
            });
    }};
}

macro_rules! bind_model_error_tagged {
    ($app:expr, $tag:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut()
            .$hook
            .bind_tagged($tag.clone(), 0, move |event| {
                let log = Arc::clone(&log);
                let seen = capture_model_error(event, $phase);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    Ok(())
                })
            });
    }};
}

/// Binds a recorder to every model hook slot (PocketBase's 13 `OnModel*`
/// hooks: validate + four per operation).
fn bind_all(app: &mut App, log: &Log) {
    bind_model_event!(app, log, on_model_validate, "model-validate");
    bind_model_event!(app, log, on_model_create, "model-create");
    bind_model_event!(app, log, on_model_create_execute, "model-create-execute");
    bind_model_event!(
        app,
        log,
        on_model_after_create_success,
        "model-create-success"
    );
    bind_model_error!(app, log, on_model_after_create_error, "model-create-error");
    bind_model_event!(app, log, on_model_update, "model-update");
    bind_model_event!(app, log, on_model_update_execute, "model-update-execute");
    bind_model_event!(
        app,
        log,
        on_model_after_update_success,
        "model-update-success"
    );
    bind_model_error!(app, log, on_model_after_update_error, "model-update-error");
    bind_model_event!(app, log, on_model_delete, "model-delete");
    bind_model_event!(app, log, on_model_delete_execute, "model-delete-execute");
    bind_model_event!(
        app,
        log,
        on_model_after_delete_success,
        "model-delete-success"
    );
    bind_model_error!(app, log, on_model_after_delete_error, "model-delete-error");
}

/// Binds record-hook order markers so the model-vs-record order is observable.
fn bind_record_order(app: &mut App, log: &Log) {
    let record_before = Arc::clone(log);
    app.hooks_mut().on_record_create.bind(move |_| {
        let record_before = Arc::clone(&record_before);
        Box::pin(async move {
            record_before
                .lock()
                .unwrap()
                .push(seen("record-create-before"));
            Ok(())
        })
    });
    let record_success = Arc::clone(log);
    app.hooks_mut().on_record_create_success.bind(move |_| {
        let record_success = Arc::clone(&record_success);
        Box::pin(async move {
            record_success
                .lock()
                .unwrap()
                .push(seen("record-create-success"));
            Ok(())
        })
    });
    let record_before = Arc::clone(log);
    app.hooks_mut().on_record_update.bind(move |_| {
        let record_before = Arc::clone(&record_before);
        Box::pin(async move {
            record_before
                .lock()
                .unwrap()
                .push(seen("record-update-before"));
            Ok(())
        })
    });
    let record_success = Arc::clone(log);
    app.hooks_mut().on_record_update_success.bind(move |_| {
        let record_success = Arc::clone(&record_success);
        Box::pin(async move {
            record_success
                .lock()
                .unwrap()
                .push(seen("record-update-success"));
            Ok(())
        })
    });
    let record_before = Arc::clone(log);
    app.hooks_mut().on_record_delete.bind(move |_| {
        let record_before = Arc::clone(&record_before);
        Box::pin(async move {
            record_before
                .lock()
                .unwrap()
                .push(seen("record-delete-before"));
            Ok(())
        })
    });
    let record_success = Arc::clone(log);
    app.hooks_mut().on_record_delete_success.bind(move |_| {
        let record_success = Arc::clone(&record_success);
        Box::pin(async move {
            record_success
                .lock()
                .unwrap()
                .push(seen("record-delete-success"));
            Ok(())
        })
    });
    let record_error = Arc::clone(log);
    app.hooks_mut().on_record_create_error.bind(move |_| {
        let record_error = Arc::clone(&record_error);
        Box::pin(async move {
            record_error
                .lock()
                .unwrap()
                .push(seen("record-create-error"));
            Ok(())
        })
    });
    let record_error = Arc::clone(log);
    app.hooks_mut().on_record_update_error.bind(move |_| {
        let record_error = Arc::clone(&record_error);
        Box::pin(async move {
            record_error
                .lock()
                .unwrap()
                .push(seen("record-update-error"));
            Ok(())
        })
    });
    let record_error = Arc::clone(log);
    app.hooks_mut().on_record_delete_error.bind(move |_| {
        let record_error = Arc::clone(&record_error);
        Box::pin(async move {
            record_error
                .lock()
                .unwrap()
                .push(seen("record-delete-error"));
            Ok(())
        })
    });
}

fn seen(phase: &'static str) -> Seen {
    Seen {
        phase,
        collection: String::new(),
        id: String::new(),
        title: None,
        error: None,
    }
}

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

fn labels(log: &Log) -> Vec<&'static str> {
    log.lock().unwrap().iter().map(|seen| seen.phase).collect()
}

fn entries(log: &Log, phase: &str) -> Vec<Seen> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.phase == phase)
        .cloned()
        .collect()
}

fn assert_single(log: &Log, phase: &str) -> Seen {
    let matches = entries(log, phase);
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one {phase} event, got {:?}",
        log.lock().unwrap()
    );
    matches.into_iter().next().unwrap()
}

#[tokio::test]
async fn record_service_fires_every_model_slot_once_in_record_model_order() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "model_service", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_record_order(&mut app, &log);

    // create → update → delete through the Rust RecordService.
    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "one");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service create");
    let id = record.id().to_owned();
    assert!(!id.is_empty());

    record.set("title", "two");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service update");

    app.record_service()
        .delete(&record, None)
        .await
        .expect("service delete");

    assert_eq!(
        labels(&log),
        vec![
            "record-create-before",
            "model-create",
            "model-validate",
            "model-create-execute",
            "record-create-success",
            "model-create-success",
            "record-update-before",
            "model-update",
            "model-validate",
            "model-update-execute",
            "record-update-success",
            "model-update-success",
            "record-delete-before",
            "model-delete",
            "model-delete-execute",
            "record-delete-success",
            "model-delete-success",
        ],
        "the record success slot must precede the model success slot (PB's -99 record proxy)"
    );

    // Each slot fired exactly once per operation and no error slot fired.
    for phase in [
        "model-create",
        "model-create-execute",
        "model-create-success",
        "model-update",
        "model-update-execute",
        "model-update-success",
        "model-delete",
        "model-delete-execute",
        "model-delete-success",
    ] {
        assert_single(&log, phase);
    }
    assert_eq!(entries(&log, "model-validate").len(), 2);
    assert!(entries(&log, "model-create-error").is_empty());
    assert!(entries(&log, "model-update-error").is_empty());
    assert!(entries(&log, "model-delete-error").is_empty());

    let create = assert_single(&log, "model-create");
    assert_eq!(create.collection, "model_service");
    assert_eq!(create.id, id);
    assert_eq!(create.title.as_deref(), Some("one"));
    let update_success = assert_single(&log, "model-update-success");
    assert_eq!(update_success.title.as_deref(), Some("two"));
    let delete_success = assert_single(&log, "model-delete-success");
    assert_eq!(delete_success.title.as_deref(), Some("two"));
}

#[tokio::test]
async fn http_create_update_delete_fire_every_model_slot_once() {
    let mut app = test_app().await;
    base_collection(&app, "model_http", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_http/records",
        json!({"title": "Hello"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    let id = created["id"].as_str().expect("created id").to_owned();

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/model_http/records/{id}"),
        json!({"title": "Updated"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/model_http/records/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");

    // The request logger writes `_logs` rows outside the record pipeline and
    // deliberately fires the generic model hooks for them too. This assertion
    // is about the record operation itself, so drop those internal events.
    {
        let mut entries = log.lock().unwrap();
        entries.retain(|seen| seen.collection != "_logs");
    }

    assert_eq!(
        labels(&log),
        vec![
            "model-create",
            "model-validate",
            "model-create-execute",
            "model-create-success",
            "model-update",
            "model-validate",
            "model-update-execute",
            "model-update-success",
            "model-delete",
            "model-delete-execute",
            "model-delete-success",
        ],
        "the HTTP path must use the same shared pipeline, without double firing"
    );
    assert_single(&log, "model-create-success");
    assert_single(&log, "model-update-success");
    assert_single(&log, "model-delete-success");
    assert!(entries(&log, "model-create-error").is_empty());
    assert!(entries(&log, "model-update-error").is_empty());
    assert!(entries(&log, "model-delete-error").is_empty());
}

#[tokio::test]
async fn validation_failure_fires_the_model_error_slot_instead_of_success() {
    let mut app = test_app().await;
    base_collection(
        &app,
        "model_invalid",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_record_order(&mut app, &log);
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/model_invalid/records",
        json!({"title": "too long"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");

    assert_eq!(
        labels(&log),
        vec![
            "record-create-before",
            "model-create",
            "model-validate",
            "record-create-error",
            "model-create-error",
        ],
        "a validation failure must fire after-error (before the record error hook)"
    );
    let error = assert_single(&log, "model-create-error");
    assert_eq!(error.collection, "model_invalid");
    assert_eq!(error.error.as_deref(), Some("Failed to create record."));
    assert!(entries(&log, "model-create-execute").is_empty());
    assert!(entries(&log, "model-create-success").is_empty());
}

#[tokio::test]
async fn update_and_delete_failures_fire_model_error_without_success() {
    let mut app = test_app().await;
    base_collection(
        &app,
        "model_update_invalid",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_update_invalid/records",
        json!({"title": "ok"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    let id = created["id"].as_str().expect("created id").to_owned();
    let create_events = log.lock().unwrap().len();

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/model_update_invalid/records/{id}"),
        json!({"title": "too long"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        labels(&log)[create_events..].to_vec(),
        vec!["model-update", "model-validate", "model-update-error",],
        "an update validation failure must fire after-update-error"
    );
    assert!(entries(&log, "model-update-execute").is_empty());
    assert!(entries(&log, "model-update-success").is_empty());

    let before_delete = log.lock().unwrap().len();
    let (status, body) = send(
        &app,
        Method::DELETE,
        "/api/collections/model_update_invalid/records/missing01",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "response: {body}");
    assert_eq!(
        labels(&log)[before_delete..].to_vec(),
        vec!["model-delete", "model-delete-error"],
        "a delete lookup failure must fire after-delete-error"
    );
    assert!(entries(&log, "model-delete-execute").is_empty());
    assert!(entries(&log, "model-delete-success").is_empty());
}

#[tokio::test]
async fn aborting_on_model_validate_returns_the_record_400_and_prevents_persistence() {
    let mut app = test_app().await;
    base_collection(&app, "model_abort_validate", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_record_order(&mut app, &log);
    app.hooks_mut()
        .on_model_validate
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/model_abort_validate/records",
        json!({"title": "never written"}),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to create record.",
        "a model-stage hook error keeps PocketBase's record-create 400 envelope"
    );
    assert_eq!(
        labels(&log),
        vec![
            "record-create-before",
            "model-create",
            "model-validate",
            "record-create-error",
            "model-create-error",
        ]
    );
    assert_single(&log, "model-create-error");
    assert!(entries(&log, "model-create-execute").is_empty());
    assert!(entries(&log, "model-create-success").is_empty());

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/model_abort_validate/records",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed["totalItems"], 0,
        "the aborted write must not persist"
    );
}

#[tokio::test]
async fn aborting_on_model_create_returns_the_record_400_and_prevents_persistence() {
    let mut app = test_app().await;
    base_collection(&app, "model_abort_create", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_record_order(&mut app, &log);
    app.hooks_mut()
        .on_model_create
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/model_abort_create/records",
        json!({"title": "never written"}),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to create record.",
        "OnModelCreate must abort with the record-create 400 envelope"
    );
    assert_eq!(
        labels(&log),
        vec![
            "record-create-before",
            "model-create",
            "record-create-error",
            "model-create-error",
        ],
        "OnModelCreate must abort before validation/SQL"
    );
    assert!(entries(&log, "model-validate").is_empty());
    assert!(entries(&log, "model-create-execute").is_empty());
    assert!(entries(&log, "model-create-success").is_empty());

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/model_abort_create/records",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed["totalItems"], 0,
        "the aborted write must not persist"
    );
}

#[tokio::test]
async fn tagged_model_hook_only_fires_for_the_matching_collection() {
    let mut app = test_app().await;
    let tagged_collection = base_collection(&app, "model_tagged", vec![Field::text("title")]).await;
    let other_collection = base_collection(&app, "model_other", vec![Field::text("title")]).await;

    let tagged: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&tagged);
    app.hooks_mut()
        .on_model_create
        .bind_tagged("model_tagged", -10, move |event| {
            let seen = Arc::clone(&seen);
            let collection = event.table_name().to_owned();
            Box::pin(async move {
                seen.lock().unwrap().push(collection);
                Ok(())
            })
        });

    let mut other = Record::new(Arc::clone(&other_collection));
    other.set("title", "other");
    app.record_service()
        .save(&mut other, None)
        .await
        .expect("create other");

    let mut tagged_record = Record::new(Arc::clone(&tagged_collection));
    tagged_record.set("title", "tagged");
    app.record_service()
        .save(&mut tagged_record, None)
        .await
        .expect("create tagged");

    assert_eq!(
        tagged.lock().unwrap().clone(),
        vec!["model_tagged".to_owned()],
        "bind_tagged must filter on the model/table name"
    );
}

#[tokio::test]
async fn model_hooks_bound_by_collection_id_fire_once_on_create() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "model_id_tagged_create", vec![Field::text("title")]).await;
    let collection_id = collection.id.clone();
    assert!(
        !collection_id.is_empty(),
        "a persisted collection must carry an id"
    );

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_model_event_tagged!(app, collection_id, log, on_model_create, "model-create");
    bind_model_event_tagged!(app, collection_id, log, on_model_validate, "model-validate");
    bind_model_event_tagged!(
        app,
        collection_id,
        log,
        on_model_create_execute,
        "model-create-execute"
    );
    bind_model_event_tagged!(
        app,
        collection_id,
        log,
        on_model_after_create_success,
        "model-create-success"
    );
    bind_model_error_tagged!(
        app,
        collection_id,
        log,
        on_model_after_create_error,
        "model-create-error"
    );

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "id tagged");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service create");

    assert_eq!(
        labels(&log),
        vec![
            "model-create",
            "model-validate",
            "model-create-execute",
            "model-create-success",
        ],
        "an id-tagged handler must observe every create slot exactly once"
    );
    for phase in [
        "model-create",
        "model-validate",
        "model-create-execute",
        "model-create-success",
    ] {
        let seen = assert_single(&log, phase);
        assert_eq!(
            seen.collection, "model_id_tagged_create",
            "the id-tagged event still carries the collection name"
        );
    }
    assert!(entries(&log, "model-create-error").is_empty());
}

#[tokio::test]
async fn model_hooks_bound_by_collection_id_fire_once_on_update() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "model_id_tagged_update", vec![Field::text("title")]).await;
    let collection_id = collection.id.clone();
    assert!(
        !collection_id.is_empty(),
        "a persisted collection must carry an id"
    );

    // Seed the row before any id-tagged handler is bound, so only the update
    // operation reaches the capture.
    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "one");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed create");

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_model_event_tagged!(app, collection_id, log, on_model_update, "model-update");
    bind_model_event_tagged!(app, collection_id, log, on_model_validate, "model-validate");
    bind_model_event_tagged!(
        app,
        collection_id,
        log,
        on_model_update_execute,
        "model-update-execute"
    );
    bind_model_event_tagged!(
        app,
        collection_id,
        log,
        on_model_after_update_success,
        "model-update-success"
    );
    bind_model_error_tagged!(
        app,
        collection_id,
        log,
        on_model_after_update_error,
        "model-update-error"
    );

    record.set("title", "two");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service update");

    assert_eq!(
        labels(&log),
        vec![
            "model-update",
            "model-validate",
            "model-update-execute",
            "model-update-success",
        ],
        "an id-tagged handler must observe every update slot exactly once"
    );
    for phase in [
        "model-update",
        "model-validate",
        "model-update-execute",
        "model-update-success",
    ] {
        let seen = assert_single(&log, phase);
        assert_eq!(seen.collection, "model_id_tagged_update");
    }
    assert_eq!(
        assert_single(&log, "model-update").id,
        record.id(),
        "the model event carries the record the update addressed"
    );
    assert!(entries(&log, "model-update-error").is_empty());
}

/// A handler bound with the **table name only** keeps observing the event: the
/// name is still PocketBase's first record tag, and the non-`HookTagger` model
/// fallback (`core/events.go:36-40`) is exactly that single tag. The id tag is
/// added alongside it, never replacing it.
#[tokio::test]
async fn model_name_only_tag_observes_the_event_once_on_the_service_path() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "model_name_only", vec![Field::text("title")]).await;

    let by_name: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_name = Arc::clone(&by_name);
    app.hooks_mut()
        .on_model_create
        .bind_tagged("model_name_only".to_owned(), 0, move |event| {
            let seen_name = Arc::clone(&seen_name);
            let collection = event.table_name().to_owned();
            Box::pin(async move {
                seen_name.lock().unwrap().push(collection);
                event.next().await
            })
        });
    let by_id: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_id = Arc::clone(&by_id);
    app.hooks_mut()
        .on_model_create
        .bind_tagged(collection.id.clone(), 0, move |event| {
            let seen_id = Arc::clone(&seen_id);
            let collection = event.table_name().to_owned();
            Box::pin(async move {
                seen_id.lock().unwrap().push(collection);
                event.next().await
            })
        });

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "name fallback");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service create");

    assert_eq!(
        by_name.lock().unwrap().len(),
        1,
        "a table-name-only binding must still observe the model event exactly once"
    );
    assert_eq!(
        by_id.lock().unwrap().len(),
        1,
        "the id binding observes the same single event, never a duplicate"
    );
}

#[tokio::test]
async fn model_execute_error_aborts_before_the_write() {
    let mut app = test_app().await;
    base_collection(&app, "model_execute_abort", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_model_create_execute
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("execute boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/model_execute_abort/records",
        json!({"title": "never written"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to create record.",
        "OnModelCreateExecute must abort with the record-create 400 envelope"
    );
    assert_eq!(
        labels(&log),
        vec![
            "model-create",
            "model-validate",
            "model-create-execute",
            "model-create-error",
        ],
        "OnModelCreateExecute must abort before the SQL"
    );
    assert!(entries(&log, "model-create-success").is_empty());

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/model_execute_abort/records",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed["totalItems"], 0,
        "the aborted write must not persist"
    );
}

/// A model execute handler that changes the primary key is rejected.
///
/// PocketBase shares one `*core.Record` between the record and model execute
/// slots, so a key change made through `e.Model` is a key change of the save.
/// The pipeline keys the uploads and the row lookup on the loaded/generated id
/// and answers PocketBase's `validation_pk_change` `400`
/// (`core/field_text.go:178-192`, wrapped by `apis/record_crud.go:380`/`:521`)
/// instead of dropping the mutation.
#[tokio::test]
async fn model_create_execute_primary_key_change_is_rejected_and_writes_nothing() {
    use ferrobase_core::ModelValue;

    let mut app = test_app().await;
    base_collection(&app, "model_execute_pk_create", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_model_create_execute
        .bind_tagged("model_execute_pk_create", 0, |event| {
            if let ModelValue::Record(record) = &mut event.model {
                record.set("id", "differentid1234");
            }
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/model_execute_pk_create/records",
        json!({"title": "never written"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");
    assert_eq!(body["data"]["id"]["code"], "validation_pk_change");
    assert_eq!(
        body["data"]["id"]["message"], "The record primary key cannot be changed.",
        "the field error must use PocketBase's primary-key text"
    );
    assert!(
        entries(&log, "model-create-success").is_empty(),
        "the rejected create must not fire the model success slot"
    );
    assert_eq!(
        assert_single(&log, "model-create-error").collection,
        "model_execute_pk_create",
        "the rejected create must fire the model error slot"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM model_execute_pk_create").await,
        0,
        "the rejected execute mutation must not insert a row"
    );
}

/// The update counterpart: the key cannot be moved and the stored row stays.
#[tokio::test]
async fn model_update_execute_primary_key_change_is_rejected_and_keeps_the_row() {
    use ferrobase_core::ModelValue;

    let mut app = test_app().await;
    let collection =
        base_collection(&app, "model_execute_pk_update", vec![Field::text("title")]).await;
    let mut seeded = Record::new(Arc::clone(&collection));
    seeded.set("title", "stored");
    app.record_service()
        .save(&mut seeded, None)
        .await
        .expect("seed create");
    let id = seeded.id().to_owned();

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_model_update_execute
        .bind_tagged("model_execute_pk_update", 0, |event| {
            if let ModelValue::Record(record) = &mut event.model {
                record.set("id", "differentid1234");
                record.set("title", "never written");
            }
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/model_execute_pk_update/records/{id}"),
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to update record.");
    assert_eq!(body["data"]["id"]["code"], "validation_pk_change");
    assert_eq!(
        body["data"]["id"]["message"],
        "The record primary key cannot be changed."
    );
    assert!(
        entries(&log, "model-update-success").is_empty(),
        "the rejected update must not fire the model success slot"
    );
    assert_eq!(
        assert_single(&log, "model-update-error").collection,
        "model_execute_pk_update",
        "the rejected update must fire the model error slot"
    );
    assert_eq!(
        db_text(&app, "SELECT title FROM model_execute_pk_update LIMIT 1")
            .await
            .as_deref(),
        Some("stored"),
        "the rejected execute mutation must not update the row"
    );
}

#[tokio::test]
async fn model_success_hook_error_is_logged_without_failing_the_write() {
    let mut app = test_app().await;
    base_collection(&app, "model_success_error", vec![Field::text("title")]).await;
    app.hooks_mut()
        .on_model_after_create_success
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("after boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/model_success_error/records",
        json!({"title": "kept"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body["title"], "kept");
}

/// Row count for a raw `SELECT COUNT(*)` probe.
async fn db_count(app: &App, sql: &str) -> i64 {
    let sql = sql.to_owned();
    app.db()
        .with_conn(move |conn| conn.query_row(&sql, [], |row| row.get::<_, i64>(0)))
        .await
        .expect("count rows")
}

/// The model slots observe the record-before mutation (PocketBase's sync).
///
/// `core/record_model.go:75-90` syncs every `OnModel*` event with its
/// `OnRecord*` counterpart around the model handler, so the model layer sees —
/// and the save persists — what an `OnRecordCreate`/`OnRecordUpdate` handler set
/// on `e.Record`. The model event still owns its own record value; only the
/// record slot's mutation enters the write.
#[tokio::test]
async fn model_slots_observe_the_record_before_mutation() {
    let mut app = test_app().await;
    base_collection(&app, "model_record_before_sync", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut().on_record_create.bind(|event| {
        event.record.set("title", "forced-by-record-before");
        Box::pin(async { Ok(()) })
    });
    app.hooks_mut().on_record_update.bind(|event| {
        event.record.set("title", "forced-by-record-before");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_record_before_sync/records",
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(created["title"], "forced-by-record-before");
    let id = created["id"].as_str().expect("created id").to_owned();

    let model_create = assert_single(&log, "model-create");
    assert_eq!(
        model_create.title.as_deref(),
        Some("forced-by-record-before"),
        "OnModelCreate must see the record OnRecordCreate left"
    );
    let model_create_execute = assert_single(&log, "model-create-execute");
    assert_eq!(
        model_create_execute.title.as_deref(),
        Some("forced-by-record-before"),
        "the validate/execute stages must run on the mutated record"
    );

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/model_record_before_sync/records/{id}"),
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "forced-by-record-before");
    let model_update = assert_single(&log, "model-update");
    assert_eq!(
        model_update.title.as_deref(),
        Some("forced-by-record-before"),
        "OnModelUpdate must see the record OnRecordUpdate left"
    );
    assert_eq!(
        db_text(&app, "SELECT title FROM model_record_before_sync LIMIT 1")
            .await
            .as_deref(),
        Some("forced-by-record-before"),
        "the mutated value is what the save persists"
    );
}

/// PocketBase's `OnModelUpdate` fires inside `Save`, after `form.Load(data)`
/// merged the submitted patch into the eager-loaded row
/// (`apis/record_crud.go:453-490`). The model event record must therefore carry
/// the merged values (unsubmitted fields keep the stored value) and its
/// `original()` snapshot must be the old row.
#[tokio::test]
async fn model_update_before_sees_merged_record_and_original_row() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "model_update_merged",
        vec![Field::text("title"), Field::text("note")],
    )
    .await;
    let mut seed = Record::new(Arc::clone(&collection));
    seed.set("title", "old");
    seed.set("note", "keep-me");
    app.record_service()
        .save(&mut seed, None)
        .await
        .expect("seed record");
    let id = seed.id().to_owned();

    let captured: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let seen = Arc::clone(&captured);
    app.hooks_mut().on_model_update.bind(move |event| {
        let Some(record) = event.model.as_record() else {
            return Box::pin(async { Ok(()) });
        };
        let title = record.get_str("title");
        let note = record.get_str("note");
        let original_title = record
            .original()
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        seen.lock().unwrap().push((title, note, original_title));
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/model_update_merged/records/{id}"),
        json!({"title": "new"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "new");
    assert_eq!(updated["note"], "keep-me");

    let seen = captured.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![("new".to_owned(), "keep-me".to_owned(), "old".to_owned())],
        "OnModelUpdate sees the merged record and original() is the old row"
    );
}

/// First column of the first row, or `None` when the table is empty.
async fn db_text(app: &App, sql: &str) -> Option<String> {
    let sql = sql.to_owned();
    app.db()
        .with_conn(move |conn| {
            conn.query_row(&sql, [], |row| row.get::<_, String>(0))
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })
        })
        .await
        .expect("read text")
}

/// `next()` runs the write inline, so a handler that mutates the model after it
/// cannot change the stored row (PocketBase's `e.Next()` already ran the SQL).
#[tokio::test]
async fn model_create_mutation_after_next_is_too_late() {
    use ferrobase_core::{ChainEvent, ModelValue};

    let mut app = test_app().await;
    let collection = base_collection(&app, "model_chain_late", vec![Field::text("title")]).await;
    app.hooks_mut().on_model_create.bind(|event| {
        Box::pin(async move {
            event.next().await?;
            if let ModelValue::Record(record) = &mut event.model {
                record.set("title", "changed-after-next");
            }
            Ok(())
        })
    });

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "before-next");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create");

    assert_eq!(
        db_text(&app, "SELECT title FROM model_chain_late")
            .await
            .as_deref(),
        Some("before-next"),
        "the write completed inside next(); post-next mutation must not reach the row"
    );
}

/// A handler error raised after `next()` reports through the after-error slot,
/// never the success slot, while the write it already performed stays.
#[tokio::test]
async fn model_create_error_after_next_fires_after_error_not_success() {
    use ferrobase_core::ChainEvent;

    let mut app = test_app().await;
    let collection =
        base_collection(&app, "model_chain_late_err", vec![Field::text("title")]).await;
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    app.hooks_mut().on_model_create.bind(|event| {
        Box::pin(async move {
            event.next().await?;
            Err(ferrobase_core::Error::api(
                400,
                "late handler error",
                serde_json::json!({}),
            ))
        })
    });
    let error_log = Arc::clone(&log);
    app.hooks_mut()
        .on_model_after_create_error
        .bind(move |event| {
            let entry = Seen {
                phase: "error",
                collection: event.model.table_name().to_owned(),
                id: event.model.model_id().to_owned(),
                title: None,
                error: Some(event.error.clone()),
            };
            error_log.lock().unwrap().push(entry);
            Box::pin(async { Ok(()) })
        });

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "written-then-error");
    let error = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("post-next error must surface");
    assert_eq!(error.status, 400);
    assert!(
        entries(&log, "error").len() == 1,
        "after-error must fire for a post-next handler error: {:?}",
        log.lock().unwrap()
    );
    // PocketBase runs the save default inside `e.Next()`
    // (`core/db.go:262-336`): the row is committed before the handler's error,
    // and the create path (`RecordService::save` included) has no outer
    // transaction to roll it back — `forms.RecordUpsert.Submit` calls
    // `App.Save` directly.
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM model_chain_late_err").await,
        1,
        "the reached default committed the row before the handler failed \
         (PocketBase's `Save` runs the INSERT inline in `e.Next()`)"
    );
}

/// A write-stage failure fires the model after-error slot **inside** the write
/// transaction (`core/db.go:337-372`): `event.app()` is the scoped app, it sees
/// the uncommitted rows (including a write the failing hook made), its own
/// error never masks the original failure, and the rollback removes everything.
#[tokio::test]
async fn model_create_error_sees_the_transaction_and_rolls_the_write_back() {
    use ferrobase_core::hooks::hook_error;

    let mut app = test_app().await;
    base_collection(&app, "model_tx_error", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);

    /// What the after-error handler observed while the transaction was open.
    #[derive(Debug, Default)]
    struct Observed {
        transactional: bool,
        probe: Option<String>,
        error: Option<String>,
    }
    let observed: Arc<Mutex<Observed>> = Arc::new(Mutex::new(Observed::default()));

    // The execute hook runs inside the write transaction. It writes a probe row
    // through `event.app()` and then fails, so the after-error slot has
    // uncommitted state to observe.
    app.hooks_mut().on_model_create_execute.bind(move |event| {
        if event.table_name() != "model_tx_error" {
            return Box::pin(async { Ok(()) });
        }
        let tx_app = event.app().expect("execute hook app");
        Box::pin(async move {
            tx_app
                .db()
                .with_write(|conn| {
                    conn.execute(
                        "INSERT INTO model_tx_error (id, title) \
                             VALUES ('txprobe', 'uncommitted')",
                        [],
                    )
                })
                .await?;
            Err(hook_error("execute boom"))
        })
    });

    let seen = Arc::clone(&observed);
    app.hooks_mut()
        .on_model_after_create_error
        .bind(move |event| {
            if event.table_name() != "model_tx_error" {
                return Box::pin(async { Ok(()) });
            }
            let after_app = event.app().expect("after-error app");
            let seen = Arc::clone(&seen);
            let error = event.error.clone();
            Box::pin(async move {
                let probe = after_app
                    .db()
                    .with_conn(|conn| {
                        conn.query_row(
                            "SELECT title FROM model_tx_error WHERE id = 'txprobe'",
                            [],
                            |row| row.get::<_, String>(0),
                        )
                    })
                    .await
                    .ok();
                let mut observed = seen.lock().unwrap();
                observed.transactional = after_app.is_transactional();
                observed.probe = probe;
                observed.error = Some(error);
                // A failing error handler must never mask the original failure.
                Err(hook_error("after boom"))
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/model_tx_error/records",
        json!({"title": "never written"}),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to create record.",
        "the after-error handler's own error must not replace the write failure"
    );

    let (transactional, probe, after_error) = {
        let observed = observed.lock().unwrap();
        (
            observed.transactional,
            observed.probe.clone(),
            observed.error.clone(),
        )
    };
    assert!(
        transactional,
        "event.app() inside after-error must be the transaction-bound app"
    );
    assert_eq!(
        probe.as_deref(),
        Some("uncommitted"),
        "after-error must see the uncommitted row the failing hook wrote"
    );
    assert_eq!(
        after_error.as_deref(),
        Some("execute boom"),
        "the after-error event carries the original hook failure"
    );

    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM model_tx_error").await,
        0,
        "the failed write (hook probe included) must roll back"
    );
    assert_eq!(
        entries(&log, "model-create-error").len(),
        1,
        "the after-error slot fires exactly once"
    );
}

// ---------------------------------------------------------------------------
// Delete execute chains (PocketBase's `App.Delete` nesting)
// ---------------------------------------------------------------------------

/// Seeds one row through the Rust service before any hook is bound.
async fn seed_service_record(app: &App, collection: &Arc<Collection>, title: &str) -> String {
    let mut record = Record::new(Arc::clone(collection));
    record.set("title", title);
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");
    record.id().to_owned()
}

/// PocketBase's `OnModelDeleteExecute` is a chain: a handler that returns
/// without `next()` skips the SQL delete (`core/db.go:117-129`). `App.Delete`
/// still reports success, so the HTTP endpoint answers its normal `204` and the
/// success slots fire — a skip is a silent no-op, not an error.
#[tokio::test]
async fn model_delete_execute_without_next_keeps_the_row_and_answers_204() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "model_delete_chain_skip", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "kept").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_model_event!(app, log, on_model_delete, "model-delete");
    let skipped: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let hits = Arc::clone(&skipped);
    app.hooks_mut().on_model_delete_execute.bind(move |_| {
        let hits = Arc::clone(&hits);
        Box::pin(async move {
            hits.lock().unwrap().push("model-delete-execute");
            // No `next()`: PocketBase's `App.Delete` default never runs.
            Ok(())
        })
    });
    bind_model_event!(
        app,
        log,
        on_model_after_delete_success,
        "model-delete-success"
    );
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/model_delete_chain_skip/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM model_delete_chain_skip").await,
        1,
        "a handler that stops the model delete execute chain must not delete the row"
    );
    assert_eq!(
        skipped.lock().unwrap().clone(),
        vec!["model-delete-execute"],
        "the blocking handler must run exactly once"
    );
    assert_eq!(labels(&log), vec!["model-delete", "model-delete-success"]);
    assert!(entries(&log, "model-delete-error").is_empty());
}

/// The same slot continues the delete when the handler calls `next()`.
#[tokio::test]
async fn model_delete_execute_next_deletes_the_row() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "model_delete_chain_next", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "gone").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_model_event!(app, log, on_model_delete_execute, "model-delete-execute");
    bind_model_event!(
        app,
        log,
        on_model_after_delete_success,
        "model-delete-success"
    );
    app.hooks_mut().on_model_delete_execute.bind(|event| {
        // A second handler after the recorder: the recorder's `next()` reaches
        // this one, which continues the chain into the default delete.
        Box::pin(async move { event.next().await })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/model_delete_chain_next/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM model_delete_chain_next").await,
        0,
        "next() must run the default delete"
    );
    assert_single(&log, "model-delete-execute");
    assert_single(&log, "model-delete-success");
}

/// PocketBase nests `OnRecordDeleteExecute` inside the model execute chain
/// (`core/record_model.go:436-448`, `:1490-1513`): stopping the record chain
/// keeps the row, the model chain still reports success and the request answers
/// `204`.
#[tokio::test]
async fn record_delete_execute_without_next_keeps_the_row_and_answers_204() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "record_delete_chain_skip", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "kept").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_record_order(&mut app, &log);
    app.hooks_mut()
        .on_record_delete_execute
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/record_delete_chain_skip/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM record_delete_chain_skip").await,
        1,
        "a handler that stops the record delete execute chain must not delete the row"
    );
    assert_eq!(
        labels(&log),
        vec![
            "record-delete-before",
            "model-delete",
            "model-delete-execute",
            "record-delete-success",
            "model-delete-success",
        ],
        "stopping the record chain still reaches the model chain's success slots"
    );
    assert!(entries(&log, "model-delete-error").is_empty());
}

/// `next()` on the record delete execute slot runs the row delete.
#[tokio::test]
async fn record_delete_execute_next_deletes_the_row() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "record_delete_chain_next", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "gone").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_record_order(&mut app, &log);
    app.hooks_mut()
        .on_record_delete_execute
        .bind(|event| Box::pin(async move { event.next().await }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/record_delete_chain_next/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM record_delete_chain_next").await,
        0,
        "next() must run the default delete"
    );
}

/// The Rust service shares the pipeline: a stopped chain reports `Ok` (no
/// error) and keeps the row, on both the model and the record slot.
#[tokio::test]
async fn record_service_delete_without_next_keeps_the_row_on_both_chains() {
    let mut app = test_app().await;
    let model_collection = base_collection(
        &app,
        "model_chain_service_skip_model",
        vec![Field::text("title")],
    )
    .await;
    let record_collection = base_collection(
        &app,
        "model_chain_service_skip_record",
        vec![Field::text("title")],
    )
    .await;
    let model_id = seed_service_record(&app, &model_collection, "kept").await;
    let record_id = seed_service_record(&app, &record_collection, "kept").await;

    // Stop the model chain for the first collection and the record chain for
    // the second, so both nested levels are covered through the service path.
    app.hooks_mut().on_model_delete_execute.bind_tagged(
        "model_chain_service_skip_model",
        0,
        |_| Box::pin(async { Ok(()) }),
    );
    app.hooks_mut().on_record_delete_execute.bind_tagged(
        "model_chain_service_skip_record",
        0,
        |_| Box::pin(async { Ok(()) }),
    );
    let app = Arc::new(app);

    let mut model_record = Record::new(Arc::clone(&model_collection));
    model_record.set_id(&model_id);
    app.record_service()
        .delete(&model_record, None)
        .await
        .expect("service delete with a stopped model chain");
    let mut record_record = Record::new(Arc::clone(&record_collection));
    record_record.set_id(&record_id);
    app.record_service()
        .delete(&record_record, None)
        .await
        .expect("service delete with a stopped record chain");

    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM model_chain_service_skip_model").await,
        1,
        "the service path must not delete through a stopped model chain"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM model_chain_service_skip_record").await,
        1,
        "the service path must not delete through a stopped record chain"
    );
}

// ---------------------------------------------------------------------------
// w26 — the record model slots are PocketBase chains.
//
// PocketBase nests the save inside `OnModelCreate`/`OnModelUpdate`
// (`core/db.go:262-336`): a handler that calls `e.Next()` runs the rest of the
// save, one that returns without it writes nothing, and `e.Model` is the very
// model the write exports.
// ---------------------------------------------------------------------------

/// `OnModelCreate` mutations before `next()` are part of the inserted row.
#[tokio::test]
async fn model_create_mutation_before_next_is_persisted() {
    let mut app = test_app().await;
    base_collection(&app, "model_chain_create_mut", vec![Field::text("title")]).await;
    app.hooks_mut().on_model_create.bind(|event| {
        Box::pin(async move {
            if let ferrobase_core::ModelValue::Record(record) = &mut event.model {
                record.set("title", "from-model-create");
            }
            event.next().await
        })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_chain_create_mut/records",
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["title"], "from-model-create");
    assert_eq!(
        db_text(&app, "SELECT title FROM model_chain_create_mut")
            .await
            .as_deref(),
        Some("from-model-create"),
        "the model-create handler's field must be the stored value"
    );
}

/// `OnModelValidate` mutations reach the schema pass and the write.
#[tokio::test]
async fn model_validate_mutation_is_persisted() {
    let mut app = test_app().await;
    base_collection(&app, "model_chain_validate_mut", vec![Field::text("title")]).await;
    app.hooks_mut().on_model_validate.bind(|event| {
        Box::pin(async move {
            if let ferrobase_core::ModelValue::Record(record) = &mut event.model {
                record.set("title", "from-model-validate");
            }
            event.next().await
        })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_chain_validate_mut/records",
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(
        db_text(&app, "SELECT title FROM model_chain_validate_mut")
            .await
            .as_deref(),
        Some("from-model-validate")
    );
}

/// `OnModelCreateExecute` mutations reach the INSERT.
#[tokio::test]
async fn model_execute_mutation_is_persisted() {
    let mut app = test_app().await;
    base_collection(&app, "model_chain_execute_mut", vec![Field::text("title")]).await;
    app.hooks_mut().on_model_create_execute.bind(|event| {
        Box::pin(async move {
            if let ferrobase_core::ModelValue::Record(record) = &mut event.model {
                record.set("title", "from-model-execute");
            }
            event.next().await
        })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_chain_execute_mut/records",
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(
        db_text(&app, "SELECT title FROM model_chain_execute_mut")
            .await
            .as_deref(),
        Some("from-model-execute")
    );
}

/// No `next()` on `OnModelCreate` skips the whole save body: nothing is
/// inserted, the endpoint still answers the model record and the success slots
/// fire (Go's `Save` returning the handler's `nil`).
#[tokio::test]
async fn model_create_without_next_skips_the_write() {
    let mut app = test_app().await;
    base_collection(&app, "model_chain_create_skip", vec![Field::text("title")]).await;
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let success = Arc::clone(&log);
    app.hooks_mut()
        .on_model_after_create_success
        .bind(move |_event| {
            let success = Arc::clone(&success);
            Box::pin(async move {
                success.lock().unwrap().push(seen("model-create-success"));
                Ok(())
            })
        });
    app.hooks_mut().on_model_create.bind(|_event| {
        // No `event.next()`: the save body never runs.
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_chain_create_skip/records",
        json!({"title": "not-written"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["title"], "not-written");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM model_chain_create_skip").await,
        0,
        "a stopped OnModelCreate chain must not write"
    );
    assert_eq!(
        labels(&log),
        vec!["model-create-success"],
        "PocketBase still fires the after-success slot"
    );
}

/// No `next()` on `OnModelCreateExecute` skips the statement only.
#[tokio::test]
async fn model_execute_without_next_skips_the_statement() {
    let mut app = test_app().await;
    base_collection(&app, "model_chain_execute_skip", vec![Field::text("title")]).await;
    app.hooks_mut()
        .on_model_create_execute
        .bind(|_event| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_chain_execute_skip/records",
        json!({"title": "not-inserted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM model_chain_execute_skip").await,
        0,
        "a stopped execute chain must not insert"
    );
}

/// No `next()` on `OnModelValidate` skips the validation pass but the save
/// continues (Go's `ValidateWithContext` returns the handler's `nil`).
#[tokio::test]
async fn model_validate_without_next_skips_validation_but_writes() {
    let mut app = test_app().await;
    base_collection(
        &app,
        "model_chain_validate_skip",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;
    app.hooks_mut().on_model_validate.bind(|event| {
        // Stop the chain: the field validation pass never runs, and the
        // out-of-range value is written.
        if let ferrobase_core::ModelValue::Record(record) = &mut event.model {
            record.set("title", "way too long");
        }
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_chain_validate_skip/records",
        json!({"title": "ok"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(
        db_text(&app, "SELECT title FROM model_chain_validate_skip")
            .await
            .as_deref(),
        Some("way too long"),
        "the stopped validate chain leaves the write to the execute stage"
    );
}

/// Record-before then model-create order, with the model slot's value winning.
#[tokio::test]
async fn record_before_then_model_create_order_and_write_back() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut app = test_app().await;
    base_collection(&app, "model_chain_order", vec![Field::text("title")]).await;
    let order = Arc::new(AtomicUsize::new(0));
    let record_step = Arc::clone(&order);
    app.hooks_mut().on_record_create.bind(move |event| {
        let record_step = Arc::clone(&record_step);
        event.record.set("title", "from-record");
        Box::pin(async move {
            assert_eq!(record_step.fetch_add(1, Ordering::SeqCst), 0);
            Ok(())
        })
    });
    let model_step = Arc::clone(&order);
    app.hooks_mut().on_model_create.bind(move |event| {
        let seen = event
            .model
            .as_record()
            .map(|record| record.get_str("title"));
        let model_step = Arc::clone(&model_step);
        Box::pin(async move {
            assert_eq!(
                seen.as_deref(),
                Some("from-record"),
                "OnModelCreate must observe the record-before mutation"
            );
            assert_eq!(model_step.fetch_add(1, Ordering::SeqCst), 1);
            if let ferrobase_core::ModelValue::Record(record) = &mut event.model {
                record.set("title", "from-model");
            }
            event.next().await
        })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_chain_order/records",
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["title"], "from-model");
    assert_eq!(
        db_text(&app, "SELECT title FROM model_chain_order")
            .await
            .as_deref(),
        Some("from-model"),
        "record -> model write-back order, the model slot wins"
    );
    assert_eq!(order.load(Ordering::SeqCst), 2);
}

/// `write_other_model_with_value` tags the row with the `_otps` collection id
/// (PocketBase's `*OTP` embeds `*Record`, so `HookTags()` is
/// `["_otps", <collection id>]`) and persists the handler's rewritten value.
#[tokio::test]
async fn other_model_otps_tagged_by_collection_id_and_rewrite_persisted() {
    let mut app = test_app().await;
    let otps = app
        .collection(ferrobase_auth::COLLECTION_NAME_OTPS)
        .expect("the _otps system collection");
    let otps_id = otps.id.clone();
    assert!(!otps_id.is_empty());

    let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_hits = Arc::clone(&hits);
    app.hooks_mut()
        .on_model_create
        .bind_tagged(otps_id, 0, move |event| {
            let seen_hits = Arc::clone(&seen_hits);
            let table = event.model.table_name().to_owned();
            Box::pin(async move {
                seen_hits.lock().unwrap().push(table);
                if let ferrobase_core::ModelValue::Other { value, .. } = &mut event.model {
                    value["sentTo"] = json!("rewritten@example.com");
                }
                event.next().await
            })
        });

    let app = Arc::new(app);
    let row = json!({
        "id": "otprow0000000001",
        "collectionRef": "",
        "recordRef": "",
        "password": "",
        "sentTo": "original@example.com",
        "created": "2024-01-01 00:00:00.000Z",
        "updated": "2024-01-01 00:00:00.000Z",
    });
    let writer = Arc::clone(&app);
    app.write_other_model_with_value(
        ferrobase_auth::COLLECTION_NAME_OTPS,
        row,
        ferrobase_core::ModelAction::Create,
        move |value| {
            let writer = Arc::clone(&writer);
            let sent_to = value
                .get("sentTo")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Box::pin(async move {
                writer
                    .db()
                    .with_write(move |conn| {
                        conn.execute(
                            "INSERT INTO `_otps` \
                             (`id`, `collectionRef`, `recordRef`, `password`, `sentTo`, `created`, `updated`) \
                             VALUES ('otprow0000000001', '', '', '', ?1, \
                                     '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                            [sent_to.as_str()],
                        )
                    })
                    .await
                    .map(|_| ())
                    .map_err(ferrobase_core::Error::from)
            })
        },
    )
    .await
    .expect("write the otp row through the model pipeline");

    assert_eq!(
        hits.lock().unwrap().as_slice(),
        ["_otps"],
        "the handler bound to the _otps collection id must observe the event"
    );
    assert_eq!(
        db_text(
            &app,
            "SELECT sentTo FROM `_otps` WHERE id = 'otprow0000000001'"
        )
        .await
        .as_deref(),
        Some("rewritten@example.com"),
        "a model handler's rewrite must reach the write"
    );
}

// ---------------------------------------------------------------------------
// F1 — the record/model value sync of PocketBase's `-99` record proxies.
//
// PocketBase gives `OnRecordValidate` and `OnModelValidate` the same
// `*core.Record` (`core/record_model.go:75-90`, `core/events.go:273-287`), so a
// repair made by the record slot is on `event.model` as soon as the model
// default body (`core/record_model.go:60-73`) returned. A handler at default
// priority reads the repaired value after `next()`, while its pre-`next()` read
// stays the submitted snapshot. Ferrobase carries records by value, so the
// pipeline writes the finished record back into the model event explicitly.
// ---------------------------------------------------------------------------

/// Captures `(title before next(), title after next())` for one record.
type ValidateTitles = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

/// Binds a default-priority model-validate observer that records the title
/// before and after `event.next()`.
fn bind_validate_sync_observer(app: &mut App, tag: &str, seen: ValidateTitles) {
    let log = Arc::clone(&seen);
    app.hooks_mut()
        .on_model_validate
        .bind_tagged(tag, 0, move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                let before = event
                    .model
                    .as_record()
                    .map(|record| record.get_str("title"));
                event.next().await?;
                let after = event
                    .model
                    .as_record()
                    .map(|record| record.get_str("title"));
                log.lock().unwrap().push((before, after));
                Ok(())
            })
        });
}

/// Binds an `OnRecordValidate` handler that repairs the title.
fn bind_validate_repair(app: &mut App, tag: &str) {
    app.hooks_mut()
        .on_record_validate
        .bind_tagged(tag, 0, |event| {
            Box::pin(async move {
                event.record.set("title", "repaired");
                Ok(())
            })
        });
}

#[tokio::test]
async fn model_validate_handler_sees_record_validate_repair_after_next_on_create() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "model_validate_sync_create",
        vec![Field::text("title")],
    )
    .await;
    let tag = collection.name.clone();
    bind_validate_repair(&mut app, &tag);
    let seen: ValidateTitles = Arc::new(Mutex::new(Vec::new()));
    bind_validate_sync_observer(&mut app, &tag, Arc::clone(&seen));
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_validate_sync_create/records",
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["title"], "repaired");
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [(Some("submitted".to_owned()), Some("repaired".to_owned()))],
        "the pre-next read is the submitted snapshot; the post-next read is the repair"
    );
    assert_eq!(
        db_text(&app, "SELECT title FROM model_validate_sync_create")
            .await
            .as_deref(),
        Some("repaired"),
        "the repair still reaches the write"
    );
}

#[tokio::test]
async fn model_validate_handler_sees_record_validate_repair_after_next_on_update() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "model_validate_sync_update",
        vec![Field::text("title")],
    )
    .await;
    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "stored");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");
    let id = record.id().to_owned();
    let tag = collection.name.clone();
    bind_validate_repair(&mut app, &tag);
    let seen: ValidateTitles = Arc::new(Mutex::new(Vec::new()));
    bind_validate_sync_observer(&mut app, &tag, Arc::clone(&seen));
    let app = Arc::new(app);

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/model_validate_sync_update/records/{id}"),
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["title"], "repaired");
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [(Some("submitted".to_owned()), Some("repaired".to_owned()))],
        "the update model event carries the repair after next() only"
    );
    assert_eq!(
        db_text(&app, "SELECT title FROM model_validate_sync_update")
            .await
            .as_deref(),
        Some("repaired"),
        "the update repair still reaches the write"
    );
}

#[tokio::test]
async fn model_validate_without_next_never_runs_the_record_validate_repair() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "model_validate_sync_skip", vec![Field::text("title")]).await;
    let tag = collection.name.clone();
    let repairs: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let repair_log = Arc::clone(&repairs);
    app.hooks_mut()
        .on_record_validate
        .bind_tagged(tag.clone(), 0, move |event| {
            let repair_log = Arc::clone(&repair_log);
            Box::pin(async move {
                event.record.set("title", "repaired");
                repair_log.lock().unwrap().push("record-validate");
                Ok(())
            })
        });
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_log = Arc::clone(&seen);
    app.hooks_mut()
        .on_model_validate
        .bind_tagged(tag, 0, move |event| {
            let seen_log = Arc::clone(&seen_log);
            Box::pin(async move {
                // No `event.next()`: the default body (the record validate
                // chain) never runs, so no repair can be observed.
                seen_log.lock().unwrap().push(
                    event
                        .model
                        .as_record()
                        .map(|record| record.get_str("title")),
                );
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/model_validate_sync_skip/records",
        json!({"title": "submitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["title"], "submitted");
    assert!(
        repairs.lock().unwrap().is_empty(),
        "a stopped validate chain must not run the default body"
    );
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [Some("submitted".to_owned())],
        "the stopped handler only ever sees the submitted snapshot"
    );
    assert_eq!(
        db_text(&app, "SELECT title FROM model_validate_sync_skip")
            .await
            .as_deref(),
        Some("submitted"),
        "the save still continues with the un-repaired value"
    );
}
