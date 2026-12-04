//! Public record service (`ferrobase_record::Record`) tests.
//!
//! These cover W22/W23: a Rust caller can find/save/delete a `Record` through
//! the same pipeline the HTTP record endpoints use, with identical error
//! envelopes. The HTTP comparison tests drive the real router so a refactor of
//! the shared helpers cannot silently change the wire output.

mod common;

use common::boot_app;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::record_service::{
    RecordAppExt, RecordAuthExt, delete_proxy_record, save_proxy_record,
};
use ferrobase_api::router;
use ferrobase_core::App;
use ferrobase_record::{ProxyRecord, Record};
use ferrobase_schema::{Collection, Field, quote_identifier};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// Bootstraps a throw-away app in a unique temp directory.
async fn test_app() -> Arc<App> {
    Arc::new(boot_app("app").await)
}

/// Saves a public base collection (all rules `""`) and returns the cached
/// collection handle.
async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    common::base_collection(app, name, fields).await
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

/// The service update fires the same `form.Load`-shaped before event as HTTP:
/// the handler sees the loaded row with the submitted values applied, its
/// `original()` snapshot is the old row, and a handler mutation is persisted.
#[tokio::test]
async fn update_via_service_before_sees_merged_record_and_original_row() {
    let mut app = boot_app("app").await;
    let collection = base_collection(
        &app,
        "svc_update_before",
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
    app.hooks_mut().on_record_update.bind(move |event| {
        let title = event.record.get_str("title");
        let note = event.record.get_str("note");
        let original_title = event
            .record
            .original()
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        seen.lock().unwrap().push((title, note, original_title));
        // PocketBase hands the handler the saved `*core.Record`, so this
        // mutation must reach the stored row.
        event.record.set("note", "hooked");
        Box::pin(async { Ok(()) })
    });

    let mut record = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("find record")
        .expect("record exists");
    record.set("title", "new");
    let updated = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect("service update");
    assert!(!updated.created);

    let seen = captured.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![("new".to_owned(), "keep-me".to_owned(), "old".to_owned())],
        "the service before event carries the merged record and original() is \
         the old row"
    );
    assert_eq!(
        updated.record.get_str("note"),
        "hooked",
        "the before-slot mutation is persisted"
    );

    let stored = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("refetch")
        .expect("stored row");
    assert_eq!(stored.get_str("title"), "new");
    assert_eq!(stored.get_str("note"), "hooked");
}

/// A service create hands the before handler an unsaved record: the original
/// snapshot is empty (`core.NewRecord` in PocketBase).
#[tokio::test]
async fn service_create_before_original_snapshot_is_empty() {
    let mut app = boot_app("app").await;
    let collection = base_collection(&app, "svc_create_before", vec![Field::text("title")]).await;

    let captured: Arc<Mutex<Vec<(bool, String)>>> = Arc::default();
    let seen = Arc::clone(&captured);
    app.hooks_mut().on_record_create.bind(move |event| {
        seen.lock().unwrap().push((
            event.record.original().is_empty(),
            event.record.get_str("title"),
        ));
        Box::pin(async { Ok(()) })
    });

    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "first");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service create");

    assert_eq!(
        captured.lock().unwrap().clone(),
        vec![(true, "first".to_owned())],
        "create before events keep an empty original snapshot"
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
async fn find_first_by_filter_returns_a_hit_and_none_for_a_miss() {
    let app = test_app().await;
    let collection = base_collection(&app, "svc_find_first", vec![Field::text("title")]).await;
    for title in ["one", "two"] {
        let mut record = Record::new(Arc::clone(&collection));
        record.set("title", title);
        app.record_service()
            .save(&mut record, None)
            .await
            .expect("seed record");
    }

    let found = app
        .record_service()
        .find_first_by_filter(&collection, "title = 'two'", ())
        .await
        .expect("find first record")
        .expect("matching record");
    assert_eq!(found.get_str("title"), "two");

    // `{:name}` placeholders are filled from the params map.
    let found = app
        .record_service()
        .find_first_by_filter(&collection, "title = {:title}", [("title", "one")])
        .await
        .expect("find first record by param")
        .expect("matching record");
    assert_eq!(found.get_str("title"), "one");

    // An empty filter is "no WHERE clause" (Go's `FindRecordsByFilter`).
    let any = app
        .record_service()
        .find_first_by_filter(&collection, "", ())
        .await
        .expect("empty filter")
        .expect("a seeded record");
    assert!(
        ["one", "two"].contains(&any.get_str("title").as_str()),
        "unexpected row: {}",
        any.get_str("title")
    );

    // A miss is `Ok(None)`, not an error (Go returns `sql.ErrNoRows`).
    let missing = app
        .record_service()
        .find_first_by_filter(&collection, "title = 'nope'", ())
        .await
        .expect("a miss must not be an error");
    assert!(missing.is_none());

    // A broken filter is the HTTP list endpoint's generic 400.
    let error = app
        .record_service()
        .find_first_by_filter(&collection, "title =", ())
        .await
        .expect_err("invalid filter must fail");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.message,
        "Something went wrong while processing your request."
    );
    assert_eq!(error.data, json!({}));
}

#[tokio::test]
async fn find_many_sorts_filters_and_paginates() {
    let app = test_app().await;
    let collection = base_collection(
        &app,
        "svc_find_many",
        vec![Field::text("title"), Field::number("count")],
    )
    .await;
    for (index, title) in ["a", "b", "c", "d"].into_iter().enumerate() {
        let mut record = Record::new(Arc::clone(&collection));
        record.set("title", title);
        record.set("count", index as i64 + 1);
        app.record_service()
            .save(&mut record, None)
            .await
            .expect("seed record");
    }
    let service = app.record_service();
    let titles = |records: Vec<Record>| -> Vec<String> {
        records
            .iter()
            .map(|record| record.get_str("title"))
            .collect()
    };

    // `-title` is DESC; `limit + offset` is the SQL window.
    assert_eq!(
        titles(
            service
                .find_many(&collection, "", "-title", 2, 0)
                .await
                .expect("first page")
        ),
        vec!["d".to_owned(), "c".to_owned()]
    );
    assert_eq!(
        titles(
            service
                .find_many(&collection, "", "-title", 2, 2)
                .await
                .expect("second page")
        ),
        vec!["b".to_owned(), "a".to_owned()]
    );
    assert_eq!(
        titles(
            service
                .find_many(&collection, "", "title", 0, 0)
                .await
                .expect("ascending sort")
        ),
        vec![
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
            "d".to_owned()
        ]
    );

    // Filter + sort together.
    assert_eq!(
        titles(
            service
                .find_many(&collection, "count >= 3", "title", 0, 0)
                .await
                .expect("filtered page")
        ),
        vec!["c".to_owned(), "d".to_owned()]
    );

    // An unknown sort field is the generic 400.
    let error = service
        .find_many(&collection, "", "-missing", 0, 0)
        .await
        .expect_err("unknown sort field must fail");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.message,
        "Something went wrong while processing your request."
    );
}

#[tokio::test]
async fn count_matches_the_filter() {
    let app = test_app().await;
    let collection = base_collection(
        &app,
        "svc_count",
        vec![Field::text("title"), Field::number("count")],
    )
    .await;
    for (index, title) in ["a", "b", "c"].into_iter().enumerate() {
        let mut record = Record::new(Arc::clone(&collection));
        record.set("title", title);
        record.set("count", index as i64);
        app.record_service()
            .save(&mut record, None)
            .await
            .expect("seed record");
    }
    let service = app.record_service();

    assert_eq!(service.count(&collection, "").await.expect("count all"), 3);
    assert_eq!(
        service
            .count(&collection, "count >= 1")
            .await
            .expect("filtered count"),
        2
    );
    assert_eq!(
        service
            .count(&collection, "title = 'missing'")
            .await
            .expect("empty count"),
        0
    );
}

#[tokio::test]
async fn trusted_save_and_delete_bypass_nil_rules() {
    let app = test_app().await;
    let collection = base_collection(&app, "svc_trusted", vec![Field::text("title")]).await;
    {
        // PocketBase treats a nil rule as "superusers only".
        let mut locked = (*collection).clone();
        locked.create_rule = None;
        locked.update_rule = None;
        locked.delete_rule = None;
        app.save_collection(&mut locked, Some(collection.as_ref()))
            .await
            .expect("lock the rules");
    }
    let collection = app.collection("svc_trusted").expect("cached collection");

    // The rule path without an actor is the anonymous 403 ...
    let mut record = Record::new(Arc::clone(&collection));
    record.set("title", "trusted");
    let denied = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("an anonymous create against a nil rule must fail");
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(denied.message, "Only superusers can perform this action.");

    // ... while the trusted path (Go's `app.Save`) writes without an actor.
    app.record_service()
        .trusted_save(&mut record)
        .await
        .expect("trusted create");
    assert!(!record.id().is_empty(), "trusted create must assign an id");
    assert_eq!(count_rows(&app, "svc_trusted").await, 1);

    // Updates follow the same split.
    record.set("title", "updated");
    let denied = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("an anonymous update against a nil rule must fail");
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    app.record_service()
        .trusted_save(&mut record)
        .await
        .expect("trusted update");
    let stored = app
        .record_service()
        .find_first_by_filter(&collection, "title = {:title}", [("title", "updated")])
        .await
        .expect("find updated record")
        .expect("updated row");
    assert_eq!(stored.id(), record.id());

    // Deletes follow the same split.
    let denied = app
        .record_service()
        .delete(&record, None)
        .await
        .expect_err("an anonymous delete against a nil rule must fail");
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    app.record_service()
        .trusted_delete(&record)
        .await
        .expect("trusted delete");
    assert_eq!(count_rows(&app, "svc_trusted").await, 0);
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

// ---------------------------------------------------------------------------
// Programmatic auth passwords (corpus auth-005)
//
// PocketBase's programmatic create is `record.SetPassword(pwd)` + `app.Save`,
// which never goes through `forms.RecordUpsert` and therefore requires no
// `passwordConfirm` (`core/record_model_auth.go:51`). The HTTP record endpoint
// keeps the form requirement.
// ---------------------------------------------------------------------------

/// Saves a public auth collection (public `createRule`) with the default
/// password-auth options and returns the cached handle.
async fn auth_collection(app: &App, name: &str) -> Arc<Collection> {
    let mut collection = Collection::new_auth(name);
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    // Programmatic collection creation does not inject the `created`/`updated`
    // autodate fields that the dashboard/system migrations normally send.
    collection.ensure_timestamps();
    app.save_collection(&mut collection, None)
        .await
        .expect("save auth collection");
    app.collection(name).expect("cached auth collection")
}

/// Reads the raw stored `password` column of one auth record.
async fn stored_password(app: &App, collection: &str, id: &str) -> String {
    let table = quote_identifier(collection);
    let id = id.to_owned();
    app.db()
        .with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT `password` FROM {table} WHERE id = ?1"),
                [id],
                |row| row.get(0),
            )
        })
        .await
        .expect("read stored password")
}

#[tokio::test]
async fn programmatic_auth_create_hashes_once_and_allows_password_login() {
    let app = test_app().await;
    let collection = auth_collection(&app, "svc_auth_create").await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("email", "member@example.com");
    // Pb `SetPassword`: no `passwordConfirm` anywhere in the programmatic path.
    record
        .set_password("password123")
        .expect("stage the password");
    // Pb `ValidatePassword` works before the save, against the staged hash.
    record
        .validate_password("password123")
        .expect("the staged password verifies");
    assert!(
        record.validate_password("wrong-password").is_err(),
        "a wrong password must not verify"
    );
    // The plain value never reaches the record payload; the hash does.
    assert!(
        !record.json().to_string().contains("password123"),
        "the plain password must not be serialized: {}",
        record.json()
    );

    let outcome = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect("create auth record without passwordConfirm");
    assert!(outcome.created);
    assert!(!record.id().is_empty(), "create must assign an id");
    assert_eq!(count_rows(&app, "svc_auth_create").await, 1);

    // The row stores exactly one bcrypt pass over the plain value.
    let stored = stored_password(&app, "svc_auth_create", record.id()).await;
    assert!(stored.starts_with("$2"), "not a bcrypt hash: {stored:?}");
    assert!(
        ferrobase_auth::password::verify_password("password123", &stored),
        "the stored hash must verify the plain password"
    );
    // The save consumed the plain value but kept the hash on the model, like
    // PocketBase's save interceptor (`core/field_password.go`).
    assert!(
        record.staged_password().is_none(),
        "a successful save consumes the staged plain value"
    );
    assert!(
        record.staged_password_hash().is_some(),
        "the hash stays on the saved record for ValidatePassword"
    );

    // The hydrated record verifies the password (against the retained hash; the
    // persisted `password` column is hidden from row reads like PocketBase's).
    record
        .validate_password("password123")
        .expect("the retained hash verifies the password");
    assert!(record.validate_password("wrong-password").is_err());

    // ... and the HTTP login endpoint accepts the credentials.
    let (status, body) = http_json(
        &app,
        Method::POST,
        "/api/collections/svc_auth_create/auth-with-password",
        json!({"identity": "member@example.com", "password": "password123"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "login must answer a token: {body}"
    );
    assert_eq!(body["record"]["id"], json!(record.id()));
}

#[tokio::test]
async fn programmatic_auth_create_without_password_still_fails() {
    let app = test_app().await;
    let collection = auth_collection(&app, "svc_auth_no_password").await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("email", "member@example.com");
    let error = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("an auth create without a password must fail");

    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.message, "Failed to create record.");
    assert_eq!(
        error.data["password"]["code"], "validation_required",
        "unexpected envelope: {error:?}"
    );
    assert_eq!(
        error.data["passwordConfirm"]["code"], "validation_required",
        "unexpected envelope: {error:?}"
    );
    assert_eq!(count_rows(&app, "svc_auth_no_password").await, 0);
}

/// A superuser request auth, enough to act as PocketBase's trusted
/// `app.Save` context without minting a token.
fn superuser() -> ferrobase_api::auth::AuthContext {
    ferrobase_api::auth::AuthContext {
        record: ferrobase_api::auth::AuthRecord {
            id: "superuser_record_01".to_owned(),
            collection_id: "superusers_collection_id".to_owned(),
            collection_name: "_superusers".to_owned(),
        },
        token: String::new(),
    }
}

#[tokio::test]
async fn programmatic_password_update_needs_manage_access_like_the_http_form() {
    let app = test_app().await;
    let collection = auth_collection(&app, "svc_auth_update").await;

    let mut record = Record::new(Arc::clone(&collection));
    record.set("email", "member@example.com");
    record.set_password("password123").expect("stage password");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("create auth record");

    // `oldPassword` is a virtual form field, not record data, so an anonymous
    // update that changes the password hits the same envelope as the HTTP form.
    record
        .set_password("newpassword1")
        .expect("stage the new password");
    let error = app
        .record_service()
        .save(&mut record, None)
        .await
        .expect_err("an anonymous password update must be rejected");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.message, "Failed to update record.");
    assert_eq!(error.data["oldPassword"]["code"], "validation_required");
    assert!(
        ferrobase_auth::password::verify_password(
            "password123",
            &stored_password(&app, "svc_auth_update", record.id()).await
        ),
        "a rejected update must not change the password"
    );

    // The staged value survives the failure, so a superuser actor (PocketBase's
    // trusted programmatic context) can apply it.
    app.record_service()
        .save(&mut record, Some(&superuser()))
        .await
        .expect("superuser password update");
    let stored = stored_password(&app, "svc_auth_update", record.id()).await;
    assert!(
        ferrobase_auth::password::verify_password("newpassword1", &stored),
        "the update must persist a hash of the new password"
    );
    record
        .validate_password("newpassword1")
        .expect("the saved record verifies the new password");
}

#[tokio::test]
async fn http_auth_create_still_requires_password_confirm() {
    let app = test_app().await;
    let _ = auth_collection(&app, "svc_auth_http").await;

    // The HTTP form path keeps PocketBase's `passwordConfirm` requirement ...
    let (status, body) = http_json(
        &app,
        Method::POST,
        "/api/collections/svc_auth_http/records",
        json!({"email": "member@example.com", "password": "password123"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "Failed to create record.");
    assert_eq!(
        body["data"]["passwordConfirm"]["code"],
        "validation_required"
    );
    assert_eq!(
        count_rows(&app, "svc_auth_http").await,
        0,
        "a form create without passwordConfirm must not persist"
    );

    // ... while the confirmed form body still creates the record, so the
    // assertion above is about the confirmation and not about a broken
    // endpoint.
    let (status, body) = http_json(
        &app,
        Method::POST,
        "/api/collections/svc_auth_http/records",
        json!({
            "email": "member@example.com",
            "password": "password123",
            "passwordConfirm": "password123",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(count_rows(&app, "svc_auth_http").await, 1);

    let stored = stored_password(&app, "svc_auth_http", body["id"].as_str().unwrap()).await;
    assert!(
        ferrobase_auth::password::verify_password("password123", &stored),
        "the form path must store a verifiable hash"
    );
}
