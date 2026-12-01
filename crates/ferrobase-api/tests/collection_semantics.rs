//! Collection delete/truncate parity with PocketBase v0.42.3.
//!
//! Covers the integrity check that blocks deleting a referenced collection
//! (`Failed to delete collection probably due to existing reference in ...`),
//! and the cascade-based truncate (`core/collection_query.go`'s
//! `TruncateCollection`: one transaction, pages of 500, `App.Delete` per
//! record). The tests drive the real router without a socket and assert both
//! the HTTP envelope and the database/filesystem/real-time side effects.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request as HttpRequest, StatusCode};
use ferrobase_api::router;
use ferrobase_core::{App, Config};
use ferrobase_realtime::Client;
use ferrobase_schema::{quote_identifier, table_exists};
use http_body_util::BodyExt;
use rusqlite::params;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tower::ServiceExt;

/// Exact PocketBase `ApiError` envelope for `truncate` failures.
const TRUNCATE_FAILED: &str =
    "Failed to truncate collection (most likely due to required cascade delete record references).";

fn unique_dir(label: &str) -> std::path::PathBuf {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-collection-semantics-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

/// Boots an app and returns its router, app handle and a superuser token.
async fn test_router() -> (Router, Arc<App>, String) {
    use ferrobase_auth::jwt;

    let dir = unique_dir("app");
    let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.unwrap();

    app.db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES ('su_test', '', 'tokenkey_test', 'su@example.com', 0, 1,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let collection = app.collection("_superusers").expect("superusers");
    let secret = collection
        .options
        .as_auth()
        .unwrap()
        .auth_token
        .secret
        .clone();
    let claims = jwt::auth_claims("su_test", collection.id.clone());
    let token = jwt::sign_for(
        claims,
        &format!("tokenkey_test{secret}"),
        std::time::Duration::from_secs(3600),
        ferrobase_auth::now_unix(),
    )
    .unwrap();

    let app = Arc::new(app);
    (router(Arc::clone(&app)), app, token)
}

async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = HttpRequest::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(axum::http::header::AUTHORIZATION, token);
    }
    let body = match body {
        Some(value) => {
            builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json body")
    };
    (status, value)
}

async fn create_collection(router: &Router, token: &str, body: Value) -> Value {
    let (status, collection) = send(
        router,
        Method::POST,
        "/api/collections",
        Some(token),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{collection}");
    collection
}

async fn create_base(router: &Router, token: &str, name: &str) -> Value {
    create_collection(
        router,
        token,
        json!({"name": name, "type": "base", "fields": []}),
    )
    .await
}

async fn create_record(router: &Router, token: &str, collection: &str, body: Value) -> Value {
    let (status, record) = send(
        router,
        Method::POST,
        &format!("/api/collections/{collection}/records"),
        Some(token),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    record
}

async fn count_rows(app: &App, collection: &str) -> i64 {
    let table = quote_identifier(collection);
    app.db()
        .with_conn(move |conn| {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
        })
        .await
        .expect("count records")
}

async fn table_is_present(app: &App, collection: &str) -> bool {
    let collection = collection.to_owned();
    app.db()
        .with_conn(move |conn| {
            table_exists(conn, &collection)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
        })
        .await
        .expect("table lookup")
}

async fn stored_collection_rows(app: &App, id: &str) -> i64 {
    let id = id.to_owned();
    app.db()
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM `_collections` WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )
        })
        .await
        .expect("collection row count")
}

/// Seeds `count` rows directly (the cascade does not care how a record was
/// created, and 500+ HTTP creates would only slow the test down).
async fn seed_rows(app: &App, table: &str, ids: &[String]) {
    let table = quote_identifier(table);
    let sql = format!("INSERT INTO {table} (id) VALUES (?1)");
    let ids = ids.to_vec();
    app.db()
        .with_write(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            for id in &ids {
                statement.execute(params![id])?;
            }
            Ok(())
        })
        .await
        .expect("seed rows");
}

/// Seeds child rows whose relation field points at the paired parent id.
async fn seed_relation_rows(app: &App, table: &str, field: &str, pairs: &[(String, String)]) {
    let table = quote_identifier(table);
    let field = quote_identifier(field);
    let sql = format!("INSERT INTO {table} (id, {field}) VALUES (?1, ?2)");
    let pairs = pairs.to_vec();
    app.db()
        .with_write(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            for (id, relation) in &pairs {
                statement.execute(params![id, relation])?;
            }
            Ok(())
        })
        .await
        .expect("seed relation rows");
}

/// A registered realtime client whose outbox can be drained synchronously.
struct TestClient {
    receiver: mpsc::UnboundedReceiver<ferrobase_realtime::Message>,
}

impl TestClient {
    fn drain(&mut self) -> Vec<(String, Value)> {
        let mut messages = Vec::new();
        while let Ok(message) = self.receiver.try_recv() {
            let data = serde_json::from_slice(&message.data).expect("record payload json");
            messages.push((message.name.clone(), data));
        }
        messages
    }
}

fn register_client(app: &App, subscription: &str) -> TestClient {
    let client = Client::new().shared();
    client.subscribe([subscription]);
    let receiver = client.take_receiver().expect("receiver");
    app.realtime_broker().register(Arc::clone(&client));
    TestClient { receiver }
}

// ---------------------------------------------------------------------------
// Delete integrity check
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_blocked_by_reference_reports_exact_message_and_keeps_data() {
    let (router, app, token) = test_router().await;

    let target = create_base(&router, &token, "ref_target").await;
    let target_id = target["id"].as_str().expect("target id");
    create_record(&router, &token, "ref_target", json!({})).await;

    create_collection(
        &router,
        &token,
        json!({
            "name": "ref_child",
            "type": "base",
            "fields": [{
                "name": "parent",
                "type": "relation",
                "collectionId": target_id,
                "maxSelect": 1
            }]
        }),
    )
    .await;

    let (status, body) = send(
        &router,
        Method::DELETE,
        "/api/collections/ref_target",
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body,
        json!({
            "status": 400,
            "message": "Failed to delete collection probably due to existing reference in ref_child.",
            "data": {}
        }),
        "{body}"
    );

    // The failed delete must not drop the physical table, the `_collections`
    // row, the cached collection or its records.
    assert!(table_is_present(&app, "ref_target").await);
    assert_eq!(stored_collection_rows(&app, target_id).await, 1);
    assert!(app.collection("ref_target").is_some());
    assert_eq!(count_rows(&app, "ref_target").await, 1);

    let (status, _) = send(
        &router,
        Method::GET,
        "/api/collections/ref_target",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn delete_reports_multiple_references_sorted_by_name() {
    let (router, _app, token) = test_router().await;

    let target = create_base(&router, &token, "multi_ref_target").await;
    let target_id = target["id"].as_str().expect("target id");

    // Created in reverse order: the message must not follow insertion order.
    for name in ["zeta_ref_holder", "alpha_ref_holder"] {
        create_collection(
            &router,
            &token,
            json!({
                "name": name,
                "type": "base",
                "fields": [{
                    "name": "parent",
                    "type": "relation",
                    "collectionId": target_id,
                    "maxSelect": 1
                }]
            }),
        )
        .await;
    }

    let (status, body) = send(
        &router,
        Method::DELETE,
        "/api/collections/multi_ref_target",
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        json!(
            "Failed to delete collection probably due to existing reference in alpha_ref_holder, zeta_ref_holder."
        ),
        "{body}"
    );
    assert_eq!(body["data"], json!({}), "{body}");
}

#[tokio::test]
async fn self_reference_does_not_block_delete() {
    let (router, app, token) = test_router().await;

    let collection = create_base(&router, &token, "self_ref").await;
    let id = collection["id"].as_str().expect("collection id");

    // Add a relation pointing at the collection itself.
    let (status, body) = send(
        &router,
        Method::PATCH,
        "/api/collections/self_ref",
        Some(&token),
        Some(json!({
            "fields": [{
                "name": "parent",
                "type": "relation",
                "collectionId": id,
                "maxSelect": 1
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = send(
        &router,
        Method::DELETE,
        "/api/collections/self_ref",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(!table_is_present(&app, "self_ref").await);
    assert_eq!(stored_collection_rows(&app, id).await, 0);
}

#[tokio::test]
async fn view_cloned_relation_blocks_target_delete_and_view_delete_succeeds() {
    let (router, app, token) = test_router().await;

    let target = create_base(&router, &token, "view_ref_target").await;
    let target_id = target["id"].as_str().expect("target id");

    create_collection(
        &router,
        &token,
        json!({
            "name": "view_ref_source",
            "type": "base",
            "fields": [{
                "name": "tag",
                "type": "relation",
                "collectionId": target_id,
                "maxSelect": 1
            }]
        }),
    )
    .await;

    let view = create_collection(
        &router,
        &token,
        json!({
            "name": "view_ref_holder",
            "type": "view",
            "viewQuery": "select id, tag from view_ref_source"
        }),
    )
    .await;

    // The base relation field and the view's cloned `tag` field both keep the
    // reference. `view_ref_holder` only appears when the scan covers view
    // fields, so its presence proves the view-clone case.
    let (status, body) = send(
        &router,
        Method::DELETE,
        "/api/collections/view_ref_target",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        json!(
            "Failed to delete collection probably due to existing reference in view_ref_holder, view_ref_source."
        ),
        "{body}"
    );
    assert!(table_is_present(&app, "view_ref_target").await);

    // Deleting the view itself is not blocked: nothing references it.
    let view_id = view["id"].as_str().expect("view id");
    let (status, body) = send(
        &router,
        Method::DELETE,
        "/api/collections/view_ref_holder",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(!table_is_present(&app, "view_ref_holder").await);
    assert_eq!(stored_collection_rows(&app, view_id).await, 0);
}

// ---------------------------------------------------------------------------
// Truncate
// ---------------------------------------------------------------------------

#[tokio::test]
async fn truncate_pages_cascades_children_files_and_realtime() {
    let (router, app, token) = test_router().await;

    let parent = create_collection(
        &router,
        &token,
        json!({
            "name": "trunc_parent",
            "type": "base",
            "fields": [],
            "listRule": ""
        }),
    )
    .await;
    let parent_id = parent["id"].as_str().expect("parent id").to_owned();

    create_collection(
        &router,
        &token,
        json!({
            "name": "trunc_child",
            "type": "base",
            "fields": [{
                "name": "parent",
                "type": "relation",
                "collectionId": parent_id,
                "maxSelect": 1,
                "cascadeDelete": true
            }]
        }),
    )
    .await;

    let parent_ids: Vec<String> = (0..501).map(|index| format!("truncp{index:09}")).collect();
    let child_ids: Vec<String> = (0..501).map(|index| format!("truncc{index:09}")).collect();
    let pairs: Vec<(String, String)> = child_ids
        .iter()
        .cloned()
        .zip(parent_ids.iter().cloned())
        .collect();
    seed_rows(&app, "trunc_parent", &parent_ids).await;
    seed_relation_rows(&app, "trunc_child", "parent", &pairs).await;

    // A few record directories: the cascade must delete them after commit.
    let mut storage_dirs = Vec::new();
    for record_id in [&parent_ids[0], &parent_ids[250], &parent_ids[500]] {
        let dir = app
            .config()
            .data_dir
            .join("storage")
            .join(&parent_id)
            .join(record_id);
        std::fs::create_dir_all(&dir).expect("create storage dir");
        std::fs::write(dir.join("marker.txt"), b"file").expect("write marker");
        storage_dirs.push(dir);
    }

    let mut client = register_client(&app, "trunc_parent/*");

    let (status, body) = send(
        &router,
        Method::DELETE,
        "/api/collections/trunc_parent/truncate",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    assert_eq!(count_rows(&app, "trunc_parent").await, 0);
    assert_eq!(count_rows(&app, "trunc_child").await, 0);
    for dir in storage_dirs {
        assert!(
            !dir.exists(),
            "record storage dir must be removed: {}",
            dir.display()
        );
    }

    let messages = client.drain();
    assert_eq!(
        messages.len(),
        501,
        "one delete broadcast per parent record"
    );
    for (name, data) in messages {
        assert_eq!(name, "trunc_parent/*");
        assert_eq!(data["action"], "delete", "{data}");
    }

    // Truncating an already empty collection is still 204.
    let (status, body) = send(
        &router,
        Method::DELETE,
        "/api/collections/trunc_parent/truncate",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

#[tokio::test]
async fn truncate_required_reference_rolls_back_everything() {
    let (router, app, token) = test_router().await;

    let parent = create_collection(
        &router,
        &token,
        json!({"name": "rollback_parent", "type": "base", "fields": []}),
    )
    .await;
    let parent_id = parent["id"].as_str().expect("parent id");

    create_collection(
        &router,
        &token,
        json!({
            "name": "rollback_child",
            "type": "base",
            "fields": [{
                "name": "parent",
                "type": "relation",
                "collectionId": parent_id,
                "maxSelect": 1,
                "required": true
            }]
        }),
    )
    .await;

    let parent_record = create_record(&router, &token, "rollback_parent", json!({})).await;
    let parent_record_id = parent_record["id"].as_str().expect("parent record id");
    let child_record = create_record(
        &router,
        &token,
        "rollback_child",
        json!({"parent": parent_record_id}),
    )
    .await;
    let child_record_id = child_record["id"]
        .as_str()
        .expect("child record id")
        .to_owned();

    let (status, body) = send(
        &router,
        Method::DELETE,
        "/api/collections/rollback_parent/truncate",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body,
        json!({"status": 400, "message": TRUNCATE_FAILED, "data": {}}),
        "{body}"
    );

    // The parent DELETE and the child unset both rolled back.
    assert_eq!(count_rows(&app, "rollback_parent").await, 1);
    assert_eq!(count_rows(&app, "rollback_child").await, 1);
    let referenced: String = {
        let child_record_id = child_record_id.clone();
        app.db()
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT parent FROM rollback_child WHERE id = ?1",
                    [&child_record_id],
                    |row| row.get(0),
                )
            })
            .await
            .expect("child relation")
    };
    assert_eq!(referenced, parent_record_id);
}
