//! Record query hook (`on_records_list_query` / `on_record_*_query`)
//! integration tests.
//!
//! The query hooks fire after the rule/filter/page query was built and before
//! it runs. A handler may narrow the statement with `and_where`/`or_where` and
//! (for the list hook) change the page/perPage/skipTotal values; a handler
//! error aborts the request (list → 400, single record → 404).

mod common;

use common::boot_app;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::router;
use ferrobase_core::{App, ChainEvent};
use ferrobase_dbx::RawExpr;
use ferrobase_record::Record;
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn test_app() -> App {
    boot_app("app").await
}

async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    common::base_collection(app, name, fields).await
}

async fn seed(app: &App, collection: &Collection, title: &str) -> String {
    let mut record = Record::new(Arc::new(collection.clone()));
    record.set("title", title);
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");
    record.id().to_owned()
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

#[tokio::test]
async fn list_query_condition_and_paging_change_the_returned_page() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_list", vec![Field::text("title")]).await;
    for title in ["keep", "drop", "keep two"] {
        seed(&app, &collection, title).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_list", 0, |event| {
            // PocketBase-style port: the event builders are chainable, so a
            // handler reads `e.AndWhere(expr).SetPage(2).SetPerPage(1)` as one
            // expression.
            event
                .and_where(RawExpr::new("title LIKE ?", vec![json!("keep%")]))
                .set_page(2)
                .set_per_page(1);
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_list/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["totalItems"], 2,
        "the hook condition must narrow the count"
    );
    assert_eq!(body["totalPages"], 2);
    assert_eq!(body["page"], 2, "the hook page must be applied: {body}");
    assert_eq!(body["perPage"], 1);
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(1),
        "the hook condition must narrow the page: {body}"
    );
    assert_eq!(body["items"][0]["title"], "keep two");
}

#[tokio::test]
async fn list_query_or_where_widens_the_hook_condition() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_or_where", vec![Field::text("title")]).await;
    for title in ["keep", "drop", "other"] {
        seed(&app, &collection, title).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_or_where", 0, |event| {
            // PocketBase's `OrWhere`: the two hook terms form one `OR` group
            // that is AND-ed with the request's own query, so "drop" joins the
            // "keep%" match and "other" stays out.
            event
                .and_where(RawExpr::new("title LIKE ?", vec![json!("keep%")]))
                .or_where(RawExpr::new("title = ?", vec![json!("drop")]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_or_where/records?sort=title",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["totalItems"], 2,
        "the OR group must keep keep% and drop, not other: {body}"
    );
    let titles: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].as_str().expect("title"))
        .collect();
    assert_eq!(
        titles,
        ["drop", "keep"],
        "the OR hook term must widen the page: {body}"
    );
}

#[tokio::test]
async fn list_query_hook_runs_once_for_the_page_and_the_count() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_list_once", vec![Field::text("title")]).await;
    seed(&app, &collection, "one").await;

    let calls = Arc::new(Mutex::new(0_usize));
    let seen = Arc::clone(&calls);
    app.hooks_mut().on_records_list_query.bind(move |event| {
        let seen = Arc::clone(&seen);
        Box::pin(async move {
            *seen.lock().unwrap() += 1;
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_list_once/records",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(body["totalItems"], 1);
    assert_eq!(
        *calls.lock().unwrap(),
        1,
        "the list hook must fire once per request, not once for the count too"
    );
}

#[tokio::test]
async fn list_query_hook_error_returns_the_generic_400() {
    let mut app = test_app().await;
    base_collection(&app, "query_list_error", vec![Field::text("title")]).await;
    app.hooks_mut()
        .on_records_list_query
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("denied")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_list_error/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Something went wrong while processing your request.",
        "a list query hook error maps to PocketBase's generic 400"
    );
}

#[tokio::test]
async fn view_query_condition_can_hide_the_record_and_error_is_404() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_view", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "visible").await;

    app.hooks_mut()
        .on_record_view_query
        .bind_tagged("query_view", 0, |event| {
            event.and_where(RawExpr::new("title = ?", vec![json!("other")]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/query_view/records/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a condition that matches no row must follow the normal 404: {body}"
    );
}

#[tokio::test]
async fn view_query_hook_error_returns_404() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_view_error", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "visible").await;
    app.hooks_mut()
        .on_record_view_query
        .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("denied")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/query_view_error/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND, "response: {body}");
    assert_eq!(body["message"], "The requested resource wasn't found.");
}

#[tokio::test]
async fn update_query_condition_blocks_the_shared_update_pipeline() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_update", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "unchanged").await;

    app.hooks_mut()
        .on_record_update_query
        .bind_tagged("query_update", 0, |event| {
            event.and_where(RawExpr::new("title = ?", vec![json!("no-match")]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/query_update/records/{id}"),
        json!({"title": "changed"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the update query condition must hide the row: {body}"
    );

    // The aborted update must not have written anything.
    let stored = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("load record")
        .expect("record exists");
    assert_eq!(stored.get_str("title"), "unchanged");
}

#[tokio::test]
async fn delete_query_condition_blocks_the_shared_delete_pipeline() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_delete", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "kept").await;

    app.hooks_mut()
        .on_record_delete_query
        .bind_tagged("query_delete", 0, |event| {
            event.and_where(RawExpr::new("title = ?", vec![json!("no-match")]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/query_delete/records/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the delete query condition must hide the row: {body}"
    );

    let stored = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("load record")
        .expect("the record must still exist");
    assert_eq!(stored.get_str("title"), "kept");
}

#[tokio::test]
async fn record_service_uses_the_shared_query_trigger_with_the_default_context() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_service", vec![Field::text("title")]).await;
    let mut record = Record::new(collection.clone());
    record.set("title", "service");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service create");

    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    app.hooks_mut()
        .on_record_update_query
        .bind_tagged("query_service", 0, move |event| {
            let log = Arc::clone(&log);
            let context = event.context.clone();
            let actor = event.actor.clone();
            Box::pin(async move {
                log.lock().unwrap().push(context.context);
                assert!(actor.is_none());
                event.next().await?;
                Ok(())
            })
        });

    record.set("title", "service updated");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("service update");

    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["default"],
        "the service path has no HTTP request and uses the default context"
    );
}

#[tokio::test]
async fn list_query_can_skip_the_total_count() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_skip_total", vec![Field::text("title")]).await;
    seed(&app, &collection, "one").await;

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_skip_total", 0, |event| {
            event.set_skip_total(true);
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_skip_total/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(body["totalItems"], -1);
    assert_eq!(body["totalPages"], -1);
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(1),
        "skipping the count must not skip the page: {body}"
    );
}

#[tokio::test]
async fn list_query_hook_sort_overrides_the_request_sort() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "query_list_sort",
        vec![Field::text("title"), Field::autodate_created("created")],
    )
    .await;
    // Autodates have millisecond precision; spacing the inserts keeps `created`
    // strictly increasing so the expected order is deterministic.
    for title in ["first", "second", "third"] {
        seed(&app, &collection, title).await;
        tokio::time::sleep(Duration::from_millis(3)).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_list_sort", 0, |event| {
            event.set_sort("-created");
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_list_sort/records?sort=created",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    let titles: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].as_str().expect("title"))
        .collect();
    assert_eq!(
        titles,
        ["third", "second", "first"],
        "the hook sort must override the request's `sort=created`: {body}"
    );
}

#[tokio::test]
async fn list_query_hook_empty_sort_clears_the_request_sort() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "query_list_clear_sort",
        vec![Field::text("title"), Field::autodate_created("created")],
    )
    .await;
    for title in ["first", "second", "third"] {
        seed(&app, &collection, title).await;
        tokio::time::sleep(Duration::from_millis(3)).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_list_clear_sort", 0, |event| {
            event.set_sort("");
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_list_clear_sort/records?sort=-created",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(3),
        "clearing the sort must still return every row: {body}"
    );
    let titles: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].as_str().expect("title"))
        .collect();
    assert_eq!(
        titles,
        ["first", "second", "third"],
        "an empty hook sort must clear `sort=-created` and fall back to rowid order: {body}"
    );
}

#[tokio::test]
async fn query_hook_sort_does_not_change_the_error_paths() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_sort_error", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "visible").await;

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_sort_error", 0, |event| {
            event.set_sort("-created");
            Box::pin(async { Err(ferrobase_core::hooks::hook_error("denied")) })
        });
    app.hooks_mut()
        .on_record_view_query
        .bind_tagged("query_sort_error", 0, |event| {
            event.set_sort("-created");
            Box::pin(async { Err(ferrobase_core::hooks::hook_error("denied")) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_sort_error/records",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], "Something went wrong while processing your request.",
        "a list hook error still maps to PocketBase's generic 400 even with a sort set"
    );

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/query_sort_error/records/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "response: {body}");
    assert_eq!(
        body["message"], "The requested resource wasn't found.",
        "a view hook error still maps to the normal 404 even with a sort set"
    );
}

#[tokio::test]
async fn view_query_sort_is_rendered_on_the_point_read() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "query_view_sort",
        vec![Field::text("title"), Field::autodate_created("created")],
    )
    .await;
    let id = seed(&app, &collection, "visible").await;

    app.hooks_mut()
        .on_record_view_query
        .bind_tagged("query_view_sort", 0, |event| {
            event.set_sort("-created");
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/query_view_sort/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "a hook-set ORDER BY must render without breaking the point read: {body}"
    );
    assert_eq!(body["id"], id);
    assert_eq!(body["title"], "visible");
}

#[tokio::test]
async fn query_hooks_match_the_collection_id_tag() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_id_tag", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "visible").await;

    let calls = Arc::new(Mutex::new(0_usize));
    let seen = Arc::clone(&calls);
    app.hooks_mut()
        .on_record_view_query
        .bind_tagged(collection.id.clone(), 0, move |event| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                *seen.lock().unwrap() += 1;
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/query_id_tag/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "view response: {body}");
    assert_eq!(
        *calls.lock().unwrap(),
        1,
        "a hook bound to the collection id must observe the event"
    );
}

#[tokio::test]
async fn list_query_handle_mutation_narrows_the_page_and_the_total() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_handle_narrow", vec![Field::text("title")]).await;
    for title in ["keep", "drop", "keep two"] {
        seed(&app, &collection, title).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_handle_narrow", 0, |event| {
            event
                .query_mut()
                .expect("the list endpoint must install the built query")
                .and_where_mut(RawExpr::new("title LIKE ?", vec![json!("keep%")]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_handle_narrow/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["totalItems"], 2,
        "a query_mut() filter must narrow the count rendered from to_count_sql: {body}"
    );
    let titles: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].as_str().expect("title"))
        .collect();
    assert_eq!(
        titles,
        ["keep", "keep two"],
        "a query_mut() filter must narrow the page rendered from to_sql: {body}"
    );
}

#[tokio::test]
async fn list_query_handle_order_and_limit_change_the_page_window() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "query_handle_order",
        vec![
            Field::text("title"),
            Field::number("rank"),
            Field::autodate_created("created"),
        ],
    )
    .await;
    // Every row ties on `rank`, so the appended ORDER BY term is the one that
    // decides the order (a deterministic total key, unlike SQLite's row order).
    for title in ["first", "second", "third"] {
        let mut record = Record::new(Arc::clone(&collection));
        record.set("title", title);
        record.set("rank", 0);
        app.record_service()
            .save(&mut record, None)
            .await
            .expect("seed record");
        tokio::time::sleep(Duration::from_millis(3)).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_handle_order", 0, |event| {
            event
                .query_mut()
                .expect("the list endpoint must install the built query")
                .order_by_mut("created DESC")
                .limit_mut(2);
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_handle_order/records?sort=rank",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["perPage"], 2,
        "the response perPage must be derived from the query's LIMIT: {body}"
    );
    assert_eq!(body["page"], 1);
    assert_eq!(
        body["totalItems"], 3,
        "the count ignores ORDER BY/LIMIT: {body}"
    );
    assert_eq!(body["totalPages"], 2);
    let titles: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].as_str().expect("title"))
        .collect();
    assert_eq!(
        titles,
        ["third", "second"],
        "the appended ORDER BY and LIMIT must reach the executed page: {body}"
    );
}

#[tokio::test]
async fn list_query_handle_exposes_a_resolver_for_relation_paths() {
    let mut app = test_app().await;
    let authors = base_collection(&app, "query_handle_authors", vec![Field::text("name")]).await;
    let posts = base_collection(
        &app,
        "query_handle_posts",
        vec![
            Field::text("title"),
            Field::relation("author", authors.id.clone(), 1),
        ],
    )
    .await;

    let mut alice = Record::new(Arc::clone(&authors));
    alice.set("name", "Alice");
    app.record_service()
        .save(&mut alice, None)
        .await
        .expect("seed author");
    let mut bob = Record::new(Arc::clone(&authors));
    bob.set("name", "Bob");
    app.record_service()
        .save(&mut bob, None)
        .await
        .expect("seed author");

    for (title, author) in [("alice post", &alice), ("bob post", &bob)] {
        let mut post = Record::new(Arc::clone(&posts));
        post.set("title", title);
        post.set_relation("author", [author.id()])
            .expect("set relation");
        app.record_service()
            .save(&mut post, None)
            .await
            .expect("seed post");
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_handle_posts", 0, |event| {
            // The same owned resolver the endpoint used must resolve the dotted
            // relation path, not just plain columns.
            let resolved = event
                .resolver_mut()
                .expect("the list endpoint must install the field resolver")
                .resolve("author.name")
                .expect("author.name is a resolvable relation path");
            assert!(
                resolved.relation_path().is_some(),
                "author.name must carry the resolver join path"
            );

            // Rendered through the generic filter compiler, the resolved path
            // yields executable SQL (the renderer wraps it in its correlated
            // relation product), which the handler ANDs into the real query.
            let mut resolver = event.resolver().expect("resolver").clone();
            let expression =
                ferrobase_filter::parse("author.name = \"Alice\"").expect("parse filter");
            let compiled = expression
                .compile(&mut resolver)
                .expect("compile resolved relation path");
            event
                .query_mut()
                .expect("query handle")
                .and_where_mut(RawExpr::new(compiled.sql, compiled.params));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_handle_posts/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["totalItems"], 1,
        "the resolved relation must narrow the total: {body}"
    );
    assert_eq!(
        body["items"][0]["title"], "alice post",
        "the resolved relation path must narrow the page: {body}"
    );
}

#[tokio::test]
async fn list_query_resolver_exposes_pocketbase_shape() {
    let mut app = test_app().await;
    let authors = base_collection(&app, "resolver_shape_authors", vec![Field::text("name")]).await;
    let posts = base_collection(
        &app,
        "resolver_shape_posts",
        vec![
            Field::text("title"),
            Field::relation("author", authors.id.clone(), 1),
        ],
    )
    .await;

    let mut alice = Record::new(Arc::clone(&authors));
    alice.set("name", "Alice");
    app.record_service()
        .save(&mut alice, None)
        .await
        .expect("seed author");
    let mut post = Record::new(Arc::clone(&posts));
    post.set("title", "shaped");
    post.set_relation("author", [alice.id()])
        .expect("set relation");
    app.record_service()
        .save(&mut post, None)
        .await
        .expect("seed post");

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("resolver_shape", 0, |event| {
            {
                let resolver = event
                    .resolver()
                    .expect("the list endpoint must install the field resolver");

                // PocketBase shape: `Resolve("author.name")` returns the SQL
                // identifier plus the join it needs.
                let resolved = resolver.resolve("author.name").expect("author.name");
                assert_eq!(
                    resolved.identifier, r#""resolver_shape_posts_author"."name""#,
                    "the identifier must be the alias-qualified column"
                );
                assert_eq!(resolved.joins.len(), 1, "one relation hop, one join");
                assert_eq!(
                    resolved
                        .joins
                        .get("resolver_shape_posts_author")
                        .map(String::as_str),
                    Some(r#""resolver_shape_posts_author"."id" = "resolver_shape_posts"."author""#),
                    "the join map must carry the ON condition"
                );
                assert!(
                    resolved.params.is_empty(),
                    "a plain relation path binds no parameters"
                );

                // `Field`/`RegisterField`: a handler-provided column is
                // resolvable by name and wins over the schema.
                resolver.field("pocketbase_shape_probe", "1 + 1");
                assert_eq!(
                    resolver
                        .resolve("pocketbase_shape_probe")
                        .expect("registered field")
                        .identifier,
                    "1 + 1"
                );
                assert!(
                    resolver.resolve("definitely_unknown").is_err(),
                    "an unknown field must report an explicit error"
                );
            }
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/resolver_shape_posts/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["totalItems"], 1,
        "the shape assertions must not disturb the list: {body}"
    );
    assert_eq!(body["items"][0]["title"], "shaped");
}

#[tokio::test]
async fn list_query_handle_legacy_condition_and_sort_still_apply() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "query_handle_legacy",
        vec![Field::text("title"), Field::autodate_created("created")],
    )
    .await;
    for title in ["keep first", "drop", "keep second"] {
        seed(&app, &collection, title).await;
        tokio::time::sleep(Duration::from_millis(3)).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_handle_legacy", 0, |event| {
            event.and_where(RawExpr::new("title LIKE ?", vec![json!("keep%")]));
            event.set_sort("-created");
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_handle_legacy/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(body["totalItems"], 2);
    let titles: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].as_str().expect("title"))
        .collect();
    assert_eq!(
        titles,
        ["keep second", "keep first"],
        "the legacy condition/sort facets must keep working next to the query handle: {body}"
    );
}

#[tokio::test]
async fn view_query_handle_narrows_the_point_read_to_404() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_handle_view", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "visible").await;

    // The row exists and the default point read finds it; the 404 below can
    // only come from the handler's mutation of the real query handle.
    assert!(
        app.record_service()
            .find_by_id(&collection, &id)
            .await
            .expect("load record")
            .is_some(),
        "the seeded row must be findable before the hook narrows the read"
    );

    app.hooks_mut()
        .on_record_view_query
        .bind_tagged("query_handle_view", 0, |event| {
            assert!(
                event.query().is_some(),
                "the view endpoint must install the built point-read query"
            );
            assert!(
                event.resolver().is_some(),
                "the view endpoint must install the field resolver"
            );
            event
                .query_mut()
                .expect("query handle")
                .and_where_mut(RawExpr::new("title = ?", vec![json!("other")]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/query_handle_view/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a query_mut() narrowing that matches no row must follow the normal 404: {body}"
    );
    assert_eq!(body["message"], "The requested resource wasn't found.");
}

#[tokio::test]
async fn update_query_handle_narrows_the_shared_update_pipeline() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_handle_update", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "unchanged").await;

    app.hooks_mut()
        .on_record_update_query
        .bind_tagged("query_handle_update", 0, |event| {
            event
                .query_mut()
                .expect("the update pipeline must install the built query")
                .and_where_mut(RawExpr::new("title = ?", vec![json!("no-match")]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/query_handle_update/records/{id}"),
        json!({"title": "changed"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the narrowed query must hide the row from the shared update pipeline: {body}"
    );

    // The aborted update must not have written anything.
    let stored = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("load record")
        .expect("record exists");
    assert_eq!(stored.get_str("title"), "unchanged");
}

#[tokio::test]
async fn delete_query_handle_narrows_the_shared_delete_pipeline() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_handle_delete", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "kept").await;

    app.hooks_mut()
        .on_record_delete_query
        .bind_tagged("query_handle_delete", 0, |event| {
            event
                .query_mut()
                .expect("the delete pipeline must install the built query")
                .and_where_mut(RawExpr::new("title = ?", vec![json!("no-match")]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/query_handle_delete/records/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the narrowed query must hide the row from the shared delete pipeline: {body}"
    );

    let stored = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("load record")
        .expect("the record must still exist");
    assert_eq!(stored.get_str("title"), "kept");
}

#[tokio::test]
async fn untouched_query_handle_keeps_the_default_view_payload() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "query_handle_untouched",
        vec![Field::text("title"), Field::autodate_created("created")],
    )
    .await;
    let id = seed(&app, &collection, "visible").await;

    app.hooks_mut()
        .on_record_view_query
        .bind_tagged("query_handle_untouched", 0, |event| {
            // Touch both accessors, but leave the handle unmodified. The legacy
            // sort facet must keep working and the payload must not change.
            assert!(
                event.query().is_some(),
                "the view endpoint installs the handle"
            );
            event.set_sort("-created");
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/query_handle_untouched/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "view response: {body}");
    let expected = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("load record")
        .expect("record exists")
        .to_api_map();
    let mut expected = Value::Object(expected);
    expected["collectionId"] = json!(collection.id);
    expected["collectionName"] = json!(collection.name);
    assert_eq!(
        body, expected,
        "an untouched query handle (plus the legacy sort facet) must return the same payload as today"
    );
}

#[tokio::test]
async fn list_query_handle_offset_only_moves_the_window_and_keeps_the_page() {
    let mut app = test_app().await;
    let collection = base_collection(
        &app,
        "query_handle_offset_only",
        vec![Field::text("title"), Field::autodate_created("created")],
    )
    .await;
    for title in ["first", "second", "third", "fourth"] {
        seed(&app, &collection, title).await;
        tokio::time::sleep(Duration::from_millis(3)).await;
    }

    // Only the OFFSET changes: the handler leaves LIMIT (perPage) alone, so the
    // response must keep perPage=2 and derive page=OFFSET/LIMIT+1 = 2.
    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_handle_offset_only", 0, |event| {
            event
                .query_mut()
                .expect("the list endpoint must install the built query")
                .offset_mut(2);
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_handle_offset_only/records?perPage=2&sort=created",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["perPage"], 2,
        "an untouched LIMIT must stay the perPage: {body}"
    );
    assert_eq!(
        body["page"], 2,
        "OFFSET 2 with LIMIT 2 must be reported as page 2: {body}"
    );
    assert_eq!(
        body["totalItems"], 4,
        "the count ignores ORDER BY/LIMIT/OFFSET: {body}"
    );
    assert_eq!(body["totalPages"], 2);
    let titles: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].as_str().expect("title"))
        .collect();
    assert_eq!(
        titles,
        ["third", "fourth"],
        "the handler's OFFSET must select the second window: {body}"
    );
}

#[tokio::test]
async fn update_and_delete_query_handles_cannot_reach_a_row_outside_the_rule() {
    let mut app = test_app().await;
    let mut collection = Collection::new_base("query_rule_scope");
    collection.add_field(Field::text("title"));
    collection.create_rule = Some(String::new());
    collection.update_rule = Some("title = 'allowed'".to_owned());
    collection.delete_rule = Some("title = 'allowed'".to_owned());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");
    let collection = app
        .collection("query_rule_scope")
        .expect("cached collection");

    let allowed = seed(&app, &collection, "allowed").await;
    let denied = seed(&app, &collection, "denied").await;

    // PocketBase ANDs the rule into the `FindRecordById` query before firing the
    // hook (`apis/record_crud.go:457-479` / `:580-601`), so the handler sees a
    // rule-scoped handle and appending a predicate that would hit the rule-out
    // row cannot make it selectable.
    let denied_for_update = denied.clone();
    app.hooks_mut()
        .on_record_update_query
        .bind_tagged("query_rule_scope", 0, move |event| {
            let denied = denied_for_update.clone();
            let built = event
                .query()
                .expect("the update pipeline must install the built query")
                .to_sql()
                .expect("the built query renders");
            assert!(
                built.sql.contains("title"),
                "the update rule must already be part of the built query: {}",
                built.sql
            );
            assert!(
                built.params.contains(&json!("allowed")),
                "the rule value must already be bound into the built query: {:?}",
                built.params
            );
            // Try to make the point read hit the row the rule excludes.
            event
                .query_mut()
                .expect("query handle")
                .and_where_mut(RawExpr::new("id = ?", vec![json!(denied)]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let denied_for_delete = denied.clone();
    app.hooks_mut()
        .on_record_delete_query
        .bind_tagged("query_rule_scope", 0, move |event| {
            let denied = denied_for_delete.clone();
            let built = event
                .query()
                .expect("the delete pipeline must install the built query")
                .to_sql()
                .expect("the built query renders");
            assert!(
                built.sql.contains("title"),
                "the delete rule must already be part of the built query: {}",
                built.sql
            );
            assert!(
                built.params.contains(&json!("allowed")),
                "the rule value must already be bound into the built query: {:?}",
                built.params
            );
            event
                .query_mut()
                .expect("query handle")
                .and_where_mut(RawExpr::new("id = ?", vec![json!(denied)]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/query_rule_scope/records/{allowed}"),
        json!({"title": "changed"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the handler must not reach the rule-out row through the update query: {body}"
    );

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/query_rule_scope/records/{allowed}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the handler must not reach the rule-out row through the delete query: {body}"
    );

    // Neither the in-rule nor the out-of-rule row was touched.
    for (id, title) in [(&allowed, "allowed"), (&denied, "denied")] {
        let stored = app
            .record_service()
            .find_by_id(&collection, id)
            .await
            .expect("load record")
            .expect("the record must still exist");
        assert_eq!(
            stored.get_str("title"),
            title,
            "the aborted update/delete must leave the stored row untouched"
        );
    }
}

#[tokio::test]
async fn list_query_chain_next_runs_the_default_read() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_chain_next", vec![Field::text("title")]).await;
    for title in ["one", "two", "three"] {
        seed(&app, &collection, title).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_chain_next", 0, |event| {
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_chain_next/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["totalItems"], 3,
        "the default read must run when the handler calls next(): {body}"
    );
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(3),
        "all rows are returned: {body}"
    );
}

#[tokio::test]
async fn list_query_chain_without_next_answers_the_empty_200() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_chain_skip", vec![Field::text("title")]).await;
    seed(&app, &collection, "one").await;

    // A handler that returns without `e.Next()` stops the chain: the page/count
    // statements must not run and the endpoint answers Go's un-written `200 OK`.
    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_chain_skip", 0, |_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_chain_skip/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "the un-written 200: {body}");
    assert_eq!(
        body,
        Value::Null,
        "no page was read, so the response body stays empty: {body}"
    );
}

#[tokio::test]
async fn list_query_chain_narrowing_before_next_reaches_the_default_read() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_chain_narrow", vec![Field::text("title")]).await;
    for title in ["keep", "drop", "keep two"] {
        seed(&app, &collection, title).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_chain_narrow", 0, |event| {
            // PocketBase's ordering: the mutation happens before `e.Next()`, so
            // the default read executes the narrowed query for page and count.
            event.and_where(RawExpr::new("title LIKE ?", vec![json!("keep%")]));
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_chain_narrow/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["totalItems"], 2,
        "the narrowed condition must narrow the count: {body}"
    );
    let titles: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["title"].as_str())
        .collect();
    assert_eq!(titles, ["keep", "keep two"], "narrowed page: {body}");
}

#[tokio::test]
async fn list_query_chain_mutation_after_next_does_not_change_the_page() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_chain_after", vec![Field::text("title")]).await;
    for title in ["one", "two"] {
        seed(&app, &collection, title).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_chain_after", 0, |event| {
            Box::pin(async {
                event.next().await?;
                // The default read already took the query at `next()` time, so
                // this narrowing cannot change the executed page (PocketBase's
                // ordering, where `e.Next()` is the read).
                event.and_where(RawExpr::new("title = ?", vec![json!("none")]));
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_chain_after/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["totalItems"], 2,
        "a post-next mutation must not reach the executed read: {body}"
    );
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(2),
        "the page keeps the pre-next result: {body}"
    );
}

#[tokio::test]
async fn view_query_chain_without_next_answers_the_empty_200() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "query_chain_view_skip", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "visible").await;

    // The point read is the chain's terminal element: returning without
    // `e.Next()` must skip it and answer the un-written `200 OK`.
    app.hooks_mut()
        .on_record_view_query
        .bind_tagged("query_chain_view_skip", 0, |_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/api/collections/query_chain_view_skip/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "the un-written 200: {body}");
    assert_eq!(
        body,
        Value::Null,
        "the row was never read, so the body stays empty: {body}"
    );
}

#[tokio::test]
async fn update_query_chain_without_next_answers_the_empty_200_and_writes_nothing() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "query_chain_update_skip", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "unchanged").await;

    app.hooks_mut()
        .on_record_update_query
        .bind_tagged("query_chain_update_skip", 0, |_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/query_chain_update_skip/records/{id}"),
        json!({"title": "changed"}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "the un-written 200: {body}");
    assert_eq!(body, Value::Null, "no row was read or written: {body}");
    let stored = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("load record")
        .expect("record exists");
    assert_eq!(stored.get_str("title"), "unchanged");
}

#[tokio::test]
async fn delete_query_chain_without_next_answers_the_empty_200_and_keeps_the_row() {
    let mut app = test_app().await;
    let collection =
        base_collection(&app, "query_chain_delete_skip", vec![Field::text("title")]).await;
    let id = seed(&app, &collection, "kept").await;

    app.hooks_mut()
        .on_record_delete_query
        .bind_tagged("query_chain_delete_skip", 0, |_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::DELETE,
        &format!("/api/collections/query_chain_delete_skip/records/{id}"),
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "the un-written 200: {body}");
    assert_eq!(body, Value::Null, "no row was read or deleted: {body}");
    let stored = app
        .record_service()
        .find_by_id(&collection, &id)
        .await
        .expect("load record")
        .expect("the record must still exist");
    assert_eq!(stored.get_str("title"), "kept");
}

// ---------------------------------------------------------------------------
// Paging view (`e.Page()` / `e.PerPage()` / `e.SkipTotal()`)
//
// PocketBase exposes the `search.Provider` paging state on the list event and
// converts it into `LIMIT`/`OFFSET` right before executing the query
// (`core/events.go:636-668`, `tools/search/provider.go:297-350`). The event's
// setters replace the provider values; a handler that also narrows the handle
// with `query_mut()` keeps the provider paging.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_query_set_page_and_per_page_drive_the_response_window() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_paging_set", vec![Field::text("title")]).await;
    // `_rowid_ ASC` is the default order, so insertion order is the page order.
    for title in ["keep 1", "drop 1", "keep 2", "keep 3"] {
        seed(&app, &collection, title).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_paging_set", 0, |event| {
            // The handle mutation restricts rows without touching LIMIT/OFFSET:
            // PocketBase's provider paging (and this event's set_page/
            // set_per_page) must still decide the window.
            event
                .query_mut()
                .expect("the list endpoint must install the built query")
                .and_where_mut(RawExpr::new("title LIKE ?", vec![json!("keep%")]));
            event.set_page(2);
            event.set_per_page(2);
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_paging_set/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(body["totalItems"], 3, "the filtered total: {body}");
    assert_eq!(
        body["totalPages"], 2,
        "totalPages must be ceil(totalItems / perPage): {body}"
    );
    assert_eq!(body["page"], 2, "the hook page must be applied: {body}");
    assert_eq!(
        body["perPage"], 2,
        "the hook perPage must be applied: {body}"
    );
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(1),
        "page 2 of perPage 2 holds the third filtered row: {body}"
    );
    assert_eq!(body["items"][0]["title"], "keep 3");
}

#[tokio::test]
async fn list_query_set_per_page_zero_uses_the_pocketbase_default() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_paging_zero", vec![Field::text("title")]).await;
    seed(&app, &collection, "only").await;

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_paging_zero", 0, |event| {
            // `search.Provider.Exec`: perPage <= 0 -> DefaultPerPage (30).
            event.set_per_page(0);
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_paging_zero/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["perPage"], 30,
        "perPage 0 must fall back to PocketBase's DefaultPerPage: {body}"
    );
    assert_eq!(body["page"], 1);
    assert_eq!(body["totalItems"], 1);
    assert_eq!(body["totalPages"], 1);
}

#[tokio::test]
async fn list_query_set_per_page_above_max_is_clamped() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_paging_max", vec![Field::text("title")]).await;
    for title in ["one", "two"] {
        seed(&app, &collection, title).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_paging_max", 0, |event| {
            // `search.Provider.Exec`: perPage > MaxPerPage (1000) -> 1000.
            event.set_per_page(5000);
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_paging_max/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["perPage"], 1000,
        "perPage above MaxPerPage must be clamped: {body}"
    );
    assert_eq!(body["page"], 1);
    assert_eq!(body["totalItems"], 2);
    assert_eq!(
        body["totalPages"], 1,
        "totalPages must use the clamped perPage: {body}"
    );
    assert_eq!(body["items"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn list_query_skip_total_keeps_the_pocketbase_sentinels() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_paging_skip", vec![Field::text("title")]).await;
    for title in ["one", "two", "three"] {
        seed(&app, &collection, title).await;
    }

    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_paging_skip", 0, |event| {
            // `search.Provider.Exec` with SkipTotal: only the page statement
            // runs, and the result keeps the `-1` total sentinels while still
            // reporting the page/perPage view.
            event.set_skip_total(true);
            event.set_per_page(2);
            Box::pin(async {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_paging_skip/records",
        Value::Null,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["totalItems"], -1,
        "skipTotal must keep PocketBase's -1 sentinel: {body}"
    );
    assert_eq!(
        body["totalPages"], -1,
        "skipTotal must keep PocketBase's -1 sentinel: {body}"
    );
    assert_eq!(body["page"], 1);
    assert_eq!(body["perPage"], 2);
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(2),
        "skipping the count must not skip the page: {body}"
    );
}

#[tokio::test]
async fn list_query_event_exposes_the_raw_pocketbase_paging_values() {
    let mut app = test_app().await;
    let collection = base_collection(&app, "query_paging_raw", vec![Field::text("title")]).await;
    for title in ["one", "two", "three"] {
        seed(&app, &collection, title).await;
    }

    // PocketBase's `search.Provider.Parse` stores the `strconv.Atoi` result
    // as-is and the event is triggered before `Exec` (`apis/record_crud.go:88-100`),
    // so handlers see the raw request value: `?page=0` is 0 and
    // `?perPage=5000` is 5000 (the provider's own docs: "Normalization ... is
    // done during `Exec()`", `tools/search/provider.go:137-151`).
    let seen: Arc<Mutex<Vec<(i64, i64)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    app.hooks_mut()
        .on_records_list_query
        .bind_tagged("query_paging_raw", 0, move |event| {
            let recorded = Arc::clone(&recorded);
            let observed = (event.page(), event.per_page());
            Box::pin(async move {
                recorded.lock().unwrap().push(observed);
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_paging_raw/records?page=0&perPage=5000",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(
        body["page"], 1,
        "Exec normalizes page 0 to 1 in the response: {body}"
    );
    assert_eq!(
        body["perPage"], 1000,
        "Exec clamps perPage 5000 to MaxPerPage: {body}"
    );
    assert_eq!(body["totalItems"], 3);
    assert_eq!(body["totalPages"], 1);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_paging_raw/records?page=-3&perPage=-5",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(body["page"], 1, "page -3 normalizes to 1: {body}");
    assert_eq!(body["perPage"], 30, "perPage -5 normalizes to 30: {body}");

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/query_paging_raw/records",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list response: {body}");
    assert_eq!(body["page"], 1);
    assert_eq!(body["perPage"], 30);

    assert_eq!(
        *seen.lock().unwrap(),
        vec![(0, 5000), (-3, -5), (1, 30)],
        "the handler must see the raw provider values, including the NewProvider defaults"
    );
}
