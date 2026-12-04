//! Collection request hook (`on_collection*_request`) integration tests.
//!
//! PocketBase layers two hook families over collections: the model lifecycle
//! hooks (`OnCollectionCreate`, ...) that fire inside the shared save/delete
//! pipeline, and the API request hooks (`OnCollectionViewRequest`,
//! `OnCollectionsListRequest`, `OnCollectionsImportRequest`, ...) that fire in
//! the HTTP handlers only. These tests pin the request layer: one event per
//! request, actor/context payload, the handler's ability to replace the
//! collection/list that the handler then uses, and the documented abort
//! semantics (a handler error becomes the generic `400` envelope).

mod common;

use common::boot_app;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::HookResponseExt;
use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::router;
use ferrobase_core::{
    App, ChainEvent, CollectionRequestEvent, CollectionsImportRequestEvent,
    CollectionsListRequestEvent, Error,
};
use ferrobase_schema::Field;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// One captured collection-request hook event, flattened for assertions.
#[derive(Clone, Debug, Default)]
struct Seen {
    kind: &'static str,
    collection: Option<String>,
    collections: Vec<String>,
    delete_missing: Option<bool>,
    page: i64,
    per_page: i64,
    total_items: i64,
    total_pages: i64,
    actor_id: Option<String>,
    method: String,
    request_context: String,
}

type Log = Arc<Mutex<Vec<Seen>>>;

macro_rules! bind_collection_request {
    ($app:expr, $log:expr, $hook:ident, $kind:literal) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut()
            .$hook
            .bind(move |event: &mut CollectionRequestEvent| {
                let seen = Seen {
                    kind: $kind,
                    collection: event
                        .collection
                        .as_ref()
                        .map(|collection| collection.name.clone()),
                    actor_id: event.actor.as_ref().map(|actor| actor.id.clone()),
                    method: event.context.method.clone(),
                    request_context: event.context.context.clone(),
                    ..Seen::default()
                };
                let log = Arc::clone(&log);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    // Continue the chain: the endpoint's default work (load,
                    // save, delete, serialize) is its terminal handler.
                    event.next().await?;
                    Ok(())
                })
            });
    }};
}

/// Binds a recorder to all six collection request hook slots.
fn bind_all(app: &mut App, log: &Log) {
    bind_collection_request!(app, log, on_collection_view_request, "view");
    bind_collection_request!(app, log, on_collection_create_request, "create");
    bind_collection_request!(app, log, on_collection_update_request, "update");
    bind_collection_request!(app, log, on_collection_delete_request, "delete");

    let list_log = Arc::clone(log);
    app.hooks_mut().on_collections_list_request.bind(
        move |event: &mut CollectionsListRequestEvent| {
            let seen = Seen {
                kind: "list",
                collections: event
                    .collections
                    .iter()
                    .map(|collection| collection.name.clone())
                    .collect(),
                page: event.page,
                per_page: event.per_page,
                total_items: event.total_items,
                total_pages: event.total_pages,
                actor_id: event.actor.as_ref().map(|actor| actor.id.clone()),
                method: event.context.method.clone(),
                request_context: event.context.context.clone(),
                ..Seen::default()
            };
            let list_log = Arc::clone(&list_log);
            Box::pin(async move {
                list_log.lock().unwrap().push(seen);
                event.next().await?;
                Ok(())
            })
        },
    );

    let import_log = Arc::clone(log);
    app.hooks_mut().on_collections_import_request.bind(
        move |event: &mut CollectionsImportRequestEvent| {
            let seen = Seen {
                kind: "import",
                collections: event
                    .collections
                    .iter()
                    .map(|collection| collection.name.clone())
                    .collect(),
                delete_missing: Some(event.delete_missing),
                actor_id: event.actor.as_ref().map(|actor| actor.id.clone()),
                method: event.context.method.clone(),
                request_context: event.context.context.clone(),
                ..Seen::default()
            };
            let import_log = Arc::clone(&import_log);
            Box::pin(async move {
                import_log.lock().unwrap().push(seen);
                event.next().await?;
                Ok(())
            })
        },
    );
}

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

fn assert_generic_400(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Something went wrong while processing your request.",
        "a request-hook error must keep PocketBase's generic 400 envelope"
    );
}

#[tokio::test]
async fn collection_request_hooks_fire_once_per_operation_with_actor() {
    let mut app = test_app().await;
    base_collection(&app, "hook_view_target", vec![Field::text("title")]).await;
    base_collection(&app, "hook_delete_target", vec![]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_all(&mut app, &log);
    let app = Arc::new(app);

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections",
        None,
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {listed}");
    let list = assert_single(&log, "list");
    assert_eq!(
        list.collections.len(),
        listed["items"].as_array().expect("items").len(),
        "the event carries the page that is returned"
    );
    assert!(list.collections.contains(&"hook_view_target".to_owned()));
    assert_eq!(list.actor_id.as_deref(), Some("su_test"));
    assert_eq!(list.method, "GET");
    assert_eq!(list.request_context, "default");
    assert_eq!(list.page, 1);
    assert_eq!(list.per_page, 30);
    assert_eq!(
        list.total_items,
        listed["totalItems"].as_i64().expect("totalItems")
    );
    assert_eq!(
        list.total_pages,
        listed["totalPages"].as_i64().expect("totalPages")
    );

    let (status, viewed) = send(
        &app,
        Method::GET,
        "/api/collections/hook_view_target",
        None,
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "view response: {viewed}");
    assert_eq!(viewed["name"], "hook_view_target");
    let view = assert_single(&log, "view");
    assert_eq!(view.collection.as_deref(), Some("hook_view_target"));
    assert_eq!(view.actor_id.as_deref(), Some("su_test"));
    assert_eq!(view.method, "GET");

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "hook_created", "type": "base", "fields": []}).to_string()),
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    let create = assert_single(&log, "create");
    assert_eq!(create.collection.as_deref(), Some("hook_created"));
    assert_eq!(create.actor_id.as_deref(), Some("su_test"));
    assert_eq!(create.method, "POST");

    let (status, updated) = send(
        &app,
        Method::PATCH,
        "/api/collections/hook_view_target",
        Some(json!({"listRule": ""}).to_string()),
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    let update = assert_single(&log, "update");
    assert_eq!(update.collection.as_deref(), Some("hook_view_target"));
    assert_eq!(update.actor_id.as_deref(), Some("su_test"));
    assert_eq!(update.method, "PATCH");

    let (status, deleted) = send(
        &app,
        Method::DELETE,
        "/api/collections/hook_delete_target",
        None,
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete response: {deleted}");
    let delete = assert_single(&log, "delete");
    assert_eq!(delete.collection.as_deref(), Some("hook_delete_target"));
    assert_eq!(delete.actor_id.as_deref(), Some("su_test"));
    assert_eq!(delete.method, "DELETE");

    let (status, imported) = send(
        &app,
        Method::PUT,
        "/api/collections/import",
        Some(
            json!({
                "collections": [{"name": "hook_imported", "type": "base", "fields": []}],
                "deleteMissing": false,
            })
            .to_string(),
        ),
        Some(superuser()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "import response: {imported}"
    );
    let import = assert_single(&log, "import");
    assert_eq!(import.collections, vec!["hook_imported".to_owned()]);
    assert_eq!(import.delete_missing, Some(false));
    assert_eq!(import.actor_id.as_deref(), Some("su_test"));
    assert_eq!(import.method, "PUT");

    assert_eq!(
        log.lock().unwrap().len(),
        6,
        "exactly one request hook per operation: {:?}",
        log.lock().unwrap()
    );
}

#[tokio::test]
async fn list_request_hook_can_replace_the_returned_page() {
    let mut app = test_app().await;
    base_collection(&app, "list_first", vec![]).await;
    base_collection(&app, "list_second", vec![]).await;

    app.hooks_mut()
        .on_collections_list_request
        .bind(|event: &mut CollectionsListRequestEvent| {
            event
                .collections
                .retain(|collection| collection.name == "list_first");
            event.page = 3;
            event.per_page = 1;
            event.total_items = 1;
            event.total_pages = 1;
            Box::pin(async move {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, listed) = send(
        &app,
        Method::GET,
        "/api/collections?perPage=100",
        None,
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {listed}");

    let items = listed["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "the replacement list is returned: {listed}");
    assert_eq!(items[0]["name"], "list_first");
    assert_eq!(listed["page"], 3);
    assert_eq!(listed["perPage"], 1);
    assert_eq!(listed["totalItems"], 1);
    assert_eq!(listed["totalPages"], 1);
}

#[tokio::test]
async fn view_request_hook_can_replace_the_returned_collection() {
    let mut app = test_app().await;
    base_collection(&app, "view_target", vec![]).await;

    app.hooks_mut()
        .on_collection_view_request
        .bind(|event: &mut CollectionRequestEvent| {
            let collection = event.collection.as_mut().expect("view collection");
            collection.name = "view_renamed_by_hook".to_owned();
            collection.list_rule = Some("id != ''".to_owned());
            Box::pin(async move {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, viewed) = send(
        &app,
        Method::GET,
        "/api/collections/view_target",
        None,
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "view response: {viewed}");
    assert_eq!(viewed["name"], "view_renamed_by_hook");
    assert_eq!(viewed["listRule"], "id != ''");
    assert_eq!(
        app.collection("view_target")
            .expect("stored collection")
            .name,
        "view_target",
        "the view hook only changes the response, not the stored collection"
    );
}

#[tokio::test]
async fn create_and_update_request_hooks_can_change_the_saved_collection() {
    let mut app = test_app().await;
    app.hooks_mut()
        .on_collection_create_request
        .bind(|event: &mut CollectionRequestEvent| {
            event
                .collection
                .as_mut()
                .expect("create collection")
                .list_rule = Some("id != ''".to_owned());
            Box::pin(async move {
                event.next().await?;
                Ok(())
            })
        });
    app.hooks_mut()
        .on_collection_update_request
        .bind(|event: &mut CollectionRequestEvent| {
            event
                .collection
                .as_mut()
                .expect("update collection")
                .create_rule = Some("id != ''".to_owned());
            Box::pin(async move {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "hook_mutated", "type": "base", "fields": []}).to_string()),
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(created["listRule"], "id != ''");
    assert_eq!(
        app.collection("hook_mutated")
            .expect("stored collection")
            .list_rule
            .as_deref(),
        Some("id != ''"),
        "the replacement is what gets validated and saved"
    );

    let (status, updated) = send(
        &app,
        Method::PATCH,
        "/api/collections/hook_mutated",
        Some(json!({}).to_string()),
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {updated}");
    assert_eq!(updated["createRule"], "id != ''");
    assert_eq!(
        app.collection("hook_mutated")
            .expect("stored collection")
            .create_rule
            .as_deref(),
        Some("id != ''"),
        "the update hook mutation is persisted"
    );
}

#[tokio::test]
async fn create_request_hook_error_returns_400_and_skips_the_save() {
    let mut app = test_app().await;
    app.hooks_mut()
        .on_collection_create_request
        .bind(|_: &mut CollectionRequestEvent| {
            Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "hook_aborted_create", "type": "base", "fields": []}).to_string()),
        Some(superuser()),
    )
    .await;
    assert_generic_400(status, &body);
    assert!(
        app.collection("hook_aborted_create").is_none(),
        "an aborted create must not persist the collection"
    );
}

#[tokio::test]
async fn update_request_hook_error_returns_400_and_skips_the_save() {
    let mut app = test_app().await;
    base_collection(&app, "hook_aborted_update", vec![]).await;
    app.hooks_mut()
        .on_collection_update_request
        .bind(|_: &mut CollectionRequestEvent| {
            Box::pin(async { Err(ferrobase_core::hooks::hook_error("boom")) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        "/api/collections/hook_aborted_update",
        Some(json!({"listRule": ""}).to_string()),
        Some(superuser()),
    )
    .await;
    assert_generic_400(status, &body);
    assert_eq!(
        app.collection("hook_aborted_update")
            .expect("stored collection")
            .list_rule,
        None,
        "an aborted update must leave the stored collection untouched"
    );
}

#[tokio::test]
async fn import_request_hook_can_flip_delete_missing_and_replace_the_payload() {
    let mut app = test_app().await;
    base_collection(&app, "import_stale", vec![]).await;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    {
        let log = Arc::clone(&log);
        app.hooks_mut().on_collections_import_request.bind(
            move |event: &mut CollectionsImportRequestEvent| {
                let seen = Seen {
                    kind: "import",
                    collections: event
                        .collections
                        .iter()
                        .map(|collection| collection.name.clone())
                        .collect(),
                    delete_missing: Some(event.delete_missing),
                    actor_id: event.actor.as_ref().map(|actor| actor.id.clone()),
                    method: event.context.method.clone(),
                    request_context: event.context.context.clone(),
                    ..Seen::default()
                };
                event.delete_missing = true;
                if let Some(collection) = event.collections.first_mut() {
                    collection.name = "import_renamed".to_owned();
                }
                let log = Arc::clone(&log);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    event.next().await?;
                    Ok(())
                })
            },
        );
    }
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PUT,
        "/api/collections/import",
        Some(
            json!({
                "collections": [{"name": "import_fresh", "type": "base", "fields": []}],
                "deleteMissing": false,
            })
            .to_string(),
        ),
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "import response: {body}");

    let import = assert_single(&log, "import");
    assert_eq!(import.collections, vec!["import_fresh".to_owned()]);
    assert_eq!(
        import.delete_missing,
        Some(false),
        "the handler sees the submitted deleteMissing value"
    );
    assert_eq!(import.actor_id.as_deref(), Some("su_test"));

    assert!(
        app.collection("import_stale").is_none(),
        "the handler's deleteMissing flip must be applied"
    );
    assert!(
        app.collection("import_renamed").is_some(),
        "the handler's payload replacement must be applied"
    );
    assert!(
        app.collection("import_fresh").is_none(),
        "the submitted name is replaced by the handler's name"
    );
}

#[tokio::test]
async fn import_request_hook_response_replaces_the_import() {
    let mut app = test_app().await;
    base_collection(&app, "import_untouched_before_override", vec![]).await;
    app.hooks_mut().on_collections_import_request.bind(
        |event: &mut CollectionsImportRequestEvent| {
            // PocketBase's `e.JSON(418, ...)` + `return`: the response wins over
            // the default import, so the submitted list is never written.
            event
                .set_json(
                    StatusCode::IM_A_TEAPOT,
                    json!({"error": "teapot", "from": "import hook"}),
                )
                .expect("json body serializes");
            Box::pin(async { Ok(()) })
        },
    );
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PUT,
        "/api/collections/import",
        Some(
            json!({
                "collections": [{"name": "import_after_override", "type": "base", "fields": []}],
                "deleteMissing": true,
            })
            .to_string(),
        ),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::IM_A_TEAPOT, "import response: {body}");
    assert_eq!(
        body,
        json!({"error": "teapot", "from": "import hook"}),
        "the hook's body is returned verbatim"
    );
    assert!(
        app.collection("import_after_override").is_none(),
        "a hook response must short-circuit the import: nothing is written"
    );
    assert!(
        app.collection("import_untouched_before_override").is_some(),
        "a hook response must also skip deleteMissing"
    );
}

#[tokio::test]
async fn import_request_hook_response_wins_even_when_it_calls_next() {
    let mut app = test_app().await;
    app.hooks_mut().on_collections_import_request.bind(
        |event: &mut CollectionsImportRequestEvent| {
            event
                .set_json(StatusCode::IM_A_TEAPOT, json!({"error": "teapot"}))
                .expect("json body serializes");
            Box::pin(async move {
                event.next().await?;
                Ok(())
            })
        },
    );
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PUT,
        "/api/collections/import",
        Some(
            json!({
                "collections": [{"name": "import_after_next", "type": "base", "fields": []}],
            })
            .to_string(),
        ),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::IM_A_TEAPOT, "import response: {body}");
    assert_eq!(body, json!({"error": "teapot"}));
    assert!(
        app.collection("import_after_next").is_none(),
        "a written response short-circuits the chain's default plan"
    );
}

#[tokio::test]
async fn import_request_hook_without_next_or_response_answers_an_empty_200() {
    let mut app = test_app().await;
    base_collection(&app, "import_untouched_before_skip", vec![]).await;
    app.hooks_mut()
        .on_collections_import_request
        .bind(|_: &mut CollectionsImportRequestEvent| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PUT,
        "/api/collections/import",
        Some(
            json!({
                "collections": [{"name": "import_after_skip", "type": "base", "fields": []}],
                "deleteMissing": true,
            })
            .to_string(),
        ),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "import response: {body}");
    assert_eq!(
        body,
        Value::Null,
        "a handler that returns without next() and without a response answers an empty 200"
    );
    assert!(
        app.collection("import_after_skip").is_none(),
        "a chain stopped before next() must leave the submitted collections unimported"
    );
    assert!(
        app.collection("import_untouched_before_skip").is_some(),
        "a chain stopped before next() must also skip deleteMissing"
    );
}

#[tokio::test]
async fn create_model_hook_error_returns_the_collection_create_400_with_raw_error() {
    let mut app = test_app().await;
    app.hooks_mut().on_model_create.bind(|_event| {
        Box::pin(async { Err(ferrobase_core::hooks::hook_error("blocked collection")) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "model_aborted_create", "type": "base", "fields": []}).to_string()),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to create collection. Raw error: \nblocked collection.",
        "a collection model hook abort must carry the raw hook error like PocketBase"
    );
    assert_eq!(body["data"], json!({}));
    assert!(
        app.collection("model_aborted_create").is_none(),
        "an aborted create must not persist the collection"
    );
}

#[tokio::test]
async fn update_model_hook_error_returns_the_collection_update_400_with_raw_error() {
    let mut app = test_app().await;
    base_collection(&app, "model_aborted_update", vec![]).await;
    app.hooks_mut().on_model_update.bind(|_event| {
        Box::pin(async { Err(ferrobase_core::hooks::hook_error("blocked collection")) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        "/api/collections/model_aborted_update",
        Some(json!({"listRule": ""}).to_string()),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to update collection. Raw error: \nblocked collection.",
        "a collection model hook abort must carry the raw hook error like PocketBase"
    );
    assert_eq!(
        app.collection("model_aborted_update")
            .expect("stored collection")
            .list_rule,
        None,
        "an aborted update must leave the stored collection untouched"
    );
}

#[tokio::test]
async fn delete_model_hook_error_returns_the_collection_delete_400() {
    let mut app = test_app().await;
    base_collection(&app, "model_aborted_delete", vec![]).await;
    app.hooks_mut().on_model_delete.bind(|_event| {
        Box::pin(async { Err(ferrobase_core::hooks::hook_error("blocked collection")) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        "/api/collections/model_aborted_delete",
        None,
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Failed to delete collection.",
        "PocketBase's collection delete abort is a plain 400 message (no raw error)"
    );
    assert!(
        app.collection("model_aborted_delete").is_some(),
        "an aborted delete must keep the collection"
    );
}

#[tokio::test]
async fn delete_hook_error_appends_existing_reference_names() {
    let mut app = test_app().await;
    base_collection(&app, "ref_target", vec![]).await;
    let target = app.collection("ref_target").expect("target collection");
    base_collection(
        &app,
        "ref_source",
        vec![Field::relation("target", target.id.clone(), 1)],
    )
    .await;
    app.hooks_mut().on_collection_delete.bind(|_event| {
        Box::pin(async { Err(ferrobase_core::hooks::hook_error("blocked delete")) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        "/api/collections/ref_target",
        None,
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"],
        "Failed to delete collection probably due to existing reference in ref_source.",
        "a hook-aborted delete still reports the referencing collections like PocketBase"
    );
    assert!(
        app.collection("ref_target").is_some(),
        "an aborted delete must keep the collection"
    );
}

/// A typed `Error::Api` from the create request hook keeps its envelope.
#[tokio::test]
async fn collection_request_hook_typed_error_is_verbatim() {
    let mut app = test_app().await;
    app.hooks_mut().on_collection_create_request.bind(|_event| {
        Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "collection"}))) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "typed_blocked", "type": "base"}).to_string()),
        Some(superuser()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["status"], 403);
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "collection"}));
    assert!(
        app.collection("typed_blocked").is_none(),
        "the aborted request must not create the collection"
    );
}

/// A typed `Error::Api` from a collection model hook survives `App::save_collection`
/// and keeps its status/message/data through the HTTP collection-create handler.
#[tokio::test]
async fn create_model_hook_typed_error_is_verbatim() {
    let mut app = test_app().await;
    app.hooks_mut().on_model_create.bind(|_event| {
        Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "model"}))) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "typed_model_blocked", "type": "base", "fields": []}).to_string()),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["status"], 403);
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "model"}));
    assert!(
        app.collection("typed_model_blocked").is_none(),
        "an aborted create must not persist the collection"
    );
}

/// A create request handler that calls `next()` runs the default work: the
/// collection is created and the after-success hook fires.
#[tokio::test]
async fn create_request_hook_next_creates_the_collection_and_fires_after_success() {
    let mut app = test_app().await;

    app.hooks_mut()
        .on_collection_create_request
        .bind(|event: &mut CollectionRequestEvent| Box::pin(async move { event.next().await }));

    let after_success = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&after_success);
    app.hooks_mut()
        .on_collection_after_create_success
        .bind(move |_| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "hook_chained_create", "type": "base", "fields": []}).to_string()),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "create response: {created}");
    assert_eq!(created["name"], "hook_chained_create");
    assert!(
        created["id"].as_str().is_some_and(|id| !id.is_empty()),
        "the default create response carries the stored id: {created}"
    );
    assert!(
        app.collection("hook_chained_create").is_some(),
        "next() must run the default save"
    );
    assert_eq!(
        after_success.load(Ordering::SeqCst),
        1,
        "next() must run the default save pipeline, including the after-success hook"
    );
}

/// A create request handler that never calls `next()` stops the chain: nothing
/// is created and the answer is PocketBase's empty `200 OK`.
#[tokio::test]
async fn create_request_hook_without_next_skips_the_save_with_an_empty_200() {
    let mut app = test_app().await;
    app.hooks_mut()
        .on_collection_create_request
        .bind(|_: &mut CollectionRequestEvent| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "hook_chained_skipped", "type": "base", "fields": []}).to_string()),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(
        body,
        Value::Null,
        "a stopped chain must not serialize the default create response"
    );
    assert!(
        app.collection("hook_chained_skipped").is_none(),
        "a stopped chain must not run the default save"
    );
}

/// A handler may keep mutating the event after `next()`: a response it stores
/// then wins over the default one, while the default work already ran.
#[tokio::test]
async fn create_request_hook_response_after_next_wins() {
    let mut app = test_app().await;
    app.hooks_mut()
        .on_collection_create_request
        .bind(|event: &mut CollectionRequestEvent| {
            Box::pin(async move {
                event.next().await?;
                let mut response = axum::response::Response::new(axum::body::Body::from(
                    r#"{"source":"after-next"}"#,
                ));
                *response.status_mut() = StatusCode::IM_A_TEAPOT;
                event.set_response(response);
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "hook_after_next_response", "type": "base", "fields": []}).to_string()),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::IM_A_TEAPOT, "response: {body}");
    assert_eq!(body["source"], "after-next");
    assert!(
        app.collection("hook_after_next_response").is_some(),
        "the default save ran before the post-next response override"
    );
}
