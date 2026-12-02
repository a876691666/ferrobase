//! Public record service (`ferrobase_record::Record`) tests.
//!
//! These cover W22/W23: a Rust caller can find/save/delete a `Record` through
//! the same pipeline the HTTP record endpoints use, with identical error
//! envelopes. The HTTP comparison tests drive the real router so a refactor of
//! the shared helpers cannot silently change the wire output.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::record_service::{RecordAppExt, delete_proxy_record, save_proxy_record};
use ferrobase_api::router;
use ferrobase_core::{App, Config};
use ferrobase_record::{ProxyRecord, Record};
use ferrobase_schema::{Collection, Field, quote_identifier};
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
        "ferrobase-api-record-service-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

/// Bootstraps a throw-away app in a unique temp directory.
async fn test_app() -> Arc<App> {
    let config = Config::new(unique_dir("app"), "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");
    Arc::new(app)
}

/// Saves a public base collection (all rules `""`) and returns the cached
/// collection handle.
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

async fn count_rows(app: &App, collection: &str) -> i64 {
    let table = quote_identifier(collection);
    app.db()
        .with_conn(move |conn| {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
        })
        .await
        .expect("count rows")
}

/// Drives one JSON request through the real router.
async fn http_json(app: &Arc<App>, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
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
async fn create_via_service_persists_and_populates_record() {
    let app = test_app().await;
    let collection = base_collection(&app, "svc_create", vec![Field::text("title")]).await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "hello");

    let outcome = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect("create record");

    assert!(outcome.created);
    assert!(!record.id().is_empty(), "create must assign an id");
    assert_eq!(record.id(), outcome.record.id());
    assert_eq!(record.get_str("title"), "hello");
    assert_eq!(record.original().get("title"), Some(&json!("hello")));
    assert_eq!(count_rows(&app, "svc_create").await, 1);

    let found = app
        .record_service()
        .find_by_id(&collection, record.id())
        .await
        .expect("find record")
        .expect("record exists");
    assert_eq!(found.get_str("title"), "hello");
}

#[tokio::test]
async fn update_via_service_persists_changes_and_refreshes_original() {
    let app = test_app().await;
    let collection = base_collection(
        &app,
        "svc_update",
        vec![Field::text("title"), Field::number("count")],
    )
    .await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "before");
    record.set("count", 1);
    let created = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect("create record");
    assert!(created.created);

    record.set("title", "after");
    record.set("count", 2);
    let updated = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect("update record");

    assert!(!updated.created);
    assert_eq!(record.get_str("title"), "after");
    assert_eq!(record.original().get("title"), Some(&json!("after")));
    assert_eq!(record.original().get("count"), Some(&json!(2)));
    assert!(record.changed_fields().is_empty());

    let found = app
        .record_service()
        .find_by_id(&collection, record.id())
        .await
        .expect("find record")
        .expect("record exists");
    assert_eq!(found.get_str("title"), "after");
    assert_eq!(found.get_i64("count"), 2);

    // A refreshed record is still updateable (the original snapshot was moved).
    record.set("title", "again");
    let again = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect("second update");
    assert!(!again.created);
    assert_eq!(
        app.record_service()
            .find_by_id(&collection, record.id())
            .await
            .expect("find record")
            .expect("record exists")
            .get_str("title"),
        "again"
    );
}

#[tokio::test]
async fn find_by_id_round_trips_and_unknown_id_is_none() {
    let app = test_app().await;
    let collection = base_collection(&app, "svc_find", vec![Field::text("title")]).await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "found");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create record");

    let found = app
        .record_service()
        .find_by_id(&collection, record.id())
        .await
        .expect("find record")
        .expect("record exists");
    assert_eq!(found.id(), record.id());
    assert_eq!(found.get_str("title"), "found");
    assert!(found.changed_fields().is_empty());

    assert!(
        app.record_service()
            .find_by_id(&collection, "missing1")
            .await
            .expect("find missing record")
            .is_none()
    );
}

#[tokio::test]
async fn find_by_id_with_expand_resolves_relations() {
    let app = test_app().await;
    let authors = base_collection(&app, "svc_authors", vec![Field::text("name")]).await;
    let posts = base_collection(
        &app,
        "svc_posts",
        vec![Field::relation("author", authors.id.as_str(), 1)],
    )
    .await;

    let mut author = Record::new(Arc::clone(&authors));
    author.set("name", "Alice");
    app.record_service()
        .save(&mut author, None)
        .await
        .expect("create author");

    let mut post = Record::new(Arc::clone(&posts));
    post.set_relation("author", [author.id()])
        .expect("set relation");
    app.record_service()
        .save(&mut post, None)
        .await
        .expect("create post");

    let found = app
        .record_service()
        .find_by_id_with_expand(&posts, post.id(), "author", None)
        .await
        .expect("find expanded record")
        .expect("record exists");
    let expanded = found.expanded_one("author").expect("author expanded");
    assert_eq!(expanded.get("name").and_then(Value::as_str), Some("Alice"));
}

#[tokio::test]
async fn delete_via_service_removes_row() {
    let app = test_app().await;
    let collection = base_collection(&app, "svc_delete", vec![Field::text("title")]).await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "gone");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create record");

    app.record_service()
        .delete(&record, None)
        .await
        .expect("delete record");

    assert_eq!(count_rows(&app, "svc_delete").await, 0);
    assert!(
        app.record_service()
            .find_by_id(&collection, record.id())
            .await
            .expect("find record")
            .is_none()
    );

    // Deleting the same row again reports PocketBase's row-not-found 404.
    let error = app
        .record_service()
        .delete(&record, None)
        .await
        .expect_err("second delete fails");
    assert_eq!(error.status, StatusCode::NOT_FOUND);
    assert_eq!(error.message, "The requested resource wasn't found.");
    assert_eq!(error.data, json!({}));
}

#[tokio::test]
async fn rule_failures_map_exact_status_and_message() {
    let app = test_app().await;

    // Rule-denied update: Go loads the record with the rule as a query filter,
    // so a row that exists but fails the rule is the generic 404.
    let denied_update = base_collection(&app, "svc_rule_update", vec![Field::text("title")]).await;
    {
        let mut collection = (*denied_update).clone();
        collection.update_rule = Some("title = 'allowed'".to_owned());
        app.save_collection(&mut collection, Some(denied_update.as_ref()))
            .await
            .expect("save denied update collection");
    }
    let denied_update = app
        .collection("svc_rule_update")
        .expect("cached collection");
    let mut record = Record::new(Arc::clone(&denied_update));
    record.set("title", "denied");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create record");
    record.set("title", "still denied");
    let error = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("rule-denied update");
    assert_eq!(error.status, StatusCode::NOT_FOUND);
    assert_eq!(error.message, "The requested resource wasn't found.");
    assert_eq!(error.data, json!({}));

    // `nil` rules are superuser-only, matching the HTTP priority-0 gate.
    let no_delete = base_collection(&app, "svc_rule_delete", vec![Field::text("title")]).await;
    {
        let mut collection = (*no_delete).clone();
        collection.delete_rule = None;
        app.save_collection(&mut collection, Some(no_delete.as_ref()))
            .await
            .expect("save nil delete collection");
    }
    let no_delete = app
        .collection("svc_rule_delete")
        .expect("cached collection");
    let mut record = Record::new(Arc::clone(&no_delete));
    record.set("title", "keep");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create record");
    let error = app
        .record_service()
        .delete(&record, None)
        .await
        .expect_err("nil delete rule");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(error.message, "Only superusers can perform this action.");
    assert_eq!(error.data, json!({}));

    let no_create = base_collection(&app, "svc_rule_create", vec![Field::text("title")]).await;
    {
        let mut collection = (*no_create).clone();
        collection.create_rule = None;
        app.save_collection(&mut collection, Some(no_create.as_ref()))
            .await
            .expect("save nil create collection");
    }
    let no_create = app
        .collection("svc_rule_create")
        .expect("cached collection");
    let mut record = Record::new(Arc::clone(&no_create));
    record.set("title", "denied");
    let error = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("nil create rule");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(error.message, "Only superusers can perform this action.");
    assert_eq!(error.data, json!({}));
}

#[tokio::test]
async fn proxy_record_save_and_delete_round_trip() {
    let app = test_app().await;
    let collection = base_collection(&app, "svc_proxy", vec![Field::text("title")]).await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "proxied");
    let mut proxy = ProxyRecord::new(record);

    let outcome = save_proxy_record(&app, &mut proxy, None)
        .await
        .expect("proxy save");
    assert!(outcome.created);
    assert!(!proxy.id().is_empty());
    assert_eq!(proxy.get_str("title"), "proxied");

    let found = app
        .record_service()
        .find_by_id(proxy.collection(), proxy.id())
        .await
        .expect("find proxy record")
        .expect("record exists");
    assert_eq!(found.get_str("title"), "proxied");

    proxy.set("title", "proxy updated");
    let outcome = save_proxy_record(&app, &mut proxy, None)
        .await
        .expect("proxy update");
    assert!(!outcome.created);
    assert_eq!(
        app.record_service()
            .find_by_id(proxy.collection(), proxy.id())
            .await
            .expect("find proxy record")
            .expect("record exists")
            .get_str("title"),
        "proxy updated"
    );

    delete_proxy_record(&app, &proxy, None)
        .await
        .expect("proxy delete");
    assert!(
        app.record_service()
            .find_by_id(proxy.collection(), proxy.id())
            .await
            .expect("find proxy record")
            .is_none()
    );
}

#[tokio::test]
async fn custom_data_is_not_persisted() {
    let app = test_app().await;
    let collection = base_collection(&app, "svc_custom", vec![Field::text("title")]).await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "kept");
    // Unknown fields land in the custom map and must never reach the database.
    record.set("customOnly", json!("discard me"));
    assert_eq!(
        record.custom().get("customOnly"),
        Some(&json!("discard me"))
    );

    let outcome = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect("create record");
    assert!(outcome.record.custom().is_empty());
    assert!(record.custom().is_empty());

    let found = app
        .record_service()
        .find_by_id(&collection, record.id())
        .await
        .expect("find record")
        .expect("record exists");
    assert!(found.custom().is_empty());
    assert_eq!(found.get("customOnly"), Value::Null);
    assert_eq!(found.get_str("title"), "kept");
}

#[tokio::test]
async fn staged_files_require_bytes() {
    use ferrobase_record::StagedFile;

    let app = test_app().await;
    let collection = base_collection(&app, "svc_files", vec![Field::file("doc", 1024)]).await;

    let mut record = Record::new(Arc::clone(&collection));
    record.stage_file(StagedFile::new("doc", "cover.png").with_size(3));
    let error = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("metadata-only staged files must be rejected");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.message, "Staged file uploads require bytes.");
    assert_eq!(count_rows(&app, "svc_files").await, 0);
}

#[tokio::test]
async fn staged_files_with_bytes_are_stored_by_the_service() {
    use ferrobase_record::StagedFile;

    let app = test_app().await;
    let collection = base_collection(&app, "svc_files_ok", vec![Field::file("doc", 1024)]).await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "with file");
    record.stage_file(StagedFile::new("doc", "cover.png").with_bytes(b"abc"));
    let outcome = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect("staged file upload");
    assert!(outcome.created);
    let files = outcome.record.get_files("doc");
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with(".png"), "stored name: {files:?}");

    let stored = app
        .record_service()
        .find_by_id(&collection, outcome.record.id())
        .await
        .expect("find")
        .expect("record exists");
    assert_eq!(stored.get_files("doc"), files);
}

#[tokio::test]
async fn staged_files_can_replace_a_file_on_update() {
    use ferrobase_record::StagedFile;

    let app = test_app().await;
    let collection =
        base_collection(&app, "svc_files_update", vec![Field::file("doc", 1024)]).await;

    let mut record = Record::new(Arc::clone(&collection));
    record.stage_file(StagedFile::new("doc", "first.png").with_bytes(b"one"));
    let first = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect("create with file");
    let first_names = first.record.get_files("doc");
    assert_eq!(first_names.len(), 1);

    let mut stored = app
        .record_service()
        .find_by_id(&collection, first.record.id())
        .await
        .expect("find")
        .expect("record exists");
    stored.stage_file(StagedFile::new("doc", "second.png").with_bytes(b"two"));
    let updated = app
        .record_service()
        .save(&mut stored, None)
        .await
        .expect("update with file");
    assert!(!updated.created);
    let second_names = updated.record.get_files("doc");
    assert_eq!(second_names.len(), 1);
    assert_ne!(second_names, first_names);
}

#[tokio::test]
async fn create_error_envelope_matches_http() {
    let app = test_app().await;
    let collection = base_collection(
        &app,
        "svc_http_create",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "too long");
    let service_error = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("service create rejects overlong title");

    let (status, body) = http_json(
        &app,
        Method::POST,
        "/api/collections/svc_http_create/records",
        json!({"title": "too long"}),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, service_error.body());
    assert_eq!(
        body["message"], "Failed to create record.",
        "unexpected HTTP envelope: {body}"
    );
    assert_eq!(count_rows(&app, "svc_http_create").await, 0);
}

#[tokio::test]
async fn update_error_envelope_matches_http() {
    let app = test_app().await;
    let collection = base_collection(
        &app,
        "svc_http_update",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "ok");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create record");

    record.set("title", "too long");
    let service_error = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("service update rejects overlong title");

    let uri = format!("/api/collections/svc_http_update/records/{}", record.id());
    let (status, body) = http_json(&app, Method::PATCH, &uri, json!({"title": "too long"})).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, service_error.body());
    assert_eq!(
        body["message"], "Failed to update record.",
        "unexpected HTTP envelope: {body}"
    );
    assert_eq!(
        app.record_service()
            .find_by_id(&collection, record.id())
            .await
            .expect("find record")
            .expect("record exists")
            .get_str("title"),
        "ok",
        "a rejected update must not persist"
    );
}

#[tokio::test]
async fn transaction_rolls_back_all_record_writes_on_error() {
    let app = test_app().await;
    let mut title = Field::text("title");
    title.required = Some(true);
    let collection = base_collection(&app, "svc_tx", vec![title]).await;
    let service = app.record_service();

    let mut first = Record::new(Arc::clone(&collection));
    first.set("title", "kept-only-on-commit");
    let mut invalid = Record::new(Arc::clone(&collection));

    let error = service
        .transaction(async {
            service.save(&mut first, None).await?;
            service.save(&mut invalid, None).await
        })
        .await
        .expect_err("second save must fail validation");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        count_rows(&app, "svc_tx").await,
        0,
        "first insert rolled back"
    );
}
