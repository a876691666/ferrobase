//! Model lifecycle hook (`on_model_*`) integration tests.
//!
//! PocketBase's `OnModelValidate`/`OnModelCreate`/`OnModelCreateExecute`/
//! `OnModelAfter*Success`/`OnModelAfter*Error` family must fire from the shared
//! record pipeline in addition to the existing `on_record_*` slots, exactly
//! once per operation for both HTTP and `RecordService`, tagged by collection
//! (the model table name) and with a deterministic order relative to the
//! record hooks.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::router;
use ferrobase_core::{App, Config, ModelErrorEvent, ModelEvent};
use ferrobase_record::Record;
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

fn unique_dir(label: &str) -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-api-model-hooks-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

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

macro_rules! bind_model_event {
    ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture_model(event, $phase);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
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
    let config = Config::new(unique_dir("app"), "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");
    app
}

async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    for field in fields {
        collection.add_field(field);
    }
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");
    app.collection(name).expect("cached collection")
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
            "model-create-success",
            "record-create-success",
            "record-update-before",
            "model-update",
            "model-validate",
            "model-update-execute",
            "model-update-success",
            "record-update-success",
            "record-delete-before",
            "model-delete",
            "model-delete-execute",
            "model-delete-success",
            "record-delete-success",
        ],
        "the model layer must sit inside the record before/success envelope"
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
            "model-create-error",
            "record-create-error",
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
async fn aborting_on_model_validate_returns_generic_500_and_prevents_persistence() {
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

    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "response: {body}"
    );
    assert_eq!(
        body["message"], "Something went wrong while processing your request.",
        "a model before-hook error keeps PocketBase's generic 500 envelope"
    );
    assert_eq!(
        labels(&log),
        vec![
            "record-create-before",
            "model-create",
            "model-validate",
            "model-create-error",
            "record-create-error",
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
async fn aborting_on_model_create_returns_generic_500_and_prevents_persistence() {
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

    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "response: {body}"
    );
    assert_eq!(
        body["message"],
        "Something went wrong while processing your request."
    );
    assert_eq!(
        labels(&log),
        vec![
            "record-create-before",
            "model-create",
            "model-create-error",
            "record-create-error",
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
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "response: {body}"
    );
    assert_eq!(
        body["message"],
        "Something went wrong while processing your request."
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
