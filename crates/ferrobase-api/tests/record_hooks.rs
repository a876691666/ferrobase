//! Record lifecycle hook (`on_record_*`) integration tests.
//!
//! The hooks must fire exactly once for both the HTTP record endpoints and
//! `RecordService`, at PocketBase's stages, tagged by collection and carrying
//! the actor plus the record data the handler sees.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::router;
use ferrobase_core::{App, Config, RecordEvent};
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
        "ferrobase-api-record-hooks-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

/// One captured hook event, flattened for assertions.
#[derive(Clone, Debug)]
struct Seen {
    phase: &'static str,
    action: &'static str,
    collection: String,
    id: String,
    title: Option<String>,
    expand_author: Option<String>,
    actor_id: Option<String>,
    actor_collection: Option<String>,
    error: Option<String>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

fn title_of(record: &Record) -> Option<String> {
    let title = record.get_str("title");
    if title.is_empty() { None } else { Some(title) }
}

fn capture_event(event: &mut RecordEvent, phase: &'static str, action: &'static str) -> Seen {
    let record = &event.record;
    let json = record.json();
    Seen {
        phase,
        action,
        collection: record.collection().name.clone(),
        id: record.id().to_owned(),
        title: title_of(record),
        expand_author: json
            .get("expand")
            .and_then(|expand| expand.get("author"))
            .and_then(|author| author.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        actor_id: event.actor.as_ref().map(|actor| actor.id.clone()),
        actor_collection: event.actor.as_ref().map(|actor| actor.collection.clone()),
        error: None,
    }
}

fn capture_error(event: &mut ferrobase_core::RecordErrorEvent, action: &'static str) -> Seen {
    let record = &event.record;
    Seen {
        phase: "error",
        action,
        collection: record.collection().name.clone(),
        id: record.id().to_owned(),
        title: title_of(record),
        expand_author: None,
        actor_id: event.actor.as_ref().map(|actor| actor.id.clone()),
        actor_collection: event.actor.as_ref().map(|actor| actor.collection.clone()),
        error: Some(event.error.clone()),
    }
}

macro_rules! bind_event {
    ($app:expr, $log:expr, $hook:ident, $phase:expr, $action:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture_event(event, $phase, $action);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }};
}

macro_rules! bind_error {
    ($app:expr, $log:expr, $hook:ident, $action:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture_error(event, $action);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }};
}

/// Binds a recorder to every record hook slot.
fn bind_all(app: &mut App, log: &Log) {
    bind_event!(app, log, on_record_create, "before", "create");
    bind_event!(app, log, on_record_create_success, "success", "create");
    bind_error!(app, log, on_record_create_error, "create");
    bind_event!(app, log, on_record_update, "before", "update");
    bind_event!(app, log, on_record_update_success, "success", "update");
    bind_error!(app, log, on_record_update_error, "update");
    bind_event!(app, log, on_record_delete, "before", "delete");
    bind_event!(app, log, on_record_delete_success, "success", "delete");
    bind_error!(app, log, on_record_delete_error, "delete");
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

fn entries(log: &Log, phase: &str, action: &str) -> Vec<Seen> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.phase == phase && seen.action == action)
        .cloned()
        .collect()
}

fn assert_single(log: &Log, phase: &str, action: &str) -> Seen {
    let matches = entries(log, phase, action);
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one {action}-{phase} event, got {:?}",
        log.lock().unwrap()
    );
    matches.into_iter().next().unwrap()
}

#[tokio::test]
async fn http_create_update_delete_fire_before_and_success_once_with_actor_and_data() {
    let mut app = test_app().await;
    let authors = base_collection(&app, "hook_authors", vec![Field::text("name")]).await;
    let _items = base_collection(
        &app,
        "hook_items",
        vec![
            Field::text("title"),
            Field::relation("author", authors.id.clone(), 1),
        ],
    )
    .await;

    // Seed the relation target before the hooks are bound, so the seeded write
    // does not appear in the log.
    let mut author = Record::new(Arc::clone(&authors));
    author.set("name", "Alice");
    app.record_service()
        .save(&mut author, None)
        .await
        .expect("seed author");
    assert!(!author.id().is_empty());

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_items/records?expand=author",
        json!({"title": "Hello", "author": author.id()}),
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    let id = created["id"].as_str().expect("created id").to_owned();
    assert_eq!(created["title"], "Hello");

    let before = assert_single(&log, "before", "create");
    assert_eq!(before.collection, "hook_items");
    assert_eq!(before.id, id, "the before event must already carry the id");
    assert_eq!(before.title.as_deref(), Some("Hello"));
    assert_eq!(before.actor_id.as_deref(), Some("actor_record_01"));
    assert_eq!(before.actor_collection.as_deref(), Some("hook_users"));

    let success = assert_single(&log, "success", "create");
    assert_eq!(success.collection, "hook_items");
    assert_eq!(success.id, id);
    assert_eq!(success.title.as_deref(), Some("Hello"));
    assert_eq!(
        success.expand_author.as_deref(),
        Some(author.id()),
        "the success event must carry the expanded relation"
    );
    assert_eq!(success.actor_id.as_deref(), Some("actor_record_01"));

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_items/records/{id}?expand=author"),
        json!({"title": "Updated"}),
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "Updated");

    let before = assert_single(&log, "before", "update");
    assert_eq!(before.collection, "hook_items");
    assert_eq!(before.id, id);
    assert_eq!(before.title.as_deref(), Some("Updated"));
    assert_eq!(before.actor_id.as_deref(), Some("actor_record_01"));

    let success = assert_single(&log, "success", "update");
    assert_eq!(success.id, id);
    assert_eq!(success.title.as_deref(), Some("Updated"));
    assert_eq!(success.expand_author.as_deref(), Some(author.id()));
    assert_eq!(success.actor_id.as_deref(), Some("actor_record_01"));

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/hook_items/records/{id}"),
        Value::Null,
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");

    let before = assert_single(&log, "before", "delete");
    assert_eq!(before.collection, "hook_items");
    assert_eq!(before.id, id);
    assert_eq!(before.actor_id.as_deref(), Some("actor_record_01"));

    let success = assert_single(&log, "success", "delete");
    assert_eq!(success.collection, "hook_items");
    assert_eq!(success.id, id);
    assert_eq!(
        success.title.as_deref(),
        Some("Updated"),
        "the delete success event must carry the stored record"
    );

    assert!(entries(&log, "error", "create").is_empty());
    assert!(entries(&log, "error", "update").is_empty());
    assert!(entries(&log, "error", "delete").is_empty());
    assert_eq!(
        log.lock().unwrap().len(),
        6,
        "exactly before+success per action"
    );
}

#[tokio::test]
async fn http_validation_failure_fires_before_and_error_without_success() {
    let mut app = test_app().await;
    base_collection(
        &app,
        "hook_invalid",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_invalid/records",
        json!({"title": "too long"}),
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");

    let before = assert_single(&log, "before", "create");
    assert_eq!(before.title.as_deref(), Some("too long"));
    assert_eq!(before.actor_id.as_deref(), Some("actor_record_01"));

    let error = assert_single(&log, "error", "create");
    assert_eq!(error.collection, "hook_invalid");
    assert_eq!(error.error.as_deref(), Some("Failed to create record."));
    assert!(entries(&log, "success", "create").is_empty());
    assert_eq!(log.lock().unwrap().len(), 2, "before + error only");
}

#[tokio::test]
async fn http_rule_failure_fires_before_and_error_without_success() {
    let mut app = test_app().await;
    let mut collection = Collection::new_base("hook_rule_denied");
    collection.add_field(Field::text("title"));
    collection.create_rule = Some("title = 'allowed'".to_owned());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_rule_denied/records",
        json!({"title": "denied"}),
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");

    assert_single(&log, "before", "create");
    let error = assert_single(&log, "error", "create");
    assert_eq!(error.collection, "hook_rule_denied");
    assert!(entries(&log, "success", "create").is_empty());
    assert_eq!(log.lock().unwrap().len(), 2, "before + error only");
}

#[tokio::test]
async fn record_service_fires_each_slot_exactly_once() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_service", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);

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

    let before = assert_single(&log, "before", "create");
    assert_eq!(before.id, id);
    let success = assert_single(&log, "success", "create");
    assert_eq!(success.id, id);

    let before = assert_single(&log, "before", "update");
    assert_eq!(before.id, id);
    let success = assert_single(&log, "success", "update");
    assert_eq!(success.id, id);
    assert_eq!(success.title.as_deref(), Some("two"));

    let before = assert_single(&log, "before", "delete");
    assert_eq!(before.id, id);
    let success = assert_single(&log, "success", "delete");
    assert_eq!(success.id, id);
    assert_eq!(success.title.as_deref(), Some("two"));

    assert!(entries(&log, "error", "create").is_empty());
    assert!(entries(&log, "error", "update").is_empty());
    assert!(entries(&log, "error", "delete").is_empty());
    assert_eq!(
        log.lock().unwrap().len(),
        6,
        "no slot may double fire: {:?}",
        log.lock().unwrap()
    );
}

#[tokio::test]
async fn tagged_hook_only_fires_for_the_matching_collection() {
    let mut app = test_app().await;
    base_collection(&app, "hook_tagged", vec![Field::text("title")]).await;
    base_collection(&app, "hook_other", vec![Field::text("title")]).await;

    let tagged: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&tagged);
    app.hooks_mut()
        .on_record_create
        .bind_tagged("hook_tagged", -10, move |event| {
            let seen = Arc::clone(&seen);
            let collection = event.record.collection().name.clone();
            Box::pin(async move {
                seen.lock().unwrap().push(collection);
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, _) = send(
        &app,
        Method::POST,
        "/api/collections/hook_other/records",
        json!({"title": "other"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send(
        &app,
        Method::POST,
        "/api/collections/hook_tagged/records",
        json!({"title": "tagged"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        tagged.lock().unwrap().clone(),
        vec!["hook_tagged".to_owned()]
    );
}

#[tokio::test]
async fn before_hook_error_returns_generic_500_and_fires_the_error_hook() {
    let mut app = test_app().await;
    base_collection(&app, "hook_abort", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_create
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_abort/records",
        json!({"title": "never written"}),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "response: {body}"
    );
    assert_eq!(
        body["message"], "Something went wrong while processing your request.",
        "a before-hook error must keep PocketBase's generic 500 envelope"
    );

    let before = assert_single(&log, "before", "create");
    assert_eq!(before.title.as_deref(), Some("never written"));
    let error = assert_single(&log, "error", "create");
    assert_eq!(
        error.error.as_deref(),
        Some("Something went wrong while processing your request.")
    );
    assert!(entries(&log, "success", "create").is_empty());

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/hook_abort/records",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed["totalItems"], 0,
        "the aborted write must not persist"
    );
}

#[tokio::test]
async fn success_hook_error_is_logged_without_failing_the_request() {
    let mut app = test_app().await;
    base_collection(&app, "hook_success_error", vec![Field::text("title")]).await;
    app.hooks_mut()
        .on_record_create_success
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("after boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_success_error/records",
        json!({"title": "kept"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body["title"], "kept");
}

#[tokio::test]
async fn error_hook_error_does_not_mask_the_original_failure() {
    let mut app = test_app().await;
    base_collection(
        &app,
        "hook_error_error",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;
    app.hooks_mut()
        .on_record_create_error
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("error boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_error_error/records",
        json!({"title": "too long"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to create record.",
        "the original envelope must win over the error-hook failure"
    );
}
