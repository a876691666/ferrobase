//! Declarative hook registration (`ferrobase_api::decl`) integration tests.
//!
//! The point of the declarative form is that it is **only** ergonomics: the
//! annotated `async fn` must reach the same `AsyncHook` chain a hand-written
//! `bind`/`bind_tagged` call reaches. These tests therefore assert observable
//! pipeline behaviour (stored column, page window, transport message), not the
//! registration data structure:
//!
//! * an `on_record_create` handler mutates the record the INSERT persists,
//! * two handlers on the same slot run in `priority` order,
//! * one `on_records_list_query` declaration with two collection tags fires for
//!   both collections and narrows the page and the count,
//! * an `on_mailer_send` handler still runs as a chain and its priority binding
//!   runs before the terminal transport send.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, header};
use ferrobase_api::decl::{
    install_all, install_all_for, on_mailer_send, on_record_create, on_records_list_query,
};
use ferrobase_api::router;
use ferrobase_core::{App, ChainEvent, MailerEvent, RecordEvent, RecordsListQueryEvent, Result};
use ferrobase_dbx::RawExpr;
use ferrobase_jobs::mailer::{Mailer, MemoryMailer, Message};
use ferrobase_schema::Field;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// `on_record_create`, priority `-1`: the first handler normalises the title.
///
/// The mutation is written back by the record pipeline, so the stored column
/// (not only the response) must carry `HELLO`.
#[on_record_create(collection = "decl_posts", priority = -1)]
async fn uppercase_title(event: &mut RecordEvent) -> Result<()> {
    let title = event.record.get_str("title");
    event.record.set("title", title.to_uppercase());
    Ok(())
}

/// Second handler on the same slot, priority `0`: it must observe the title the
/// `-1` handler already normalised.
#[on_record_create(collection = "decl_posts", priority = 0)]
async fn remember_the_title_it_saw(event: &mut RecordEvent) -> Result<()> {
    let title = event.record.get_str("title");
    event.record.set("seen", title);
    Ok(())
}

/// One declaration bound to two collections: both tags must observe the list
/// query and narrow it.
#[on_records_list_query(collection = ["decl_list", "decl_list_more"])]
async fn hide_empty_titles(event: &mut RecordsListQueryEvent) -> Result<()> {
    event.and_where(RawExpr::new("title != ?", vec![json!("")]));
    event.set_per_page(1);
    event.next().await
}

/// `on_mailer_send` is still a PocketBase chain: this handler marks the
/// message and continues to the transport with `next()`.
#[on_mailer_send(priority = -100)]
async fn mark_the_message(event: &mut MailerEvent) -> Result<()> {
    event
        .message
        .headers
        .insert("x-declared-hook".to_owned(), "yes".to_owned());
    event.next().await
}

/// Drives the real router for `app` and returns `(status, parsed JSON body)`.
async fn send(app: &Arc<App>, method: Method, uri: &str, body: Value) -> (u16, Value) {
    let payload = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload))
        .expect("build request");
    let response = router(Arc::clone(app))
        .oneshot(request)
        .await
        .expect("router response");
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("JSON response")
    };
    (status, value)
}

/// POSTs a record and asserts the pipeline accepted it.
async fn seed(app: &Arc<App>, collection: &str, body: Value) {
    let (status, reply) = send(
        app,
        Method::POST,
        &format!("/api/collections/{collection}/records"),
        body,
    )
    .await;
    assert_eq!(status, 200, "seed {collection}: {reply}");
}

#[tokio::test]
async fn declared_create_hooks_mutate_the_stored_record_in_priority_order() {
    let mut app = common::boot_app("decl-create").await;
    install_all(app.hooks_mut());
    common::base_collection(
        &app,
        "decl_posts",
        vec![Field::text("title"), Field::text("seen")],
    )
    .await;
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/decl_posts/records",
        json!({"title": "hello"}),
    )
    .await;
    assert_eq!(status, 200, "create: {created}");
    assert_eq!(
        created["title"],
        json!("HELLO"),
        "the priority -1 handler must normalise the title: {created}"
    );
    assert_eq!(
        created["seen"],
        json!("HELLO"),
        "the priority 0 handler must run after the -1 handler: {created}"
    );

    // The mutation is the stored column, not only the response body.
    let id = created["id"].as_str().expect("created record id");
    let (status, stored) = send(
        &app,
        Method::GET,
        &format!("/api/collections/decl_posts/records/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "view: {stored}");
    assert_eq!(stored["title"], json!("HELLO"));
    assert_eq!(stored["seen"], json!("HELLO"));

    // A different collection is not tagged by the declarations: it keeps the
    // submitted value.
    common::base_collection(&app, "decl_other", vec![Field::text("title")]).await;
    let (status, other) = send(
        &app,
        Method::POST,
        "/api/collections/decl_other/records",
        json!({"title": "hello"}),
    )
    .await;
    assert_eq!(status, 200, "create other: {other}");
    assert_eq!(
        other["title"],
        json!("hello"),
        "the tag must scope the declaration to its collection: {other}"
    );
}

#[tokio::test]
async fn declared_list_query_hook_fires_for_every_collection_tag() {
    let mut app = common::boot_app("decl-list").await;
    install_all(app.hooks_mut());
    for collection in ["decl_list", "decl_list_more"] {
        common::base_collection(&app, collection, vec![Field::text("title")]).await;
    }
    let app = Arc::new(app);

    for collection in ["decl_list", "decl_list_more"] {
        for title in ["alpha", "", "beta"] {
            seed(&app, collection, json!({"title": title})).await;
        }
    }

    for collection in ["decl_list", "decl_list_more"] {
        let (status, page) = send(
            &app,
            Method::GET,
            &format!("/api/collections/{collection}/records?perPage=3"),
            Value::Null,
        )
        .await;
        assert_eq!(status, 200, "{collection} list: {page}");
        assert_eq!(
            page["totalItems"],
            json!(2),
            "the hook condition must narrow the count for {collection}: {page}"
        );
        assert_eq!(
            page["perPage"],
            json!(1),
            "the hook page window must reach the response for {collection}: {page}"
        );
        assert_eq!(
            page["items"].as_array().map(Vec::len),
            Some(1),
            "one row per page after the hook for {collection}: {page}"
        );
        for item in page["items"].as_array().expect("items") {
            assert_ne!(
                item["title"],
                json!(""),
                "the empty title must be filtered for {collection}: {page}"
            );
        }
    }

    // The tables still hold every seeded row: the hook narrowed the query, not
    // the data.
    let rows: i64 = app
        .db()
        .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM decl_list", [], |row| row.get(0)))
        .await
        .expect("count rows");
    assert_eq!(rows, 3, "the declaration must not delete rows");
}

#[tokio::test]
async fn declared_mailer_hook_runs_before_the_transport_send() {
    let mut app = common::boot_app("decl-mailer").await;
    install_all_for(&mut app);

    let mailer = Arc::new(MemoryMailer::new());
    app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);

    let message = Message::new()
        .with_from(("Acme", "support@example.com"))
        .with_to("user@example.com")
        .with_subject("declared hooks")
        .with_html("<p>hi</p>");
    app.send_mail(message).await.expect("send the message");

    let sent = mailer.sent();
    assert_eq!(
        sent.len(),
        1,
        "the handler calls next(), so the transport still sends exactly once"
    );
    assert_eq!(
        sent[0].headers.get("x-declared-hook").map(String::as_str),
        Some("yes"),
        "the declared handler must mutate the message the transport sends"
    );
}
