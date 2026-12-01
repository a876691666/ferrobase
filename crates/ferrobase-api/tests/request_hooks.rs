//! API request hook (`on_*_request`) integration tests.
//!
//! PocketBase has two hook layers around records: the model lifecycle hooks
//! (`OnRecordCreate`, ...) that fire inside the shared record pipeline, and the
//! API request hooks (`OnRecordCreateRequest`, `OnRecordsListRequest`, ...)
//! that fire at the start of the HTTP handlers, before body parsing, query
//! parsing or row loading. These tests pin the request-layer contract: exactly
//! one event per successful request, collection/actor/context payload, tagged
//! filtering, abort semantics and independence from the model hooks.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::router;
use ferrobase_core::{App, Config, RecordEvent, RecordRequestEvent};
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
        "ferrobase-api-request-hooks-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

/// One captured request-hook event, flattened for assertions.
#[derive(Clone, Debug)]
struct Seen {
    kind: &'static str,
    collection: String,
    record_id: Option<String>,
    actor_id: Option<String>,
    actor_collection: Option<String>,
    method: String,
    request_context: String,
}

type Log = Arc<Mutex<Vec<Seen>>>;

fn capture(event: &RecordRequestEvent, kind: &'static str) -> Seen {
    Seen {
        kind,
        collection: event.collection.name.clone(),
        record_id: event
            .record
            .as_ref()
            .map(|record| record.id().to_owned())
            .filter(|id| !id.is_empty()),
        actor_id: event.actor.as_ref().map(|actor| actor.id.clone()),
        actor_collection: event.actor.as_ref().map(|actor| actor.collection.clone()),
        method: event.context.method.clone(),
        request_context: event.context.context.clone(),
    }
}

macro_rules! bind_request {
    ($app:expr, $log:expr, $hook:ident, $kind:literal) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let seen = capture(event, $kind);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }};
}

/// Binds a recorder to every API request hook slot.
fn bind_all_request(app: &mut App, log: &Log) {
    bind_request!(app, log, on_record_create_request, "create");
    bind_request!(app, log, on_record_update_request, "update");
    bind_request!(app, log, on_record_delete_request, "delete");
    bind_request!(app, log, on_records_list_request, "list");
    bind_request!(app, log, on_record_view_request, "view");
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

/// Seeds a record through the service, bypassing the HTTP request hooks.
async fn seed_record(app: &App, collection: &Arc<Collection>, title: &str) -> String {
    let mut record = Record::new(Arc::clone(collection));
    record.set("title", title);
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");
    record.id().to_owned()
}

async fn send(
    app: &Arc<App>,
    method: Method,
    uri: &str,
    body: Option<String>,
    auth: Option<AuthContext>,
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

fn entries(log: &Log, kind: &str) -> Vec<Seen> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.kind == kind)
        .cloned()
        .collect()
}

fn assert_single(log: &Log, kind: &str) -> Seen {
    let matches = entries(log, kind);
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one {kind} request event, got {:?}",
        log.lock().unwrap()
    );
    matches.into_iter().next().unwrap()
}

fn assert_generic_500(status: StatusCode, body: &Value) {
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "response: {body}"
    );
    assert_eq!(
        body["message"], "Something went wrong while processing your request.",
        "a request-hook error must keep PocketBase's generic 500 envelope"
    );
}

#[tokio::test]
async fn create_update_delete_request_hooks_fire_once_with_actor_and_collection() {
    let mut app = test_app().await;
    base_collection(&app, "req_crud", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all_request(&mut app, &log);
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/req_crud/records",
        Some(json!({"title": "one"}).to_string()),
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    let id = created["id"].as_str().expect("created id").to_owned();

    let create = assert_single(&log, "create");
    assert_eq!(create.collection, "req_crud");
    assert_eq!(
        create.record_id, None,
        "a create request has no record/id before the body is parsed"
    );
    assert_eq!(create.actor_id.as_deref(), Some("actor_record_01"));
    assert_eq!(create.actor_collection.as_deref(), Some("hook_users"));
    assert_eq!(create.method, "POST");
    assert_eq!(create.request_context, "default");

    let (status, updated) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/req_crud/records/{id}"),
        Some(json!({"title": "two"}).to_string()),
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");

    let update = assert_single(&log, "update");
    assert_eq!(update.collection, "req_crud");
    assert_eq!(update.record_id.as_deref(), Some(id.as_str()));
    assert_eq!(update.actor_id.as_deref(), Some("actor_record_01"));
    assert_eq!(update.method, "PATCH");

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/req_crud/records/{id}"),
        None,
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {body}");

    let delete = assert_single(&log, "delete");
    assert_eq!(delete.collection, "req_crud");
    assert_eq!(delete.record_id.as_deref(), Some(id.as_str()));
    assert_eq!(delete.actor_id.as_deref(), Some("actor_record_01"));
    assert_eq!(delete.method, "DELETE");

    assert_eq!(
        log.lock().unwrap().len(),
        3,
        "exactly one request hook per operation: {:?}",
        log.lock().unwrap()
    );
}

#[tokio::test]
async fn list_and_view_request_hooks_fire_on_get() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "req_read", vec![Field::text("title")]).await;
    let id = seed_record(&app, &collection, "seed").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all_request(&mut app, &log);
    let app = Arc::new(app);

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/req_read/records?page=1",
        None,
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {listed}");
    assert_eq!(listed["totalItems"], 1);

    let list = assert_single(&log, "list");
    assert_eq!(list.collection, "req_read");
    assert_eq!(list.record_id, None);
    assert_eq!(list.actor_id.as_deref(), Some("actor_record_01"));
    assert_eq!(list.method, "GET");

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/req_read/records/{id}"),
        None,
        Some(actor()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "view response: {viewed}");
    assert_eq!(viewed["id"], id);

    let view = assert_single(&log, "view");
    assert_eq!(view.collection, "req_read");
    assert_eq!(view.record_id.as_deref(), Some(id.as_str()));
    assert_eq!(view.actor_id.as_deref(), Some("actor_record_01"));
    assert_eq!(view.method, "GET");

    assert_eq!(log.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn create_request_hook_abort_skips_body_parse_and_write() {
    let mut app = test_app().await;
    base_collection(&app, "req_abort_create", vec![Field::text("title")]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all_request(&mut app, &log);
    app.hooks_mut()
        .on_record_create_request
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    // Malformed JSON would normally be a 400; the request hook runs before the
    // body is parsed, so it aborts with the generic 500 envelope instead.
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/req_abort_create/records",
        Some("{\"title\":".to_owned()),
        None,
    )
    .await;
    assert_generic_500(status, &body);

    let create = assert_single(&log, "create");
    assert_eq!(create.collection, "req_abort_create");
    assert_eq!(create.record_id, None);

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections/req_abort_create/records",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {listed}");
    assert_eq!(
        listed["totalItems"], 0,
        "the aborted create must not persist a row"
    );
}

#[tokio::test]
async fn update_request_hook_abort_skips_body_parse_and_write() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "req_abort_update", vec![Field::text("title")]).await;
    let id = seed_record(&app, &collection, "original").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all_request(&mut app, &log);
    app.hooks_mut()
        .on_record_update_request
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    // Malformed JSON would normally be a 400; the hook runs before parsing and
    // aborts with the generic 500 instead.
    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/req_abort_update/records/{id}"),
        Some("{\"title\":".to_owned()),
        None,
    )
    .await;
    assert_generic_500(status, &body);

    let update = assert_single(&log, "update");
    assert_eq!(update.record_id.as_deref(), Some(id.as_str()));

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/req_abort_update/records/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the row must be unchanged: {viewed}"
    );
    assert_eq!(viewed["title"], "original");
}

#[tokio::test]
async fn delete_request_hook_abort_skips_the_delete() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "req_abort_delete", vec![Field::text("title")]).await;
    let id = seed_record(&app, &collection, "kept").await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all_request(&mut app, &log);
    app.hooks_mut()
        .on_record_delete_request
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/req_abort_delete/records/{id}"),
        None,
        None,
    )
    .await;
    assert_generic_500(status, &body);

    let delete = assert_single(&log, "delete");
    assert_eq!(delete.record_id.as_deref(), Some(id.as_str()));

    let (status, viewed) = send(
        &app,
        Method::GET,
        &format!("/api/collections/req_abort_delete/records/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the row must survive: {viewed}");
    assert_eq!(viewed["title"], "kept");
}

#[tokio::test]
async fn view_request_hook_abort_skips_the_row_load() {
    let mut app = test_app().await;
    base_collection(&app, "req_abort_view", vec![Field::text("title")]).await;

    app.hooks_mut()
        .on_record_view_request
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    // A missing row would normally be a 404; the aborted request hook proves
    // the row load never ran.
    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/req_abort_view/records/does_not_exist",
        None,
        None,
    )
    .await;
    assert_generic_500(status, &body);
}

#[tokio::test]
async fn list_request_hook_abort_skips_the_query_parse() {
    let mut app = test_app().await;
    base_collection(&app, "req_abort_list", vec![Field::text("title")]).await;

    app.hooks_mut()
        .on_records_list_request
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) }));
    let app = Arc::new(app);

    // `perPage=abc` would normally be a 400 from the paging parser; the hook
    // runs first, so the generic 500 wins and no query was parsed.
    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/req_abort_list/records?perPage=abc",
        None,
        None,
    )
    .await;
    assert_generic_500(status, &body);
}

#[tokio::test]
async fn model_hooks_still_fire_exactly_once_alongside_request_hooks() {
    let mut app = test_app().await;
    base_collection(&app, "req_model_once", vec![Field::text("title")]).await;

    type Order = Arc<Mutex<Vec<&'static str>>>;
    let order: Order = Arc::new(Mutex::new(Vec::new()));

    let first = Arc::clone(&order);
    app.hooks_mut().on_record_create_request.bind(move |_| {
        let first = Arc::clone(&first);
        Box::pin(async move {
            first.lock().unwrap().push("request");
            Ok(())
        })
    });
    let second = Arc::clone(&order);
    app.hooks_mut().on_record_create.bind(move |_| {
        let second = Arc::clone(&second);
        Box::pin(async move {
            second.lock().unwrap().push("model-before");
            Ok(())
        })
    });
    let third = Arc::clone(&order);
    app.hooks_mut()
        .on_record_create_success
        .bind(move |_: &mut RecordEvent| {
            let third = Arc::clone(&third);
            Box::pin(async move {
                third.lock().unwrap().push("model-success");
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/req_model_once/records",
        Some(json!({"title": "one"}).to_string()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");

    let recorded = order.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec!["request", "model-before", "model-success"],
        "the request hook wraps the model lifecycle without duplicating it"
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|entry| **entry == "model-before")
            .count(),
        1
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|entry| **entry == "model-success")
            .count(),
        1
    );
}

#[tokio::test]
async fn tagged_request_hook_only_fires_for_the_matching_collection() {
    let mut app = test_app().await;
    base_collection(&app, "req_tagged", vec![Field::text("title")]).await;
    base_collection(&app, "req_other", vec![Field::text("title")]).await;

    let tagged: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&tagged);
    app.hooks_mut()
        .on_record_create_request
        .bind_tagged("req_tagged", -10, move |event| {
            let seen = Arc::clone(&seen);
            let collection = event.collection.name.clone();
            Box::pin(async move {
                seen.lock().unwrap().push(collection);
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, _) = send(
        &app,
        Method::POST,
        "/api/collections/req_other/records",
        Some(json!({"title": "other"}).to_string()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send(
        &app,
        Method::POST,
        "/api/collections/req_tagged/records",
        Some(json!({"title": "tagged"}).to_string()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        tagged.lock().unwrap().clone(),
        vec!["req_tagged".to_owned()]
    );
}
