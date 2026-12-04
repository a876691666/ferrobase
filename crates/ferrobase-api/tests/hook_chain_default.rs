//! A request-level hook chain decides whether the endpoint's default work runs
//! (PocketBase's `e.Next()`).
//!
//! PocketBase's default callbacks check `e.Written()` first and, when the
//! handler returned without `e.Next()`, answer `200 OK` with an empty body —
//! never `204` — instead of running their own work. Ferrobase derives that
//! decision from the chain cursor alone: there is no separate flag, so the only
//! switch is `event.next()`. The API trigger helpers evaluate the outcome in
//! PocketBase's order:
//!
//! 1. a stored response wins (`set_response`/`set_json`/`set_text`),
//! 2. otherwise a handler that did not call `next()` answers `200 OK` with an
//!    empty body,
//! 3. otherwise the default logic runs because the handler called `next()`.
//!
//! These tests pin that contract end to end through the real router:
//!
//! 1. record create — the row is not written and the response is an empty 200,
//! 2. record list — the page query/serialization does not run,
//! 3. settings update — the snapshot is neither applied nor persisted,
//! 4. batch — no sub-request executes,
//! 5. auth-with-password — no auth token response is produced,
//! 6. a stored response wins over a stopped chain,
//! 7. calling `next()` keeps the default write (regression guard),
//! 8. collection create — the collection is not persisted and the response is
//!    an empty `200`.

mod common;

use common::boot_app;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::router;
use ferrobase_auth::password::hash_password_with_cost;
use ferrobase_core::{App, ChainEvent, Settings};
use ferrobase_schema::{Collection, Field, quote_identifier};
use http_body_util::BodyExt;
use rusqlite::types::Value as SqlValue;
use serde_json::json;
use tower::ServiceExt;

const TEAPOT_BODY: &str = "written by the hook";

async fn test_app(label: &str) -> App {
    boot_app(label).await
}

async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    common::base_collection(app, name, fields).await
}

/// A superuser request auth, enough to reach the superuser-only endpoints
/// without minting a token.
fn superuser() -> AuthContext {
    AuthContext {
        record: AuthRecord {
            id: "superuser_record_01".to_owned(),
            collection_id: "superusers_collection_id".to_owned(),
            collection_name: "_superusers".to_owned(),
        },
        token: String::new(),
    }
}

async fn db_count(app: &App, sql: &str) -> i64 {
    let sql = sql.to_owned();
    app.db()
        .with_conn(move |conn| conn.query_row(&sql, [], |row| row.get::<_, i64>(0)))
        .await
        .expect("count rows")
}

/// Seeds an auth record through SQL, mirroring PocketBase's stored columns.
async fn seed_auth_record(app: &App, email: &str, password: &str, index: usize) -> String {
    let id = format!("o{index:014}");
    let hash = hash_password_with_cost(password, 4).expect("hash password");
    let token_key = ferrobase_auth::random::random_string(50);
    let now = "2026-01-01 00:00:00.000Z";
    let sql = format!(
        "INSERT INTO {} (`id`, `password`, `tokenKey`, `email`, `emailVisibility`, `verified`, `created`, `updated`)
         VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?5)",
        quote_identifier("users")
    );
    let values = [
        SqlValue::Text(id.clone()),
        SqlValue::Text(hash),
        SqlValue::Text(token_key),
        SqlValue::Text(email.to_owned()),
        SqlValue::Text(now.to_owned()),
    ];
    app.db()
        .with_write(move |conn| conn.execute(&sql, rusqlite::params_from_iter(values.iter())))
        .await
        .expect("seed auth record");
    id
}

fn hook_response(status: StatusCode) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(TEAPOT_BODY))
        .expect("hook response")
}

/// Sends one request through the real router, keeping the response
/// `Content-Type` so a test can pin the "no default content type" part of the
/// empty `200`.
async fn send(
    app: &Arc<App>,
    method: Method,
    uri: &str,
    body: Option<String>,
    auth: Option<AuthContext>,
) -> (StatusCode, Option<String>, Vec<u8>) {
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
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    (status, content_type, bytes.to_vec())
}

/// Asserts PocketBase's stopped-chain shape: `200 OK`, an empty body and no
/// implicit content type (Go writes neither `204` nor a JSON content type).
fn assert_empty_200(status: StatusCode, content_type: Option<&str>, body: &[u8]) {
    assert_eq!(
        status,
        StatusCode::OK,
        "a stopped chain must answer 200, not 204"
    );
    assert!(
        body.is_empty(),
        "a stopped chain must answer an empty body, got {:?}",
        String::from_utf8_lossy(body)
    );
    assert!(
        content_type.is_none(),
        "a stopped chain must not add a content type, got {content_type:?}"
    );
}

#[tokio::test]
async fn collection_create_without_next_skips_the_save() {
    let mut app = test_app("collection-create").await;

    // A handler that returns without `next()` stops the chain: the collection
    // is validated no further and never persisted.
    app.hooks_mut()
        .on_collection_create_request
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, content_type, body) = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({"name": "hook_skip_collection", "type": "base", "fields": []}).to_string()),
        Some(superuser()),
    )
    .await;

    assert_empty_200(status, content_type.as_deref(), &body);
    assert!(
        app.collection("hook_skip_collection").is_none(),
        "a stopped chain must not run the default collection save"
    );
}

#[tokio::test]
async fn record_create_without_next_skips_the_write() {
    let mut app = test_app("create").await;
    base_collection(&app, "hook_skip_create", vec![Field::text("title")]).await;

    app.hooks_mut()
        .on_record_create_request
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, content_type, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_skip_create/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_empty_200(status, content_type.as_deref(), &body);
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_skip_create").await;
    assert_eq!(
        count, 0,
        "a stopped chain must not run the default create pipeline"
    );
}

#[tokio::test]
async fn record_list_without_next_returns_the_empty_200() {
    let mut app = test_app("list").await;
    base_collection(&app, "hook_skip_list", vec![Field::text("title")]).await;

    app.hooks_mut()
        .on_records_list_request
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, content_type, body) = send(
        &app,
        Method::GET,
        "/api/collections/hook_skip_list/records",
        None,
        None,
    )
    .await;

    assert_empty_200(status, content_type.as_deref(), &body);
    assert!(
        !String::from_utf8_lossy(&body).contains("\"items\""),
        "a stopped chain must not serialize the default page"
    );
}

#[tokio::test]
async fn settings_update_without_next_skips_the_save() {
    let mut app = test_app("settings-update").await;
    let app_name_before = app.settings().meta.app_name.clone();

    app.hooks_mut()
        .on_settings_update_request
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, content_type, body) = send(
        &app,
        Method::PATCH,
        "/api/settings",
        Some(json!({"meta": {"appName": "must not be saved"}}).to_string()),
        Some(superuser()),
    )
    .await;

    assert_empty_200(status, content_type.as_deref(), &body);
    assert_eq!(
        app.settings().meta.app_name,
        app_name_before,
        "a stopped chain must leave the in-memory settings untouched"
    );
    let loaded = Settings::load(app.db(), &app.config().settings_encryption())
        .await
        .expect("load settings");
    assert_eq!(
        loaded.expect("persisted settings").meta.app_name,
        app_name_before,
        "a stopped chain must persist nothing"
    );
}

#[tokio::test]
async fn batch_without_next_skips_every_sub_request() {
    let mut app = test_app("batch").await;
    base_collection(&app, "hook_skip_batch", vec![Field::text("title")]).await;
    let mut settings = (*app.settings()).clone();
    settings.batch.enabled = true;
    settings.batch.max_requests = 10;
    app.save_settings(settings).await.expect("enable batch");

    app.hooks_mut()
        .on_batch_request
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, content_type, body) = send(
        &app,
        Method::POST,
        "/api/batch",
        Some(
            json!({
                "requests": [{
                    "method": "POST",
                    "url": "/api/collections/hook_skip_batch/records",
                    "body": {"title": "must not run"},
                }]
            })
            .to_string(),
        ),
        None,
    )
    .await;

    assert_empty_200(status, content_type.as_deref(), &body);
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_skip_batch").await;
    assert_eq!(
        count, 0,
        "no batch sub-request may run while the chain is stopped"
    );
}

#[tokio::test]
async fn auth_with_password_without_next_does_not_issue_a_token() {
    let mut app = test_app("auth").await;
    seed_auth_record(&app, "skip-default@example.com", "secret123", 7).await;

    app.hooks_mut()
        .on_record_auth_with_password_request
        .bind(|_| Box::pin(async { Ok(()) }));
    let app = Arc::new(app);

    let (status, content_type, body) = send(
        &app,
        Method::POST,
        "/api/collections/users/auth-with-password",
        Some(json!({"identity": "skip-default@example.com", "password": "secret123"}).to_string()),
        None,
    )
    .await;

    assert_empty_200(status, content_type.as_deref(), &body);
    assert!(
        !String::from_utf8_lossy(&body).contains("\"token\""),
        "a stopped chain must not produce the auth token response"
    );
}

#[tokio::test]
async fn response_slot_wins_over_a_stopped_chain() {
    let mut app = test_app("precedence").await;
    base_collection(&app, "hook_skip_precedence", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event.set_response(hook_response(StatusCode::IM_A_TEAPOT));
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, content_type, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_skip_precedence/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::IM_A_TEAPOT,
        "a stored response must win over a stopped chain"
    );
    assert_eq!(content_type.as_deref(), Some("text/plain"));
    assert_eq!(String::from_utf8_lossy(&body), TEAPOT_BODY);
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_skip_precedence").await;
    assert_eq!(count, 0, "neither branch may run the default write");
}

#[tokio::test]
async fn next_runs_the_default_write() {
    let mut app = test_app("regression").await;
    base_collection(&app, "hook_skip_false", vec![Field::text("title")]).await;

    // A handler that observes the event and lets the chain continue must not
    // change the default pipeline at all. The `next()` call is the only switch:
    // the write request hooks are PocketBase chains, so an explicit `e.Next()`
    // is the "default work runs" signal.
    app.hooks_mut().on_record_create_request.bind(|event| {
        Box::pin(async move {
            event.next().await?;
            assert!(
                event.next_called(),
                "calling next() reaches the chain's default element"
            );
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, _content_type, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_skip_false/records",
        Some(json!({"title": "stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "default create answers 200");
    let created: serde_json::Value = serde_json::from_slice(&body).expect("json response");
    assert_eq!(created["title"], "stored");
    assert!(
        created["id"].as_str().is_some_and(|id| !id.is_empty()),
        "the default response carries the created row: {created}"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_skip_false").await;
    assert_eq!(count, 1, "the default create pipeline must still write");
}
