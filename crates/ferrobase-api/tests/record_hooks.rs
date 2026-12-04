//! Record lifecycle hook (`on_record_*`) integration tests.
//!
//! The hooks must fire exactly once for both the HTTP record endpoints and
//! `RecordService`, at PocketBase's stages, tagged by collection and carrying
//! the actor plus the record data the handler sees. A `before`/`execute`
//! handler may mutate `event.record`: PocketBase hands the handler the same
//! `*core.Record` the save persists (`core/record_model.go:75-90`), so the
//! mutation is what the write stores, what the model slots observe and what the
//! later delete events carry (a delete writes nothing, so its mutation stays on
//! the events). The write request hooks
//! (`on_record_{create,update,delete}_request`) are PocketBase chains: the
//! endpoint pipeline is the terminal `e.Next()` element, so a handler that
//! calls `next()` runs it and one that does not skips it (see the
//! `*_request_chain_*` tests at the end of this file).

mod common;

use common::boot_app;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::router;
use ferrobase_api::{ApiError, HookResponseExt};
use ferrobase_core::{App, ChainEvent, ModelErrorEvent, ModelEvent, RecordEvent};
use ferrobase_record::Record;
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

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
    raw: Option<String>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// `(record.title, record.note, record.version, original().title)` captured by
/// an update before handler.
type UpdateBeforeSnapshot = (String, String, String, String);

/// PocketBase's fallback `400`/`500` message.
///
/// A model after-error event must never collapse a real failure into it.
const GENERIC_HOOK_MESSAGE: &str = "Something went wrong while processing your request.";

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
        raw: None,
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
        raw: event.raw.clone(),
    }
}

/// Captures a model after-error event (`on_model_after_*_error`).
fn capture_model_error(event: &mut ModelErrorEvent, action: &'static str) -> Seen {
    let record = event.model.as_record();
    Seen {
        phase: "model-error",
        action,
        collection: event.table_name().to_owned(),
        id: event.model.model_id().to_owned(),
        title: record.and_then(title_of),
        expand_author: None,
        actor_id: None,
        actor_collection: None,
        error: Some(event.error.clone()),
        raw: event.raw.clone(),
    }
}

/// Captures a model after-success event (`on_model_after_*_success`).
fn capture_model_success(event: &mut ModelEvent, action: &'static str) -> Seen {
    let record = event.model.as_record();
    Seen {
        phase: "model-success",
        action,
        collection: event.table_name().to_owned(),
        id: event.model.model_id().to_owned(),
        title: record.and_then(title_of),
        expand_author: None,
        actor_id: None,
        actor_collection: None,
        error: None,
        raw: None,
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

macro_rules! bind_model_error {
    ($app:expr, $log:expr, $hook:ident, $action:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture_model_error(event, $action);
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

/// Binds a model after-success recorder, so the record-vs-model order is
/// observable through the same [`Seen`] log as the record slots.
macro_rules! bind_model_success {
    ($app:expr, $log:expr, $hook:ident, $action:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture_model_success(event, $action);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }};
}

async fn test_app() -> App {
    boot_app("app").await
}

async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    common::base_collection(app, name, fields).await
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

/// The single model after-error event for `collection`.
///
/// The model slots also fire for internal `_logs` writes, so the collection has
/// to be filtered out; the per-operation tag still proves the event fired once.
fn assert_single_model_error(log: &Log, action: &str, collection: &str) -> Seen {
    let matches: Vec<Seen> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| {
            seen.phase == "model-error" && seen.action == action && seen.collection == collection
        })
        .cloned()
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one {collection}-{action}-model-error event, got {:?}",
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

/// PocketBase binds `OnRecordAfter*Success` as a `-99` handler on the model
/// after-success chain (`core/record_model.go:112`, `:184`, `:256`), and
/// `tools/hook/hook.go:98-100` runs handlers in ascending priority. A
/// default-priority model handler therefore observes the record success slot
/// first — for create, update and delete alike. The failure path is asserted by
/// `create_failure_fires_the_record_error_before_the_model_error`.
#[tokio::test]
async fn record_success_fires_before_model_success_for_create_update_delete() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_success_order", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_event!(app, log, on_record_create_success, "success", "create");
    bind_event!(app, log, on_record_update_success, "success", "update");
    bind_event!(app, log, on_record_delete_success, "success", "delete");
    bind_model_success!(app, log, on_model_after_create_success, "create");
    bind_model_success!(app, log, on_model_after_update_success, "update");
    bind_model_success!(app, log, on_model_after_delete_success, "delete");
    let app = Arc::new(app);

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "one");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service create");
    record.set("title", "two");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service update");
    app.record_service()
        .delete(&record, None)
        .await
        .expect("service delete");

    for action in ["create", "update", "delete"] {
        let order: Vec<&'static str> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| {
                seen.collection == "hook_success_order"
                    && seen.action == action
                    && matches!(seen.phase, "success" | "model-success")
            })
            .map(|seen| seen.phase)
            .collect();
        assert_eq!(
            order,
            vec!["success", "model-success"],
            "{action}: the record success slot must fire before the model one \
             (PocketBase's -99 record proxy order)"
        );
    }
    assert_single(&log, "model-success", "create");
    assert_single(&log, "model-success", "update");
    assert_single(&log, "model-success", "delete");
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

/// PocketBase's `-99` record proxy is a handler **on the model after-error
/// chain** (`core/record_model.go:130-142`): handlers at the default priority
/// (0) therefore observe the record error slot before the model one. The
/// collection domain keeps the opposite order (collection -> model).
#[tokio::test]
async fn create_failure_fires_the_record_error_before_the_model_error() {
    let mut app = test_app().await;
    base_collection(
        &app,
        "hook_error_order",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_error!(app, log, on_model_after_create_error, "create");
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_error_order/records",
        json!({"title": "too long"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");

    let order: Vec<&'static str> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| {
            seen.collection == "hook_error_order"
                && seen.action == "create"
                && matches!(seen.phase, "error" | "model-error")
        })
        .map(|seen| seen.phase)
        .collect();
    assert_eq!(
        order,
        vec!["error", "model-error"],
        "the record error slot must fire before the model one (the -99 proxy order)"
    );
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

/// PocketBase's `Record.HookTags()` returns `[collection.Name, collection.Id]`
/// (`core/record_model.go:599-602`) and `TaggedHook.CanTriggerOn` runs a handler
/// when any event tag matches (`tools/hook/tagged.go:40-67`). The before and
/// success triggers only receive the collection name, so this proves the id tag
/// is resolved from the event record and that each binding fires exactly once
/// (a per-tag trigger loop would double-fire the name-tagged handlers).
#[tokio::test]
async fn collection_name_and_id_tags_each_reach_the_before_and_success_slots_once() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_dual_tag", vec![Field::text("title")]).await;
    let collection_id = collection.id.clone();

    let hits: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    macro_rules! bind_tag {
        ($hook:ident, $tag:expr, $label:literal) => {{
            let hits = Arc::clone(&hits);
            app.hooks_mut().$hook.bind_tagged($tag, 0, move |_| {
                let hits = Arc::clone(&hits);
                Box::pin(async move {
                    hits.lock().unwrap().push($label);
                    Ok(())
                })
            });
        }};
    }

    bind_tag!(on_record_create, "hook_dual_tag", "name-before-create");
    bind_tag!(on_record_create, collection_id.clone(), "id-before-create");
    bind_tag!(
        on_record_create_success,
        "hook_dual_tag",
        "name-success-create"
    );
    bind_tag!(
        on_record_create_success,
        collection_id.clone(),
        "id-success-create"
    );
    bind_tag!(on_record_delete, "hook_dual_tag", "name-before-delete");
    bind_tag!(on_record_delete, collection_id.clone(), "id-before-delete");
    bind_tag!(
        on_record_delete_success,
        "hook_dual_tag",
        "name-success-delete"
    );
    bind_tag!(
        on_record_delete_success,
        collection_id.clone(),
        "id-success-delete"
    );
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_dual_tag/records",
        json!({"title": "dual"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    let id = created["id"].as_str().expect("created id").to_owned();

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/hook_dual_tag/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");

    let mut seen = hits.lock().unwrap().clone();
    seen.sort_unstable();
    assert_eq!(
        seen,
        vec![
            "id-before-create",
            "id-before-delete",
            "id-success-create",
            "id-success-delete",
            "name-before-create",
            "name-before-delete",
            "name-success-create",
            "name-success-delete",
        ],
        "each name- and id-tagged handler must fire exactly once per slot"
    );
}

/// The execute/success and error slots also match the collection **id** tag:
/// one accepted write reaches execute + success exactly once, and one rejected
/// write reaches the error slot exactly once (and no execute, since validation
/// fails before it).
#[tokio::test]
async fn collection_id_tag_reaches_the_execute_success_and_error_slots_once() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "hook_id_slots",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;
    let collection_id = collection.id.clone();

    let hits: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    macro_rules! bind_id {
        ($hook:ident, $label:literal) => {{
            let hits = Arc::clone(&hits);
            let tag = collection_id.clone();
            app.hooks_mut().$hook.bind_tagged(tag, 0, move |_| {
                let hits = Arc::clone(&hits);
                Box::pin(async move {
                    hits.lock().unwrap().push($label);
                    Ok(())
                })
            });
        }};
    }

    bind_id!(on_record_create_execute, "execute");
    bind_id!(on_record_create_success, "success");
    bind_id!(on_record_create_error, "error");
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_id_slots/records",
        json!({"title": "ok"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {body}");

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_id_slots/records",
        json!({"title": "too long"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");

    let mut seen = hits.lock().unwrap().clone();
    seen.sort_unstable();
    assert_eq!(
        seen,
        vec!["error", "execute", "success"],
        "the id-tagged handlers must each observe their slot exactly once"
    );
}

#[tokio::test]
async fn before_hook_error_returns_the_create_400_and_fires_the_error_hook() {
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

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to create record.",
        "a before-hook error must keep PocketBase's record-create 400 envelope"
    );

    let before = assert_single(&log, "before", "create");
    assert_eq!(before.title.as_deref(), Some("never written"));
    let error = assert_single(&log, "error", "create");
    assert_eq!(
        error.error.as_deref(),
        Some("boom"),
        "the record error event carries the raw hook error, not the operation envelope"
    );
    assert!(
        error
            .error
            .as_deref()
            .is_some_and(|text| text.contains("boom")),
        "the raw hook error text must stay observable: {:?}",
        error.error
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

const MULTIPART_BOUNDARY: &str = "----ferrobase-record-hooks";

fn multipart_body(title: &str, filename: &str, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{MULTIPART_BOUNDARY}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\n{title}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{MULTIPART_BOUNDARY}\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{MULTIPART_BOUNDARY}--\r\n").as_bytes());
    body
}

async fn send_multipart(app: &Arc<App>, uri: &str, body: Vec<u8>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={MULTIPART_BOUNDARY}"),
        )
        .body(Body::from(body))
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
async fn validate_hook_error_aborts_before_the_write_and_fires_the_error_hooks() {
    let mut app = test_app().await;
    base_collection(&app, "hook_validate", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    record_hooks_bind_validate_recorder(&mut app, &log);
    app.hooks_mut()
        .on_record_validate
        .bind_tagged("hook_validate", 10, |_| {
            Box::pin(async { Err(ferrobase_core::hooks::hook_error("validate boom")) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_validate/records",
        json!({"title": "never written"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to create record.",
        "a validate-hook error must keep PocketBase's record-create 400 envelope"
    );

    let before = assert_single(&log, "before", "create");
    assert_eq!(before.title.as_deref(), Some("never written"));
    let validate = assert_single(&log, "validate", "create");
    assert_eq!(validate.title.as_deref(), Some("never written"));
    let error = assert_single(&log, "error", "create");
    assert_eq!(
        error.error.as_deref(),
        Some("validate boom"),
        "the record error event carries the raw validate-hook error"
    );
    assert!(entries(&log, "success", "create").is_empty());

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/hook_validate/records",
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

fn record_hooks_bind_validate_recorder(app: &mut App, log: &Log) {
    let log = Arc::clone(log);
    app.hooks_mut()
        .on_record_validate
        .bind_tagged("hook_validate", 0, move |event| {
            let log = Arc::clone(&log);
            let seen = capture_event(event, "validate", "create");
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
}

#[tokio::test]
async fn validate_runs_before_execute_and_execute_mutations_are_persisted() {
    let mut app = test_app().await;
    base_collection(&app, "hook_execute", vec![Field::text("title")]).await;

    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let validate_order = Arc::clone(&order);
    app.hooks_mut()
        .on_record_validate
        .bind_tagged("hook_execute", 0, move |_| {
            let order = Arc::clone(&validate_order);
            Box::pin(async move {
                order.lock().unwrap().push("validate");
                Ok(())
            })
        });
    let create_order = Arc::clone(&order);
    app.hooks_mut()
        .on_record_create_execute
        .bind_tagged("hook_execute", 0, move |event| {
            let order = Arc::clone(&create_order);
            event.record.set("title", "forced-create");
            Box::pin(async move {
                order.lock().unwrap().push("execute-create");
                Ok(())
            })
        });
    let update_order = Arc::clone(&order);
    app.hooks_mut()
        .on_record_update_execute
        .bind_tagged("hook_execute", 0, move |event| {
            let order = Arc::clone(&update_order);
            event.record.set("title", "forced-update");
            Box::pin(async move {
                order.lock().unwrap().push("execute-update");
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_execute/records",
        json!({"title": "orig"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(
        created["title"], "forced-create",
        "the create execute mutation must be the written value"
    );
    let id = created["id"].as_str().expect("created id").to_owned();

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_execute/records/{id}"),
        json!({"title": "orig"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(
        updated["title"], "forced-update",
        "the update execute mutation must be the written value"
    );

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/hook_execute/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "view response: {viewed}");
    assert_eq!(
        viewed["title"], "forced-update",
        "the forced value must be stored"
    );

    assert_eq!(
        order.lock().unwrap().as_slice(),
        ["validate", "execute-create", "validate", "execute-update"],
        "validate must run after the model validate and before execute"
    );
}

#[tokio::test]
async fn execute_hook_error_aborts_the_write_and_cleans_up_staged_uploads() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "hook_execute_abort",
        vec![Field::text("title"), Field::file("doc", 0)],
    )
    .await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    let record_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&record_id);
    app.hooks_mut()
        .on_record_create_execute
        .bind_tagged("hook_execute_abort", 0, move |event| {
            *captured.lock().unwrap() = Some(event.record.id().to_owned());
            Box::pin(async { Err(ferrobase_core::hooks::hook_error("execute boom")) })
        });
    let app = Arc::new(app);

    let body = multipart_body("staged", "staged.txt", b"uploaded bytes");
    let (status, response) =
        send_multipart(&app, "/api/collections/hook_execute_abort/records", body).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {response}");
    assert_eq!(response["message"], "Failed to create record.");

    let before = assert_single(&log, "before", "create");
    assert_eq!(before.id, record_id.lock().unwrap().clone().unwrap());
    let error = assert_single(&log, "error", "create");
    assert_eq!(
        error.error.as_deref(),
        Some("execute boom"),
        "the record error event carries the raw execute-hook error"
    );
    assert!(entries(&log, "success", "create").is_empty());

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/hook_execute_abort/records",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed["totalItems"], 0,
        "an execute-hook error must abort before the INSERT"
    );

    let id = record_id
        .lock()
        .unwrap()
        .clone()
        .expect("execute hook saw the record id");
    let storage = app.async_storage().expect("storage");
    let files = storage
        .list_record_files(collection.id.clone(), id)
        .await
        .expect("list staged files");
    assert!(
        files.is_empty(),
        "staged uploads must be removed when the execute hook aborts: {files:?}"
    );
}

#[tokio::test]
async fn validate_hook_mutation_is_applied_before_field_validation() {
    let mut app = test_app().await;
    base_collection(
        &app,
        "hook_validate_repair",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;

    app.hooks_mut()
        .on_record_validate
        .bind_tagged("hook_validate_repair", 0, |event| {
            let title = event.record.get_str("title");
            if title == "too long" {
                // Repair the value before the schema max check runs.
                event.record.set("title", "ok");
            } else {
                // The schema check must run on the handler's value, not on the
                // value that was submitted.
                event.record.set("title", "way too long!");
            }
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_validate_repair/records",
        json!({"title": "too long"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(created["title"], "ok");
    let id = created["id"].as_str().expect("created id").to_owned();

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/hook_validate_repair/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(viewed["title"], "ok", "the repaired value must be stored");

    let (status, rejected) = send(
        &app,
        Method::POST,
        "/api/collections/hook_validate_repair/records",
        json!({"title": "fine"}),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the schema validation must see the handler's value: {rejected}"
    );
    assert_eq!(rejected["message"], "Failed to create record.");
    assert_eq!(
        rejected["data"]["title"]["message"],
        "Must be no more than 3 character(s)."
    );
}

/// PocketBase persists an `OnRecordCreate` `e.Record` mutation.
///
/// `OnRecordCreate` hands the handler the very `*core.Record` the model save
/// inserts (`core/record_model.go:75-90` syncs the record event with the model
/// event), so a `Set(...)` in the before slot is part of the stored row — the
/// usual "force the owner/auth field" pattern.
#[tokio::test]
async fn create_before_hook_mutation_is_persisted() {
    let mut app = test_app().await;
    base_collection(&app, "hook_before_create", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_create
        .bind_tagged("hook_before_create", 0, |event| {
            event.record.set("title", "from-before-create");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_before_create/records",
        json!({"title": "submitted"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(
        created["title"], "from-before-create",
        "the response carries the before-slot value"
    );
    let id = created["id"].as_str().expect("created id").to_owned();

    assert_eq!(
        db_title(&app, "SELECT title FROM hook_before_create LIMIT 1")
            .await
            .as_deref(),
        Some("from-before-create"),
        "the before-slot mutation must be the stored value"
    );
    let success = assert_single(&log, "success", "create");
    assert_eq!(success.id, id);
    assert_eq!(success.title.as_deref(), Some("from-before-create"));
    assert!(entries(&log, "error", "create").is_empty());
}

/// The same write-back for an `OnRecordUpdate` mutation.
#[tokio::test]
async fn update_before_hook_mutation_is_persisted() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_before_update", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "submitted").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_update
        .bind_tagged("hook_before_update", 0, |event| {
            event.record.set("title", "from-before-update");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_before_update/records/{id}"),
        json!({"title": "submitted"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "from-before-update");
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_before_update LIMIT 1")
            .await
            .as_deref(),
        Some("from-before-update"),
        "the update before-slot mutation must be the stored value"
    );

    let before = assert_single(&log, "before", "update");
    assert_eq!(before.id, id);
    let success = assert_single(&log, "success", "update");
    assert_eq!(success.title.as_deref(), Some("from-before-update"));
}

/// PocketBase's `OnRecordUpdate` sees the eager-loaded row with the submitted
/// patch loaded onto it (`apis/record_crud.go:453-490`,
/// `forms/record_upsert.go:89`): `e.Record` is the merged record, unsubmitted
/// fields keep their stored value and `e.Record.Original()` is the old row.
#[tokio::test]
async fn update_before_sees_merged_record_and_original_row() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "hook_update_merged",
        vec![
            Field::text("title"),
            Field::text("note"),
            Field::text("version"),
        ],
    )
    .await;
    let id = seed_record(
        &app,
        &collection,
        json!({"title": "old", "note": "keep-me", "version": "0.22.0"}),
    )
    .await;

    let captured: Arc<Mutex<Vec<UpdateBeforeSnapshot>>> = Arc::default();
    let seen = Arc::clone(&captured);
    app.hooks_mut()
        .on_record_update
        .bind_tagged("hook_update_merged", 0, move |event| {
            let title = event.record.get_str("title");
            let note = event.record.get_str("note");
            let version = event.record.get_str("version");
            let original_title = event
                .record
                .original()
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            seen.lock()
                .unwrap()
                .push((title, note, version, original_title));
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_update_merged/records/{id}"),
        json!({"title": "new"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "new");
    assert_eq!(
        updated["note"], "keep-me",
        "an unsubmitted field keeps its stored value"
    );

    let seen = captured.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the update before hook fires once");
    let (title, note, version, original_title) = &seen[0];
    assert_eq!(title, "new", "record carries the submitted value");
    assert_eq!(
        note, "keep-me",
        "an unsubmitted field is the old row value, not an empty placeholder"
    );
    assert_eq!(version, "0.22.0");
    assert_eq!(
        original_title, "old",
        "original() must be the old row (PocketBase's e.Record.Original())"
    );
}

/// rec-009 root cause: a name-only `PATCH` must expose the stored `version` to
/// an `OnRecordUpdate` handler (`e.Record.GetString("version")` in PocketBase).
///
/// Before the fix the before-event record was built from the submitted patch,
/// so `version` read as `""` and a handler comparing it against the stored row
/// rejected the update.
#[tokio::test]
async fn update_before_reads_stored_version_on_name_only_patch() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "hook_update_version",
        vec![Field::text("version"), Field::text("name")],
    )
    .await;
    let id = seed_record(
        &app,
        &collection,
        json!({"version": "0.23.0", "name": "blue"}),
    )
    .await;

    let captured: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let seen = Arc::clone(&captured);
    app.hooks_mut()
        .on_record_update
        .bind_tagged("hook_update_version", 0, move |event| {
            let version = event.record.get_str("version");
            let name = event.record.get_str("name");
            let original_version = event
                .record
                .original()
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            seen.lock().unwrap().push((version, original_version, name));
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_update_version/records/{id}"),
        json!({"name": "green"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "name-only update: {updated}");
    assert_eq!(updated["name"], "green");
    assert_eq!(
        updated["version"], "0.23.0",
        "the unsubmitted version is preserved"
    );

    let seen = captured.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0],
        ("0.23.0".to_owned(), "0.23.0".to_owned(), "green".to_owned()),
        "both record and original() must read the stored version when the \
         patch omits it (the rec-009 rejection came from an empty value)"
    );
}

/// PocketBase's `OnRecordCreate` handler gets a `core.NewRecord`, whose
/// `Original()` is always blank until `PostScan()` runs. The create before slot
/// must keep that empty snapshot.
#[tokio::test]
async fn create_before_original_snapshot_is_empty() {
    let mut app = test_app().await;
    base_collection(&app, "hook_create_original", vec![Field::text("title")]).await;

    let captured: Arc<Mutex<Vec<(bool, String)>>> = Arc::default();
    let seen = Arc::clone(&captured);
    app.hooks_mut()
        .on_record_create
        .bind_tagged("hook_create_original", 0, move |event| {
            seen.lock().unwrap().push((
                event.record.original().is_empty(),
                event.record.get_str("title"),
            ));
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_create_original/records",
        json!({"title": "first"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(created["title"], "first");

    let seen = captured.lock().unwrap().clone();
    assert_eq!(seen, vec![(true, "first".to_owned())]);
}

/// PocketBase `FindRecordById` runs before `Save` fires `OnRecordUpdate`, so a
/// missing row is a plain `404` and no before slot observes it.
#[tokio::test]
async fn update_missing_row_404_does_not_fire_the_before_hook() {
    let mut app = test_app().await;
    base_collection(&app, "hook_update_missing", vec![Field::text("title")]).await;

    let calls: Arc<Mutex<usize>> = Arc::default();
    let counter = Arc::clone(&calls);
    app.hooks_mut().on_record_update.bind(move |_| {
        let counter = Arc::clone(&counter);
        Box::pin(async move {
            *counter.lock().unwrap() += 1;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        "/api/collections/hook_update_missing/records/missingrecord01",
        json!({"title": "never written"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "response: {body}");
    assert_eq!(
        *calls.lock().unwrap(),
        0,
        "the row lookup happens before the before slot"
    );
}

/// The execute slot runs on the before slot's record, so it wins (PB order).
///
/// PocketBase fires `OnRecordUpdate` inside `Save`, then
/// `OnRecordUpdateExecute` right before the SQL, both with the same
/// `*core.Record`; a field both slots set keeps the execute value.
#[tokio::test]
async fn execute_slot_sees_the_before_mutation_and_wins() {
    let mut app = test_app().await;
    base_collection(&app, "hook_before_execute", vec![Field::text("title")]).await;

    let create_seen: Arc<Mutex<Option<String>>> = Arc::default();
    app.hooks_mut()
        .on_record_create
        .bind_tagged("hook_before_execute", 0, |event| {
            event.record.set("title", "from-before");
            Box::pin(async { Ok(()) })
        });
    let seen = Arc::clone(&create_seen);
    app.hooks_mut()
        .on_record_create_execute
        .bind_tagged("hook_before_execute", 0, move |event| {
            *seen.lock().unwrap() = Some(event.record.get_str("title"));
            event.record.set("title", "from-execute");
            Box::pin(async { Ok(()) })
        });
    let update_seen: Arc<Mutex<Option<String>>> = Arc::default();
    let seen = Arc::clone(&update_seen);
    app.hooks_mut()
        .on_record_update
        .bind_tagged("hook_before_execute", 0, move |event| {
            *seen.lock().unwrap() = Some(event.record.get_str("title"));
            event.record.set("title", "from-before");
            Box::pin(async { Ok(()) })
        });
    app.hooks_mut()
        .on_record_update_execute
        .bind_tagged("hook_before_execute", 0, |event| {
            event.record.set("title", "from-execute");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_before_execute/records",
        json!({"title": "submitted"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(
        created["title"], "from-execute",
        "the execute mutation must win over the before mutation"
    );
    assert_eq!(
        create_seen.lock().unwrap().as_deref(),
        Some("from-before"),
        "OnRecordCreateExecute must see the record OnRecordCreate left"
    );
    let id = created["id"].as_str().expect("created id").to_owned();

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_before_execute/records/{id}"),
        json!({"title": "submitted"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "from-execute");
    assert_eq!(
        update_seen.lock().unwrap().as_deref(),
        Some("submitted"),
        "the update before slot sees the submitted patch"
    );
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_before_execute LIMIT 1")
            .await
            .as_deref(),
        Some("from-execute"),
        "the last execute slot owns the stored value"
    );
}

/// A `OnRecordCreateExecute` handler that changes the primary key is rejected.
///
/// PocketBase's `TextField.ValidateValue` rejects a key change with
/// `validation_pk_change` (`core/field_text.go:178-192`) and the record endpoint
/// wraps it in the operation envelope (`apis/record_crud.go:380`). The create
/// pipeline staged the uploads and its post-write row lookup under the generated
/// id, so the change must not be silently dropped: the `400` is answered and
/// nothing is inserted.
#[tokio::test]
async fn create_execute_primary_key_change_is_rejected_and_writes_nothing() {
    let mut app = test_app().await;
    base_collection(&app, "hook_pk_execute_create", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_create_execute
        .bind_tagged("hook_pk_execute_create", 0, |event| {
            event.record.set("id", "differentid1234");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_pk_execute_create/records",
        json!({"title": "never written"}),
        None,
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
        entries(&log, "success", "create").is_empty(),
        "the rejected create must not fire the success slot"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_pk_execute_create").await,
        0,
        "the rejected execute mutation must not insert a row"
    );
}

/// An `OnRecordUpdateExecute` handler that changes the primary key is rejected
/// and the stored row is left untouched.
#[tokio::test]
async fn update_execute_primary_key_change_is_rejected_and_keeps_the_row() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "hook_pk_execute_update", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "stored").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_update_execute
        .bind_tagged("hook_pk_execute_update", 0, |event| {
            event.record.set("id", "differentid1234");
            event.record.set("title", "never written");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_pk_execute_update/records/{id}"),
        json!({"title": "submitted"}),
        None,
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
        entries(&log, "success", "update").is_empty(),
        "the rejected update must not fire the success slot"
    );
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_pk_execute_update LIMIT 1")
            .await
            .as_deref(),
        Some("stored"),
        "the rejected execute mutation must not update the row"
    );
}

/// A before-slot primary key change is rejected with the same `400`, before the
/// rule/validation/write stages; nothing is inserted.
#[tokio::test]
async fn create_before_primary_key_change_is_rejected_and_writes_nothing() {
    let mut app = test_app().await;
    base_collection(&app, "hook_pk_before_create", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_create
        .bind_tagged("hook_pk_before_create", 0, |event| {
            event.record.set("id", "differentid1234");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_pk_before_create/records",
        json!({"title": "never written"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");
    assert_eq!(body["data"]["id"]["code"], "validation_pk_change");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_pk_before_create").await,
        0,
        "a before-slot primary key change must not insert a row"
    );
}

/// The update counterpart: the `OnRecordUpdate` handler cannot move the key.
#[tokio::test]
async fn update_before_primary_key_change_is_rejected_and_keeps_the_row() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "hook_pk_before_update", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "stored").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_update
        .bind_tagged("hook_pk_before_update", 0, |event| {
            event.record.set("id", "differentid1234");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_pk_before_update/records/{id}"),
        json!({"title": "submitted"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to update record.");
    assert_eq!(body["data"]["id"]["code"], "validation_pk_change");
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_pk_before_update LIMIT 1")
            .await
            .as_deref(),
        Some("stored"),
        "a before-slot primary key change must not update the row"
    );
}

/// Re-setting the same primary key is not a change: the write still succeeds
/// (the `validation_pk_change` check only rejects a differing value).
#[tokio::test]
async fn setting_the_same_primary_key_keeps_the_normal_write() {
    let mut app = test_app().await;
    base_collection(&app, "hook_pk_same", vec![Field::text("title")]).await;

    app.hooks_mut()
        .on_record_create_execute
        .bind_tagged("hook_pk_same", 0, |event| {
            let id = event.record.id().to_owned();
            event.record.set("id", id);
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_pk_same/records",
        json!({"title": "written"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(created["title"], "written");
    let id = created["id"].as_str().expect("created id").to_owned();

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_pk_same/records/{id}"),
        json!({"title": "written twice"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "written twice");
}

/// A before-slot error keeps the record it mutated but writes nothing.
#[tokio::test]
async fn before_hook_error_after_a_mutation_writes_nothing() {
    let mut app = test_app().await;
    base_collection(&app, "hook_before_abort", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_create
        .bind_tagged("hook_before_abort", 0, |event| {
            event.record.set("title", "mutated-then-aborted");
            Box::pin(async { Err(ferrobase_core::hooks::hook_error("before boom")) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_before_abort/records",
        json!({"title": "submitted"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");

    // PocketBase's after-error handler is handed the same record object, so the
    // hook's own mutation is visible on the failure event.
    let error = assert_single(&log, "error", "create");
    assert_eq!(error.error.as_deref(), Some("before boom"));
    assert_eq!(error.title.as_deref(), Some("mutated-then-aborted"));
    assert!(entries(&log, "success", "create").is_empty());
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_before_abort").await,
        0,
        "a before-hook error must abort before the INSERT"
    );
}

/// A delete has no row to write: the mutation only reaches the delete events.
///
/// The cascade still removes the row it loaded; PocketBase's single record
/// object survives into `OnModelDeleteExecute`/`OnRecordDeleteExecute` and the
/// after-success slot, which is what the later events here observe.
#[tokio::test]
async fn delete_before_hook_mutation_reaches_the_later_delete_events() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_before_delete", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "stored").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_delete
        .bind_tagged("hook_before_delete", 0, |event| {
            event.record.set("title", "mutated-on-delete");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/hook_before_delete/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");

    let success = assert_single(&log, "success", "delete");
    assert_eq!(success.id, id);
    assert_eq!(
        success.title.as_deref(),
        Some("mutated-on-delete"),
        "the before-slot mutation must survive the row load into the delete success event"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_before_delete").await,
        0,
        "the cascade deletes the loaded row"
    );
}

/// The Rust service shares the write-back: an `OnRecordCreate` mutation made
/// through `RecordService::save` is persisted too.
#[tokio::test]
async fn record_service_create_before_mutation_is_persisted() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_before_service", vec![Field::text("title")]).await;

    app.hooks_mut()
        .on_record_create
        .bind_tagged("hook_before_service", 0, |event| {
            event.record.set("title", "from-before-service");
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "submitted");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create through the service");
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_before_service LIMIT 1")
            .await
            .as_deref(),
        Some("from-before-service"),
        "the internal create pipeline applies the before-slot mutation"
    );
}

/// Seeds one row through the Rust service (no hook bound yet, so the seed write
/// never reaches the log).
async fn seed_service_record(app: &App, collection: &Arc<Collection>, title: &str) -> String {
    let mut record = Record::new(Arc::clone(collection));
    record.set("title", title);
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");
    record.id().to_owned()
}

/// Seeds one row through the Rust service from a JSON object of field values.
async fn seed_record(app: &App, collection: &Arc<Collection>, values: Value) -> String {
    let mut record = Record::new(Arc::clone(collection));
    for (field, value) in values.as_object().expect("seed values object") {
        record.set(field.clone(), value.clone());
    }
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");
    record.id().to_owned()
}

#[tokio::test]
async fn update_before_hook_error_returns_the_update_400() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_update_abort", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "stored").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_update
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_update_abort/records/{id}"),
        json!({"title": "never written"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to update record.",
        "an update-hook error must use PocketBase's record-update 400 envelope"
    );
    let error = assert_single(&log, "error", "update");
    assert_eq!(
        error.error.as_deref(),
        Some("boom"),
        "the record error event carries the raw hook error, not the envelope"
    );
    assert!(entries(&log, "success", "update").is_empty());

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/hook_update_abort/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(viewed["title"], "stored");
}

#[tokio::test]
async fn update_model_stage_hook_error_returns_the_update_400() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "hook_update_model_abort", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "stored").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_error!(app, log, on_model_after_update_error, "update");
    app.hooks_mut()
        .on_model_update
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_update_model_abort/records/{id}"),
        json!({"title": "never written"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to update record.");
    let model_error = assert_single_model_error(&log, "update", "hook_update_model_abort");
    assert_eq!(
        model_error.error.as_deref(),
        Some("boom"),
        "OnModelAfterUpdateError carries the raw hook error, not the envelope"
    );
    let record_error = assert_single(&log, "error", "update");
    assert_eq!(
        record_error.error.as_deref(),
        Some("boom"),
        "the record error slot sees the same raw hook error"
    );
    assert!(entries(&log, "success", "update").is_empty());

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/hook_update_model_abort/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(viewed["title"], "stored");
}

#[tokio::test]
async fn delete_before_hook_error_returns_the_delete_400() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_delete_abort", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "kept").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_delete
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/hook_delete_abort/records/{id}"),
        Value::Null,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"],
        "Failed to delete record. Make sure that the record is not part of a required relation reference.",
        "a delete-hook error must use PocketBase's record-delete 400 envelope"
    );
    let error = assert_single(&log, "error", "delete");
    assert_eq!(
        error.error.as_deref(),
        Some("boom"),
        "the record error event carries the raw hook error, not the envelope"
    );
    assert!(entries(&log, "success", "delete").is_empty());

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/hook_delete_abort/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the row must survive: {viewed}");
    assert_eq!(viewed["title"], "kept");
}

#[tokio::test]
async fn delete_model_stage_hook_error_returns_the_delete_400() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "hook_delete_model_abort", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "kept").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_error!(app, log, on_model_after_delete_error, "delete");
    app.hooks_mut()
        .on_model_delete
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/hook_delete_model_abort/records/{id}"),
        Value::Null,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"],
        "Failed to delete record. Make sure that the record is not part of a required relation reference."
    );
    let model_error = assert_single_model_error(&log, "delete", "hook_delete_model_abort");
    assert_eq!(
        model_error.error.as_deref(),
        Some("boom"),
        "OnModelAfterDeleteError carries the raw hook error, not the envelope"
    );
    let record_error = assert_single(&log, "error", "delete");
    assert_eq!(
        record_error.error.as_deref(),
        Some("boom"),
        "the record error slot sees the same raw hook error"
    );
    assert!(entries(&log, "success", "delete").is_empty());

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/hook_delete_model_abort/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the row must survive: {viewed}");
    assert_eq!(viewed["title"], "kept");
}

#[tokio::test]
async fn model_create_error_hook_carries_the_raw_hook_error() {
    let mut app = test_app().await;
    base_collection(&app, "hook_model_raw_error", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_error!(app, log, on_model_after_create_error, "create");
    app.hooks_mut()
        .on_model_create
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_model_raw_error/records",
        json!({"title": "never written"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to create record.",
        "the HTTP response keeps PocketBase's record-create envelope"
    );
    let model_error = assert_single_model_error(&log, "create", "hook_model_raw_error");
    assert_eq!(
        model_error.error.as_deref(),
        Some("boom"),
        "OnModelAfterCreateError carries the raw hook error, not the envelope"
    );
    let record_error = assert_single(&log, "error", "create");
    assert_eq!(
        record_error.error.as_deref(),
        Some("boom"),
        "the record error slot sees the same raw hook error"
    );
    assert!(entries(&log, "success", "create").is_empty());

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/hook_model_raw_error/records",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed["totalItems"], 0,
        "the aborted model-stage write must not persist"
    );
}

#[tokio::test]
async fn model_create_error_hook_keeps_the_underlying_failure_text_for_a_unique_conflict() {
    let mut app = test_app().await;
    let mut collection = Collection::new_base("hook_model_unique_error");
    collection.add_field(Field::text("title"));
    collection.add_index("idx_hook_model_unique_error_title", true, "title", "");
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_error!(app, log, on_model_after_create_error, "create");
    let app = Arc::new(app);

    let (status, first) = send(
        &app,
        Method::POST,
        "/api/collections/hook_model_unique_error/records",
        json!({"title": "same"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "seed response: {first}");
    log.lock().unwrap().clear();

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_model_unique_error/records",
        json!({"title": "same"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");
    let model_error = assert_single_model_error(&log, "create", "hook_model_unique_error");
    let text = model_error
        .error
        .as_deref()
        .expect("the model error event carries text");
    assert_eq!(
        text, "Failed to create record.",
        "a database/validation failure keeps the pipeline's prepared text"
    );
    assert_ne!(
        text, GENERIC_HOOK_MESSAGE,
        "a known failure must not collapse into PocketBase's generic fallback"
    );
    let record_error = assert_single(&log, "error", "create");
    assert_eq!(
        record_error.error.as_deref(),
        Some(text),
        "both error slots report the same failure text"
    );
    assert!(entries(&log, "success", "create").is_empty());
}

/// A write SQLite itself rejects (a partial unique index the app-level probe
/// skips) must expose the driver text on both error events while keeping the
/// pipeline message in `error`.
#[tokio::test]
async fn model_and_record_error_events_expose_the_raw_driver_text() {
    let mut app = test_app().await;
    let mut collection = Collection::new_base("hook_driver_raw");
    collection.add_field(Field::text("title"));
    collection.add_index(
        "idx_hook_driver_raw_title",
        true,
        "`title`",
        "`title` != ''",
    );
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_error!(app, log, on_model_after_create_error, "create");
    let app = Arc::new(app);

    let (status, first) = send(
        &app,
        Method::POST,
        "/api/collections/hook_driver_raw/records",
        json!({"title": "same"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "seed response: {first}");
    log.lock().unwrap().clear();

    // The partial unique index is not covered by the app-level probe, so the
    // INSERT reaches SQLite and fails on the constraint.
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_driver_raw/records",
        json!({"title": "same"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to create record.");

    let model_error = assert_single_model_error(&log, "create", "hook_driver_raw");
    assert_eq!(
        model_error.error.as_deref(),
        Some("Failed to create record."),
        "the pipeline message stays in the event's error field"
    );
    let raw = model_error
        .raw
        .as_deref()
        .expect("the model error event exposes the driver text");
    assert!(
        raw.to_ascii_lowercase()
            .contains("unique constraint failed"),
        "the raw text names the SQLite constraint, got {raw:?}"
    );

    let record_error = assert_single(&log, "error", "create");
    assert_eq!(
        record_error.error.as_deref(),
        Some("Failed to create record."),
        "both slots keep the pipeline message"
    );
    assert_eq!(
        record_error.raw.as_deref(),
        Some(raw),
        "both slots expose the same driver text"
    );
    assert!(entries(&log, "success", "create").is_empty());
}

/// Row count for a raw `SELECT COUNT(*)` probe.
async fn db_count(app: &App, sql: &str) -> i64 {
    let sql = sql.to_owned();
    app.db()
        .with_conn(move |conn| conn.query_row(&sql, [], |row| row.get::<_, i64>(0)))
        .await
        .expect("count rows")
}

/// First row's `title` (a `NULL` empty table returns `None`).
async fn db_title(app: &App, sql: &str) -> Option<String> {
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
        .expect("read title")
}

/// Binds the request chain's terminal `e.Next()` call.
fn chain_next(app: &mut App) {
    app.hooks_mut()
        .on_record_create_request
        .bind(|event| Box::pin(async move { event.next().await }));
}

// ---------------------------------------------------------------------------
// Request-hook chains (PocketBase's `e.Next()` + one-off default handler)
// ---------------------------------------------------------------------------

/// A `next()` call runs the default create pipeline and the after-success slot.
///
/// PocketBase's `OnRecordCreateRequest().Trigger(event, recordCreate)`
/// (`apis/record_crud.go:374`) makes `recordCreate` the chain's terminal
/// element; a handler that calls `e.Next()` therefore writes the row and the
/// model/record after-success hooks still fire exactly once.
#[tokio::test]
async fn create_request_chain_next_runs_the_default_and_the_success_hook() {
    let mut app = test_app().await;
    base_collection(&app, "hook_chain_create_next", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    chain_next(&mut app);
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_chain_create_next/records",
        json!({"title": "written"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(created["title"], "written");
    let id = created["id"].as_str().expect("created id");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_chain_create_next").await,
        1,
        "next() must run the default create pipeline"
    );
    let success = assert_single(&log, "success", "create");
    assert_eq!(success.id, id);
    assert_eq!(success.title.as_deref(), Some("written"));
}

/// Returning without `next()` answers Go's un-written `200` and writes nothing.
///
/// PB's `hook.Trigger` only runs the one-off default through `e.Next()`; a
/// handler that returns first leaves the request unanswered, and Go's net/http
/// answers `200 OK` with an empty body.
#[tokio::test]
async fn create_request_chain_without_next_answers_the_empty_200_and_writes_nothing() {
    let mut app = test_app().await;
    base_collection(&app, "hook_chain_create_skip", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    app.hooks_mut()
        .on_record_create_request
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_chain_create_skip/records",
        json!({"title": "must not be stored"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "no response written means 200");
    assert_eq!(
        body,
        Value::Null,
        "the stopped chain answers an empty body, not a JSON document"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_chain_create_skip").await,
        0,
        "the default create pipeline must not run"
    );
    assert!(entries(&log, "before", "create").is_empty());
    assert!(entries(&log, "success", "create").is_empty());
}

/// A handler may mutate `event.record` before `next()`; the default writes it.
///
/// PocketBase's default handler re-binds the form to the event record
/// (`form.SetRecord(e.Record)`, `apis/record_crud.go:378`), so the mutation is
/// part of the values that are validated and persisted.
#[tokio::test]
async fn create_request_chain_handler_record_mutation_before_next_is_persisted() {
    let mut app = test_app().await;
    base_collection(
        &app,
        "hook_chain_create_mutation",
        vec![Field::text("title")],
    )
    .await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event
            .record
            .as_mut()
            .expect("a create request carries a record")
            .set("title", "from-hook");
        Box::pin(async move { event.next().await })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_chain_create_mutation/records",
        json!({"title": "submitted"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(
        created["title"], "from-hook",
        "the response carries the handler's value"
    );
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_chain_create_mutation LIMIT 1").await,
        Some("from-hook".to_owned()),
        "the handler's pre-next() record mutation must be persisted"
    );
}

/// A `next()`-less typed error aborts with its own status and writes nothing.
///
/// `Error::api` is Go's `e.ForbiddenError()`: the request-stage mapping renders
/// it verbatim (`hook_errors::hook_error`), and the default never runs.
#[tokio::test]
async fn create_request_chain_typed_error_before_next_answers_403_and_writes_nothing() {
    let mut app = test_app().await;
    base_collection(&app, "hook_chain_create_403", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|_| {
        Box::pin(async {
            Err(ferrobase_core::Error::api(
                403,
                "nope",
                json!({"reason": "chain"}),
            ))
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_chain_create_403/records",
        json!({"title": "never written"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "chain"}));
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_chain_create_403").await,
        0,
        "an error before next() must not run the default write"
    );
}

/// The update request is a chain too: `next()` runs the update pipeline.
#[tokio::test]
async fn update_request_chain_next_runs_the_default_write() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "hook_chain_update_next", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "stored").await;

    app.hooks_mut()
        .on_record_update_request
        .bind(|event| Box::pin(async move { event.next().await }));
    let app = Arc::new(app);

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_chain_update_next/records/{id}"),
        json!({"title": "patched"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "patched");
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_chain_update_next LIMIT 1").await,
        Some("patched".to_owned()),
        "next() must run the default update pipeline"
    );
}

/// Without `next()` the update pipeline never runs and the row keeps its value.
#[tokio::test]
async fn update_request_chain_without_next_keeps_the_stored_row() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "hook_chain_update_skip", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "stored").await;

    app.hooks_mut()
        .on_record_update_request
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_chain_update_skip/records/{id}"),
        json!({"title": "must not be stored"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, Value::Null, "the stopped chain answers an empty body");
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_chain_update_skip LIMIT 1").await,
        Some("stored".to_owned()),
        "the row must survive a stopped update chain"
    );
}

/// The delete request is a chain too: `next()` runs the delete pipeline.
#[tokio::test]
async fn delete_request_chain_next_runs_the_default_delete() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "hook_chain_delete_next", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "gone").await;

    app.hooks_mut()
        .on_record_delete_request
        .bind(|event| Box::pin(async move { event.next().await }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/hook_chain_delete_next/records/{id}"),
        Value::Null,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_chain_delete_next").await,
        0,
        "next() must run the default delete pipeline"
    );
}

/// Without `next()` the delete pipeline never runs and the row survives.
#[tokio::test]
async fn delete_request_chain_without_next_keeps_the_row() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "hook_chain_delete_skip", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "kept").await;

    app.hooks_mut()
        .on_record_delete_request
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/hook_chain_delete_skip/records/{id}"),
        Value::Null,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, Value::Null, "the stopped chain answers an empty body");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_chain_delete_skip").await,
        1,
        "the row must survive a stopped delete chain"
    );
}

/// A `DELETE` request handler can answer the request itself: PocketBase's
/// `e.Written()` response slot wins over the stopped chain, and nothing is
/// deleted.
#[tokio::test]
async fn delete_request_chain_stored_response_wins_and_keeps_the_row() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "hook_chain_delete_response",
        vec![Field::text("title")],
    )
    .await;
    let id = seed_service_record(&app, &collection, "kept").await;

    app.hooks_mut().on_record_delete_request.bind(|event| {
        event
            .set_json(
                StatusCode::IM_A_TEAPOT,
                json!({"message": "answered by the delete request hook"}),
            )
            .expect("the payload serializes");
        // No `next()`: the stored response wins, the default delete is skipped.
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/hook_chain_delete_response/records/{id}"),
        Value::Null,
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::IM_A_TEAPOT,
        "a stored response must win over a stopped delete chain: {body}"
    );
    assert_eq!(body["message"], "answered by the delete request hook");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_chain_delete_response").await,
        1,
        "the handler's own response must skip the default delete"
    );
}

/// A create-request hook can read the submitted body through
/// `event.request().json::<T>()` (PocketBase's `e.RequestInfo.Body`).
#[tokio::test]
async fn create_request_chain_event_request_body_is_readable() {
    let mut app = test_app().await;
    base_collection(&app, "hook_chain_body", vec![Field::text("title")]).await;

    let seen: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&seen);
    app.hooks_mut().on_record_create_request.bind(move |event| {
        let captured = Arc::clone(&captured);
        Box::pin(async move {
            let body = event
                .request()
                .expect("request context")
                .json::<Value>()
                .expect("json body");
            *captured.lock().unwrap() = Some(body);
            event.next().await
        })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_chain_body/records",
        json!({"title": "from-body"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "create response: {created}");
    let body = seen.lock().unwrap().clone().expect("hook read the body");
    assert_eq!(body["title"], "from-body");
}

/// A **files-less** multipart create still exposes the decoded body to the
/// request hook (PocketBase's `e.RequestInfo()` binds the form before the hook).
///
/// Regression guard for the upload-snapshot early return: it used to drop the
/// body snapshot whenever the form had no file part, so `request().json()` was
/// `None` for a text-only multipart create.
#[tokio::test]
async fn multipart_create_without_files_keeps_the_body_snapshot() {
    /// `(body byte length, decoded JSON)` as seen by the request hook.
    type Captured = (Option<usize>, Value);

    let mut app = test_app().await;
    base_collection(&app, "hook_multipart_text", vec![Field::text("title")]).await;

    let seen: Arc<Mutex<Option<Captured>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&seen);
    app.hooks_mut().on_record_create_request.bind(move |event| {
        let captured = Arc::clone(&captured);
        Box::pin(async move {
            let request = event.request().expect("request context");
            let body = request.json::<Value>().expect("multipart body snapshot");
            *captured.lock().unwrap() = Some((request.body_bytes().map(|bytes| bytes.len()), body));
            event.next().await
        })
    });
    let app = Arc::new(app);

    let boundary = "ferrobase-record-text-only-boundary";
    let multipart = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nno file parts\r\n--{boundary}--\r\n"
    );
    let response = router(Arc::clone(&app))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/collections/hook_multipart_text/records")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(multipart))
                .expect("request"),
        )
        .await
        .expect("router response");
    assert_eq!(response.status(), StatusCode::OK);

    let (body_len, body) = seen.lock().unwrap().clone().expect("create hook fired");
    assert_eq!(body, json!({"title": "no file parts"}));
    assert!(
        body_len.is_some_and(|len| len > 0),
        "the multipart body snapshot must be kept even without file parts"
    );
}

/// An update write failure fires the record after-error slot inside the write
/// transaction: the event app is transactional, it can read the uncommitted row
/// the failing hook wrote, its own error never masks the original envelope, and
/// the rollback leaves the stored row untouched.
#[tokio::test]
async fn update_error_sees_the_transaction_and_keeps_the_original_failure() {
    use ferrobase_core::hooks::hook_error;

    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_tx_update", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "stored").await;

    #[derive(Debug, Default)]
    struct Observed {
        transactional: bool,
        probe: Option<i64>,
        error: Option<String>,
    }
    let observed: Arc<Mutex<Observed>> = Arc::new(Mutex::new(Observed::default()));

    // The execute slot runs inside the write transaction: write a probe row
    // through the scoped app, then fail the write before the UPDATE SQL.
    app.hooks_mut().on_record_update_execute.bind(move |event| {
        if event.record.collection().name != "hook_tx_update" {
            return Box::pin(async { Ok(()) });
        }
        let tx_app = event.app().expect("execute hook app");
        Box::pin(async move {
            tx_app
                .db()
                .with_write(|conn| {
                    conn.execute(
                        "INSERT INTO hook_tx_update (id, title) \
                             VALUES ('uprobe', 'pending')",
                        [],
                    )
                })
                .await?;
            Err(hook_error("update boom"))
        })
    });

    let seen = Arc::clone(&observed);
    app.hooks_mut().on_record_update_error.bind(move |event| {
        if event.record.collection().name != "hook_tx_update" {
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
                        "SELECT COUNT(*) FROM hook_tx_update WHERE id = 'uprobe'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                })
                .await
                .ok();
            let mut observed = seen.lock().unwrap();
            observed.transactional = after_app.is_transactional();
            observed.probe = probe;
            observed.error = Some(error);
            Err(hook_error("record after boom"))
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_tx_update/records/{id}"),
        json!({"title": "never written"}),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to update record.",
        "the record error handler's own error must not replace the write failure"
    );

    let (transactional, probe, after_error) = {
        let observed = observed.lock().unwrap();
        (
            observed.transactional,
            observed.probe,
            observed.error.clone(),
        )
    };
    assert!(
        transactional,
        "the record after-error slot must receive the transaction-bound app"
    );
    assert_eq!(
        probe,
        Some(1),
        "after-error must see the uncommitted probe row"
    );
    assert_eq!(after_error.as_deref(), Some("update boom"));

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/hook_tx_update/records/{id}"),
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "view response: {viewed}");
    assert_eq!(
        viewed["title"], "stored",
        "the failed update must roll back"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_tx_update").await,
        1,
        "the probe row and the failed update both roll back"
    );
}

/// A cascade failure fires the record after-error slot inside the delete
/// transaction: the app is transactional and the row is already deleted
/// (uncommitted); the rollback restores it.
#[tokio::test]
async fn delete_error_sees_the_uncommitted_cascade_and_rolls_it_back() {
    let mut app = test_app().await;
    let posts = base_collection(&app, "hook_tx_posts", vec![Field::text("title")]).await;
    let comments = base_collection(
        &app,
        "hook_tx_comments",
        vec![
            Field::relation("post", posts.id.clone(), 1).with_required(true),
            Field::text("body"),
        ],
    )
    .await;

    let mut post = Record::new(Arc::clone(&posts));
    post.set("title", "kept");
    app.record_service()
        .save(&mut post, None)
        .await
        .expect("seed post");
    let post_id = post.id().to_owned();

    let mut comment = Record::new(Arc::clone(&comments));
    comment.set("post", json!(post_id));
    comment.set("body", "child");
    app.record_service()
        .save(&mut comment, None)
        .await
        .expect("seed comment");

    #[derive(Debug, Default)]
    struct Observed {
        transactional: bool,
        remaining: Option<i64>,
        raw: Option<String>,
    }
    let observed: Arc<Mutex<Observed>> = Arc::new(Mutex::new(Observed::default()));

    let seen = Arc::clone(&observed);
    let id_for_hook = post_id.clone();
    app.hooks_mut().on_record_delete_error.bind(move |event| {
        if event.record.collection().name != "hook_tx_posts" {
            return Box::pin(async { Ok(()) });
        }
        let after_app = event.app().expect("after-error app");
        let seen = Arc::clone(&seen);
        let raw = event.raw.clone();
        let id = id_for_hook.clone();
        Box::pin(async move {
            // The cascade already deleted the row, but the transaction is still
            // open: the scoped app sees zero rows.
            let remaining = after_app
                .db()
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM hook_tx_posts WHERE id = ?1",
                        [&id],
                        |row| row.get::<_, i64>(0),
                    )
                })
                .await
                .ok();
            let mut observed = seen.lock().unwrap();
            observed.transactional = after_app.is_transactional();
            observed.remaining = remaining;
            observed.raw = raw;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/hook_tx_posts/records/{post_id}"),
        Value::Null,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"],
        "Failed to delete record. Make sure that the record is not part of a required relation reference."
    );

    let (transactional, remaining, raw) = {
        let observed = observed.lock().unwrap();
        (
            observed.transactional,
            observed.remaining,
            observed.raw.clone(),
        )
    };
    assert!(
        transactional,
        "the delete after-error slot must receive the transaction-bound app"
    );
    assert_eq!(
        remaining,
        Some(0),
        "the row is already deleted inside the open transaction"
    );
    assert!(
        raw.as_deref()
            .is_some_and(|raw| raw.contains("required reference")),
        "the event keeps the cascade failure text: {raw:?}"
    );

    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_tx_posts").await,
        1,
        "the rolled-back cascade must restore the deleted row"
    );
}

/// `OnRecordEnrich` may redact a field per response (`Record.hide`) and attach
/// computed data that is never persisted (`Record.with_custom_data(true)`).
///
/// The hidden value stays in the database row: only this response instance is
/// redacted, never the schema or the stored data.
#[tokio::test]
async fn enrich_can_hide_a_field_and_attach_custom_data() {
    let mut app = test_app().await;
    let _collection = base_collection(
        &app,
        "enrich_visibility",
        vec![Field::text("title"), Field::text("role")],
    )
    .await;

    app.hooks_mut().on_record_enrich.bind(|event| {
        // PocketBase's documented enrich idiom:
        // record.Hide("role") + record.WithCustomData(true) + record.Set(...).
        event.record.hide("role");
        event.record.with_custom_data(true);
        event.record.set("computedScore", json!(42));
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/enrich_visibility/records",
        json!({ "title": "redacted", "role": "admin" }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["title"], "redacted");
    assert!(
        created.get("role").is_none(),
        "the enrich hook hid `role` from the response: {created}"
    );
    assert_eq!(
        created["computedScore"],
        json!(42),
        "WithCustomData(true) exports the non-persisted computed field: {created}"
    );

    // The stored row still has the hidden value; only serialization changed.
    let id = created["id"].as_str().expect("created id").to_owned();
    let stored_role: String = app
        .db()
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT role FROM enrich_visibility WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )
        })
        .await
        .expect("stored role");
    assert_eq!(stored_role, "admin", "the row must keep the hidden value");

    // The same rules apply to a list response.
    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/enrich_visibility/records",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let item = &listed["items"][0];
    assert!(item.get("role").is_none(), "{listed}");
    assert_eq!(item["computedScore"], json!(42), "{listed}");
}

/// A record save nested in a surrounding transaction reports its success slots
/// only after the **outermost** commit (PocketBase runs `OnModelAfter*Success`
/// through `txInfo.OnComplete`, `core/db.go:337-372`).
#[tokio::test]
async fn nested_transaction_commit_fires_success_once_after_the_outer_commit() {
    let mut app = test_app().await;
    base_collection(&app, "hook_nested_commit", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_success!(app, log, on_model_after_create_success, "create");
    let app = Arc::new(app);

    let commit_log = Arc::clone(&log);
    let (status, created) = app
        .transaction_scoped(
            move |tx_app| async move {
                let response = send(
                    &tx_app,
                    Method::POST,
                    "/api/collections/hook_nested_commit/records",
                    json!({"title": "nested"}),
                    None,
                )
                .await;
                assert!(
                    entries(&commit_log, "success", "create").is_empty(),
                    "the record success slot must wait for the outer commit"
                );
                assert!(
                    entries(&commit_log, "model-success", "create").is_empty(),
                    "the model success slot must wait for the outer commit"
                );
                Ok::<_, ApiError>(response)
            },
            |error| ApiError::internal(error.to_string()),
        )
        .await
        .expect("the outer transaction commits");

    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_single(&log, "success", "create");
    assert_single(&log, "model-success", "create");
    assert!(
        entries(&log, "error", "create").is_empty(),
        "a committed save must not fire the error slot"
    );
    assert!(
        entries(&log, "model-error", "create").is_empty(),
        "a committed save must not fire the model error slot"
    );
}

/// A save nested in a surrounding transaction that rolls back reports the
/// error slots instead of the success ones, with no success event at all.
#[tokio::test]
async fn nested_transaction_rollback_fires_error_instead_of_success() {
    let mut app = test_app().await;
    base_collection(&app, "hook_nested_rollback", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_success!(app, log, on_model_after_create_success, "create");
    bind_model_error!(app, log, on_model_after_create_error, "create");
    let app = Arc::new(app);

    let rollback_log = Arc::clone(&log);
    let result = app
        .transaction_scoped(
            move |tx_app| async move {
                let (status, _) = send(
                    &tx_app,
                    Method::POST,
                    "/api/collections/hook_nested_rollback/records",
                    json!({"title": "rolled back"}),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert!(
                    entries(&rollback_log, "success", "create").is_empty(),
                    "the success slot must wait for the outer commit"
                );
                Err::<(), ApiError>(ApiError::bad_request("forced rollback"))
            },
            |error| ApiError::internal(error.to_string()),
        )
        .await;
    assert!(result.is_err(), "the outer transaction rolls back");

    assert!(
        entries(&log, "success", "create").is_empty(),
        "a rolled-back save fires no record success slot: {:?}",
        log.lock().unwrap()
    );
    assert!(
        entries(&log, "model-success", "create").is_empty(),
        "a rolled-back save fires no model success slot"
    );
    let record_error = assert_single(&log, "error", "create");
    assert_eq!(
        record_error.error.as_deref(),
        Some("The surrounding transaction was rolled back."),
        "the record error slot reports the rollback"
    );
    let model_error = assert_single_model_error(&log, "create", "hook_nested_rollback");
    assert_eq!(
        model_error.error.as_deref(),
        Some("The surrounding transaction was rolled back."),
        "the model error slot reports the rollback"
    );

    // The row itself was rolled back with the transaction.
    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/hook_nested_rollback/records",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["totalItems"], 0, "the rolled-back row must be gone");
}

/// Nesting two transaction scopes still defers the save's success slots to the
/// **only** commit that owns the write (the outermost one).
#[tokio::test]
async fn only_the_outermost_nested_transaction_fires_success() {
    let mut app = test_app().await;
    base_collection(&app, "hook_nested_two", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_success!(app, log, on_model_after_create_success, "create");
    let app = Arc::new(app);

    let nested_log = Arc::clone(&log);
    app.transaction_scoped(
        move |outer| async move {
            outer
                .transaction_scoped(
                    |middle| async move {
                        let (status, _) = send(
                            &middle,
                            Method::POST,
                            "/api/collections/hook_nested_two/records",
                            json!({"title": "two levels"}),
                            None,
                        )
                        .await;
                        assert_eq!(status, StatusCode::OK);
                        Ok::<_, ApiError>(())
                    },
                    |error| ApiError::internal(error.to_string()),
                )
                .await
                .expect("the middle scope reuses the outer transaction");
            assert!(
                entries(&nested_log, "success", "create").is_empty(),
                "the middle scope must not fire the save's success slot"
            );
            assert!(
                entries(&nested_log, "model-success", "create").is_empty(),
                "the middle scope must not fire the save's model success slot"
            );
            Ok::<_, ApiError>(())
        },
        |error| ApiError::internal(error.to_string()),
    )
    .await
    .expect("the outer transaction commits");

    assert_single(&log, "success", "create");
    assert_single(&log, "model-success", "create");
    assert!(entries(&log, "error", "create").is_empty());
}

/// The update pipeline's validate and execute stage defaults run **inside**
/// `event.next()`: a model-validate handler observes the record validate pass
/// only after its `next()` returns, and a model-execute handler observes the
/// record execute pass the same way (PocketBase's nested save body,
/// `core/db.go:262-336`).
#[tokio::test]
async fn update_validate_and_execute_defaults_run_inside_next() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "hook_stage_order", vec![Field::text("title")]).await;
    let id = seed_service_record(&app, &collection, "old").await;
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));

    let log = Arc::clone(&order);
    app.hooks_mut().on_model_validate.bind(move |event| {
        let log = Arc::clone(&log);
        let table = event.table_name().to_owned();
        Box::pin(async move {
            if table != "hook_stage_order" {
                return event.next().await;
            }
            log.lock().unwrap().push("model-validate:before");
            event.next().await?;
            log.lock().unwrap().push("model-validate:after");
            Ok(())
        })
    });
    let log = Arc::clone(&order);
    app.hooks_mut().on_record_validate.bind(move |event| {
        let log = Arc::clone(&log);
        let table = event.record.collection().name.clone();
        Box::pin(async move {
            if table == "hook_stage_order" {
                log.lock().unwrap().push("record-validate");
            }
            Ok(())
        })
    });
    let log = Arc::clone(&order);
    app.hooks_mut().on_model_update_execute.bind(move |event| {
        let log = Arc::clone(&log);
        let table = event.table_name().to_owned();
        Box::pin(async move {
            if table != "hook_stage_order" {
                return event.next().await;
            }
            log.lock().unwrap().push("model-execute:before");
            event.next().await?;
            log.lock().unwrap().push("model-execute:after");
            Ok(())
        })
    });
    let log = Arc::clone(&order);
    app.hooks_mut().on_record_update_execute.bind(move |event| {
        let log = Arc::clone(&log);
        let table = event.record.collection().name.clone();
        Box::pin(async move {
            if table == "hook_stage_order" {
                log.lock().unwrap().push("record-execute");
            }
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_stage_order/records/{id}"),
        json!({"title": "updated"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["title"], "updated");

    assert_eq!(
        order.lock().unwrap().as_slice(),
        [
            "model-validate:before",
            "record-validate",
            "model-validate:after",
            "model-execute:before",
            "record-execute",
            "model-execute:after",
        ],
        "the validate/execute stage bodies must run inside next()"
    );
}

/// Regression (w33): sequential record writes inside a **nested** transaction
/// must fit libtest's default test-thread stack.
///
/// Before w33 a single `RecordService::save` nested in `transaction_scoped`
/// overflowed the stack (`thread ... has overflowed its stack`, SIGABRT): the
/// three record-path model chains inlined their stage bodies, so each
/// transaction wrapper copied the whole save state machine onto the stack, and
/// two sequential saves on top of a nested scope exceeded the 2 MiB default.
/// The stage futures are boxed now ([`records`]' `Box::pin` stage boundaries),
/// which keeps every poll frame small.
///
/// This test must pass on the **default** stack: do not "fix" a failure here by
/// raising `RUST_MIN_STACK` — that hides an inlined-future regression.
#[tokio::test]
async fn nested_transaction_sequential_creates_and_updates_fit_the_default_stack() {
    let mut app = test_app().await;
    base_collection(&app, "hook_nested_writes", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    bind_model_success!(app, log, on_model_after_create_success, "create");
    bind_model_success!(app, log, on_model_after_update_success, "update");
    let app = Arc::new(app);

    // Two nested scopes: the inner one joins the outer transaction, so the
    // writes run through the deepest chain the tx wrappers can produce.
    let commit_log = Arc::clone(&log);
    let created_ids = app
        .transaction_scoped(
            move |outer| async move {
                outer
                    .transaction_scoped(
                        move |scoped| async move {
                            let service = scoped.record_service();
                            let collection =
                                scoped.collection("hook_nested_writes").expect("collection");
                            let mut ids = Vec::new();
                            for title in ["first", "second"] {
                                let mut record = Record::new(collection.clone());
                                record.set("title", title);
                                let outcome = service.save(&mut record, None).await?;
                                assert!(outcome.created, "the first save creates {title}");
                                ids.push(record.id().to_owned());
                            }
                            assert!(
                                entries(&commit_log, "success", "create").is_empty(),
                                "the create success slots wait for the outer commit"
                            );
                            for (index, id) in ids.iter().enumerate() {
                                let mut record = service
                                    .find_by_id(&collection, id)
                                    .await?
                                    .expect("the created row is visible inside the transaction");
                                record.set("title", format!("updated {index}"));
                                let outcome = service.save(&mut record, None).await?;
                                assert!(
                                    !outcome.created,
                                    "saving a loaded record updates the existing row"
                                );
                            }
                            assert!(
                                entries(&commit_log, "success", "update").is_empty(),
                                "the update success slots wait for the outer commit"
                            );
                            Ok::<_, ApiError>(ids)
                        },
                        |error| ApiError::internal(error.to_string()),
                    )
                    .await
            },
            |error| ApiError::internal(error.to_string()),
        )
        .await
        .expect("the outer transaction commits");
    assert_eq!(created_ids.len(), 2);

    // Both writes committed with the update applied, and every after-success
    // slot fired exactly once after the outer commit.
    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/hook_nested_writes/records",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {listed}");
    assert_eq!(listed["totalItems"], 2);
    let mut titles: Vec<&str> = listed["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item.get("title").and_then(Value::as_str))
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["updated 0", "updated 1"]);
    for id in &created_ids {
        assert!(
            listed["items"]
                .as_array()
                .expect("items")
                .iter()
                .any(|item| item["id"] == json!(id)),
            "the transaction committed both rows: {listed}"
        );
    }
    assert_eq!(entries(&log, "success", "create").len(), 2);
    assert_eq!(entries(&log, "success", "update").len(), 2);
    assert_eq!(entries(&log, "model-success", "create").len(), 2);
    assert_eq!(entries(&log, "model-success", "update").len(), 2);
    assert!(entries(&log, "error", "create").is_empty());
    assert!(entries(&log, "error", "update").is_empty());
    assert!(entries(&log, "model-error", "create").is_empty());
    assert!(entries(&log, "model-error", "update").is_empty());
}

// ---------------------------------------------------------------------------
// F1 — the record/model value sync on the service pipeline.
//
// `RecordService::save` creates through `create_record_internal` and updates
// through the shared update pipeline, so both paths run the same
// `OnModelValidate` default body. PocketBase keeps one `*core.Record` behind
// the record and model events (`core/record_model.go:75-90`,
// `core/events.go:273-287`): a model handler at default priority that calls
// `event.next()` reads the `OnRecordValidate` repair afterwards.
// ---------------------------------------------------------------------------

/// `(title before next(), title after next())` captured by the model-validate
/// observer.
type ValidateTitles = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

#[tokio::test]
async fn service_model_validate_handler_sees_the_record_validate_repair_after_next() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "hook_model_validate_sync", vec![Field::text("title")]).await;
    let tag = collection.name.clone();
    app.hooks_mut()
        .on_record_validate
        .bind_tagged(tag.clone(), 0, |event| {
            Box::pin(async move {
                event.record.set("title", "repaired");
                Ok(())
            })
        });
    let seen: ValidateTitles = Arc::new(Mutex::new(Vec::new()));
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
    let app = Arc::new(app);

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "submitted");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create through the service");
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_model_validate_sync")
            .await
            .as_deref(),
        Some("repaired"),
        "the internal create applies the record-validate repair"
    );

    record.set("title", "submitted-again");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("update through the service");
    assert_eq!(
        db_title(&app, "SELECT title FROM hook_model_validate_sync")
            .await
            .as_deref(),
        Some("repaired"),
        "the update path applies the record-validate repair"
    );
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [
            (Some("submitted".to_owned()), Some("repaired".to_owned())),
            (
                Some("submitted-again".to_owned()),
                Some("repaired".to_owned())
            ),
        ],
        "the service create and update both sync the repair after next()"
    );
}

/// PocketBase's `e.Record.Original()`: update/delete success handlers read the
/// row as it was stored before the write; a create has no previous row.
#[tokio::test]
async fn success_events_expose_the_pre_write_row() {
    let mut app = test_app().await;
    let items = base_collection(&app, "hook_original", vec![Field::text("title")]).await;

    type Capture = (&'static str, Option<String>, Option<Value>, String);
    let seen: Arc<Mutex<Vec<Capture>>> = Arc::new(Mutex::new(Vec::new()));

    let log = Arc::clone(&seen);
    app.hooks_mut().on_record_create_success.bind(move |event| {
        let log = Arc::clone(&log);
        let capture = (
            "create",
            event.original_str("title"),
            event.original_json(),
            event.record.get_str("title"),
        );
        Box::pin(async move {
            log.lock().unwrap().push(capture);
            Ok(())
        })
    });

    let log = Arc::clone(&seen);
    app.hooks_mut().on_record_update_success.bind(move |event| {
        let log = Arc::clone(&log);
        let capture = (
            "update",
            event.original_str("title"),
            event.original_json(),
            event.record.get_str("title"),
        );
        Box::pin(async move {
            log.lock().unwrap().push(capture);
            Ok(())
        })
    });

    let log = Arc::clone(&seen);
    app.hooks_mut().on_record_delete_success.bind(move |event| {
        let log = Arc::clone(&log);
        let capture = (
            "delete",
            event.original_str("title"),
            event.original_json(),
            event.record.get_str("title"),
        );
        Box::pin(async move {
            log.lock().unwrap().push(capture);
            Ok(())
        })
    });

    // A before hook rewrites the field: `original` must stay the stored row,
    // not the value this handler writes.
    app.hooks_mut().on_record_update.bind(move |event| {
        event.record.set("title", "hooked");
        Box::pin(async move { Ok(()) })
    });

    let mut record = Record::new(Arc::clone(&items));
    record.set("title", "old");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create");
    let id = record.id().to_owned();

    record.set("title", "new");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("update");

    app.record_service()
        .delete(&record, None)
        .await
        .expect("delete");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3, "one success event per write: {seen:?}");

    assert_eq!(seen[0].0, "create");
    assert_eq!(seen[0].1, None, "a create has no original row");
    assert!(seen[0].2.is_none());
    assert_eq!(seen[0].3, "old");

    assert_eq!(seen[1].0, "update");
    assert_eq!(
        seen[1].1.as_deref(),
        Some("old"),
        "the update sees the pre-write title"
    );
    let update_json = seen[1].2.as_ref().expect("update original json");
    assert_eq!(update_json["id"], json!(id));
    assert_eq!(update_json["title"], json!("old"));
    assert_eq!(
        seen[1].3, "hooked",
        "the success record carries the before-hook rewrite"
    );

    assert_eq!(seen[2].0, "delete");
    assert_eq!(
        seen[2].1.as_deref(),
        Some("hooked"),
        "the delete sees the row as it was before the delete"
    );
    assert_eq!(
        seen[2].2.as_ref().expect("delete original json")["title"],
        json!("hooked")
    );
}
