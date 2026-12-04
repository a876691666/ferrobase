//! Hook response override (`e.Written()` approximation) integration tests.
//!
//! PocketBase request handlers can answer the request themselves — `e.JSON`,
//! `e.String`, ... — and returning without `e.Next()` stops the chain before the
//! default body. Ferrobase's core cannot hold an axum response, so request and
//! auth events carry it in an opaque slot filled by `set_response`; the API
//! trigger helpers take it back and return it instead of running the default
//! logic.
//!
//! A handler that writes **and** calls `e.Next()` does not stop the chain:
//! PocketBase still runs the default body, and Go's `net/http` keeps the first
//! status/headers while appending the later body (see contract 13 below).
//!
//! These tests pin the observable contract end to end through the real router:
//!
//! 1. a create-request hook response is returned (status/body included) and the
//!    default create never writes a row,
//! 2. an auth-with-password hook response is returned and no auth record/token
//!    response is produced,
//! 3. an existing flow with no override keeps its byte-identical default
//!    response and still writes the row (regression guard),
//! 4. a collection view-request hook response replaces the serialized
//!    collection,
//! 5. a settings update-request hook response replaces the PATCH response and
//!    the settings are not persisted,
//! 6. a batch request hook response replaces the batch response and no
//!    sub-request runs,
//! 7. a create-request hook that calls `set_json` returns that exact JSON
//!    response (status/body/content-type) and writes no row,
//! 8. a create-request hook that calls `set_text` returns that exact text
//!    response (status/body/content-type) and writes no row,
//! 9. a failed `set_json` serialization returns an error to the handler, stores
//!    no response and lets the default create run,
//! 10. `set_html`, `set_xml`, `set_blob`, `set_stream`, `set_file`,
//!     `set_no_content` and `set_redirect` each return the status, headers and
//!     body their `router.Event` counterpart produces.
//! 11. `set_file`'s `http.ServeContent` negotiation: a byte `Range` answers
//!     `206` + `Content-Range`, `If-Modified-Since` answers `304`, a directory
//!     serves its `index.html`, a missing file answers `404`, an unknown
//!     extension is sniffed like Go's `DetectContentType`, and the
//!     `set_file_with_status` Ferrobase extension keeps a custom status.
//! 12. `set_stream` copies an `AsyncRead` (`ReaderBody`) or a chunk stream like
//!     `e.Stream`'s `io.Copy`.
//! 13. Go's `net/http` write order after `e.Next()`: the default body still
//!     runs, the first writer's status/headers win and the default body is
//!     appended (`set_json` + `next()`, a hook status over the default `200`
//!     and a `set_redirect` + `next()`),
//! 14. Go's `bodyAllowedForStatus`: a `204` first response drops the later
//!     body while the default pipeline still runs.

mod common;

use common::{boot_app, unique_dir};

use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use ferrobase_api::HookResponseExt;
use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::hook_response::{HookResponseRead, ReaderBody};
use ferrobase_api::router;
use ferrobase_auth::password::hash_password_with_cost;
use ferrobase_core::events::ResponseSlot;
use ferrobase_core::{App, ChainEvent, Settings};
use ferrobase_schema::{Collection, Field, quote_identifier};
use http_body_util::BodyExt;
use rusqlite::types::Value as SqlValue;
use serde_json::json;
use tower::ServiceExt;

const TEAPOT_BODY: &str = "written by the hook";

/// What a handler captured from its own written response:
/// `(written, status, content-type, buffered body)`.
type ReadBack = (bool, Option<StatusCode>, Option<String>, Option<Bytes>);

/// What a later handler saw of an earlier handler's response:
/// `(written, status)`.
type Observation = (bool, Option<StatusCode>);

async fn test_app(label: &str) -> App {
    boot_app(label).await
}

async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    common::base_collection(app, name, fields).await
}

/// A superuser request auth, enough to reach the superuser-only collection
/// endpoints without minting a token.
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

async fn send(
    app: &Arc<App>,
    method: Method,
    uri: &str,
    body: Option<String>,
    auth: Option<AuthContext>,
) -> (StatusCode, Vec<u8>) {
    let (status, _, body) = send_full(app, method, uri, body, auth).await;
    (status, body)
}

/// Sends one request through the real router, keeping the response headers so a
/// test can pin the content type, `Location` or body absence alongside status
/// and body.
async fn send_full(
    app: &Arc<App>,
    method: Method,
    uri: &str,
    body: Option<String>,
    auth: Option<AuthContext>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    send_full_with_headers(app, method, uri, body, auth, &[]).await
}

/// [`send_full`] with extra request headers.
///
/// The `set_file` helper reads the conditional and range headers off the
/// event's request snapshot, so the tests that pin `http.ServeContent`'s
/// negotiation send them here.
async fn send_full_with_headers(
    app: &Arc<App>,
    method: Method,
    uri: &str,
    body: Option<String>,
    auth: Option<AuthContext>,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in extra_headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder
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
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    (status, headers, bytes.to_vec())
}

/// Reads one response header as text, if present.
fn header(headers: &axum::http::HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

#[tokio::test]
async fn record_create_request_hook_response_skips_the_write() {
    let mut app = test_app("create").await;
    base_collection(&app, "hook_override_create", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event.set_response(hook_response(StatusCode::IM_A_TEAPOT));
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_override_create/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::IM_A_TEAPOT, "hook status must win");
    assert_eq!(
        String::from_utf8_lossy(&body),
        TEAPOT_BODY,
        "hook body must be the whole response"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_override_create").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after an override"
    );
}

#[tokio::test]
async fn auth_with_password_hook_response_skips_the_token_response() {
    let mut app = test_app("auth").await;
    seed_auth_record(&app, "override@example.com", "secret123", 7).await;

    app.hooks_mut()
        .on_record_auth_with_password_request
        .bind(|event| {
            event.set_response(hook_response(StatusCode::IM_A_TEAPOT));
            Box::pin(async { Ok(()) })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/users/auth-with-password",
        Some(json!({"identity": "override@example.com", "password": "secret123"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::IM_A_TEAPOT, "hook status must win");
    let text = String::from_utf8_lossy(&body);
    assert_eq!(text, TEAPOT_BODY, "hook body must be the whole response");
    assert!(
        !text.contains("\"token\""),
        "no auth token response may be produced: {text}"
    );
}

#[tokio::test]
async fn record_create_without_override_keeps_the_default_response() {
    let app = test_app("default").await;
    base_collection(&app, "hook_no_override", vec![Field::text("title")]).await;
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_no_override/records",
        Some(json!({"title": "stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "default create must still answer 200"
    );
    let created: serde_json::Value = serde_json::from_slice(&body).expect("json response");
    assert_eq!(created["title"], "stored");
    assert!(
        created["id"].as_str().is_some_and(|id| !id.is_empty()),
        "the default response carries the created row: {created}"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_no_override").await;
    assert_eq!(count, 1, "the default create pipeline must still write");
}

#[tokio::test]
async fn collection_view_request_hook_response_skips_serialization() {
    let mut app = test_app("view").await;
    base_collection(&app, "hook_override_view", Vec::new()).await;

    app.hooks_mut().on_collection_view_request.bind(|event| {
        event.set_response(hook_response(StatusCode::IM_A_TEAPOT));
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/hook_override_view",
        None,
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::IM_A_TEAPOT, "hook status must win");
    assert_eq!(
        String::from_utf8_lossy(&body),
        TEAPOT_BODY,
        "the collection model must not be serialized after an override"
    );
}

#[tokio::test]
async fn settings_update_hook_response_skips_validation_and_save() {
    let mut app = test_app("settings-update").await;
    let app_name_before = app.settings().meta.app_name.clone();

    app.hooks_mut().on_settings_update_request.bind(|event| {
        event.set_response(hook_response(StatusCode::IM_A_TEAPOT));
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        "/api/settings",
        Some(json!({"meta": {"appName": "must not be saved"}}).to_string()),
        Some(superuser()),
    )
    .await;

    assert_eq!(status, StatusCode::IM_A_TEAPOT, "hook status must win");
    assert_eq!(
        String::from_utf8_lossy(&body),
        TEAPOT_BODY,
        "the default settings response must not be produced"
    );
    assert_eq!(
        app.settings().meta.app_name,
        app_name_before,
        "the update hook override must leave the in-memory settings untouched"
    );
    let loaded = Settings::load(app.db(), &app.config().settings_encryption())
        .await
        .expect("load settings");
    assert_eq!(
        loaded.expect("persisted settings").meta.app_name,
        app_name_before,
        "the update hook override must persist nothing"
    );
}

#[tokio::test]
async fn batch_hook_response_skips_every_sub_request() {
    let mut app = test_app("batch").await;
    base_collection(&app, "hook_override_batch", vec![Field::text("title")]).await;
    let mut settings = (*app.settings()).clone();
    settings.batch.enabled = true;
    settings.batch.max_requests = 10;
    app.save_settings(settings).await.expect("enable batch");

    app.hooks_mut().on_batch_request.bind(|event| {
        event.set_response(hook_response(StatusCode::IM_A_TEAPOT));
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/batch",
        Some(
            json!({
                "requests": [{
                    "method": "POST",
                    "url": "/api/collections/hook_override_batch/records",
                    "body": {"title": "must not run"},
                }]
            })
            .to_string(),
        ),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::IM_A_TEAPOT, "hook status must win");
    assert_eq!(
        String::from_utf8_lossy(&body),
        TEAPOT_BODY,
        "the default batch response must not be produced"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_override_batch").await;
    assert_eq!(
        count, 0,
        "no batch sub-request may run after a response override"
    );
}

/// `set_json` stores the same override the hand-built response path uses, so
/// the HTTP surface must be identical: the hook's status, content type and
/// serialized body win and the default create never writes a row.
#[tokio::test]
async fn record_create_request_set_json_returns_the_json_response() {
    let mut app = test_app("set-json").await;
    base_collection(&app, "hook_set_json", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event
            .set_json(StatusCode::IM_A_TEAPOT, json!({"error": "teapot"}))
            .expect("the teapot payload serializes");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_json/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::IM_A_TEAPOT, "set_json status must win");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("application/json"),
        "set_json must answer with PocketBase's JSON content type"
    );
    let payload: serde_json::Value = serde_json::from_slice(&body).expect("json body");
    assert_eq!(payload, json!({"error": "teapot"}));
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_json").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_json override"
    );
}

/// `set_text` pins PocketBase's `e.String` content type
/// (`tools/router/event.go:167`: `text/plain; charset=utf-8`).
#[tokio::test]
async fn record_create_request_set_text_returns_the_text_response() {
    let mut app = test_app("set-text").await;
    base_collection(&app, "hook_set_text", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event.set_text(StatusCode::PAYMENT_REQUIRED, "pay");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_text/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::PAYMENT_REQUIRED,
        "set_text status must win"
    );
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("text/plain; charset=utf-8"),
        "set_text must answer with PocketBase's text content type"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "pay",
        "the hook body must be the whole response"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_text").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_text override"
    );
}

/// PocketBase's `e.Written()` never cancels the default: a handler that writes
/// `set_json(200)` and then calls `e.Next()` still runs the create pipeline,
/// and Go's `net/http` keeps the first status line while appending the default
/// JSON after the hook body.
#[tokio::test]
async fn record_create_request_hook_then_next_appends_the_default_body() {
    let mut app = test_app("set-json-next").await;
    base_collection(&app, "hook_set_json_next", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event
            .set_json(StatusCode::OK, json!({"from": "hook"}))
            .expect("the hook payload serializes");
        Box::pin(async move { event.next().await })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_json_next/records",
        Some(json!({"title": "stored after next"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "the first status line (the hook's 200) wins"
    );
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("application/json"),
        "the first headers win"
    );
    let text = String::from_utf8_lossy(&body);
    let hook_json = r#"{"from":"hook"}"#;
    assert!(
        text.starts_with(hook_json),
        "the hook body comes first: {text}"
    );
    let created: serde_json::Value =
        serde_json::from_str(&text[hook_json.len()..]).expect("the default body follows the hook");
    assert_eq!(created["title"], "stored after next");
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_json_next").await;
    assert_eq!(
        count, 1,
        "next() must still run the default create pipeline"
    );
}

/// The hook's status wins over the default body's: `set_json(201)` followed by
/// the default `200 OK` answers `201` (Go's first `WriteHeader` rule) while the
/// default body is still appended.
#[tokio::test]
async fn record_create_request_hook_status_wins_over_the_default() {
    let mut app = test_app("set-json-201").await;
    base_collection(&app, "hook_set_json_201", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event
            .set_json(StatusCode::CREATED, json!({"from": "hook"}))
            .expect("the hook payload serializes");
        Box::pin(async move { event.next().await })
    });
    let app = Arc::new(app);

    let (status, _, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_json_201/records",
        Some(json!({"title": "stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::CREATED,
        "the default 200 must not replace the hook's 201"
    );
    let text = String::from_utf8_lossy(&body);
    let hook_json = r#"{"from":"hook"}"#;
    assert!(text.starts_with(hook_json), "{text}");
    assert!(
        text.len() > hook_json.len(),
        "the default body must be appended: {text}"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_set_json_201").await,
        1
    );
}

/// Go's `bodyAllowedForStatus` (`net/http/transfer.go:461`): a `204` first
/// response forbids a body, so the default create JSON that runs after
/// `next()` is dropped. The create pipeline itself still runs.
#[tokio::test]
async fn record_create_request_no_content_then_next_drops_the_default_body() {
    let mut app = test_app("no-content-next").await;
    base_collection(&app, "hook_no_content_next", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event.set_no_content(StatusCode::NO_CONTENT);
        Box::pin(async move { event.next().await })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_no_content_next/records",
        Some(json!({"title": "stored but not serialized"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "the first status line (the hook's 204) wins"
    );
    assert!(
        body.is_empty(),
        "a 204 response must not carry the default body: {body:?}"
    );
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH),
        None,
        "a body-less status must not advertise a Content-Length"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_no_content_next").await,
        1,
        "next() must still run the default create pipeline"
    );
}

/// `set_redirect` followed by `next()`: the `302` and its `Location` header
/// survive (first write) and the default create JSON is appended after the
/// (empty) redirect body, exactly what Go's `net/http` writes.
#[tokio::test]
async fn record_create_request_redirect_then_next_keeps_the_redirect_and_appends_the_body() {
    let mut app = test_app("redirect-next").await;
    base_collection(&app, "hook_redirect_next", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event
            .set_redirect(StatusCode::FOUND, "/elsewhere")
            .expect("302 is a redirect");
        Box::pin(async move { event.next().await })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_redirect_next/records",
        Some(json!({"title": "stored despite the redirect"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::FOUND, "the first status (302) wins");
    assert_eq!(header(&headers, header::LOCATION), Some("/elsewhere"));
    let created: serde_json::Value = serde_json::from_slice(&body)
        .expect("the default body is appended after the empty redirect");
    assert_eq!(created["title"], "stored despite the redirect");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM hook_redirect_next").await,
        1,
        "next() still runs the default create"
    );
}

/// A payload whose `Serialize` implementation always fails, used to pin
/// `set_json`'s error contract.
struct Unserializable;

impl serde::Serialize for Unserializable {
    fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("on purpose"))
    }
}

/// `set_json` serializes before storing anything: on failure the handler gets
/// the error and the default create still runs, instead of a silent override.
#[tokio::test]
async fn record_create_request_set_json_failure_falls_through_to_the_default() {
    let mut app = test_app("set-json-failure").await;
    base_collection(&app, "hook_set_json_failure", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        let error = event
            .set_json(StatusCode::OK, Unserializable)
            .expect_err("serialization must fail");
        assert!(
            error.to_string().contains("on purpose"),
            "the handler receives the serialization error: {error}"
        );
        // The write request hooks are chains: falling through to the default
        // create requires the explicit `e.Next()` (a handler that returns
        // without it answers the un-written empty 200 instead).
        Box::pin(async move { event.next().await })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_json_failure/records",
        Some(json!({"title": "stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "a failed set_json must leave the default response in charge"
    );
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("application/json"),
        "the default create response keeps PocketBase's JSON content type"
    );
    let created: serde_json::Value = serde_json::from_slice(&body).expect("json response");
    assert_eq!(created["title"], "stored");
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_json_failure").await;
    assert_eq!(
        count, 1,
        "a failed set_json must not short-circuit the default create"
    );
}

/// `set_html` pins PocketBase's `e.HTML` content type
/// (`tools/router/event.go:175`: `text/html; charset=utf-8`).
#[tokio::test]
async fn record_create_request_set_html_returns_the_html_response() {
    let mut app = test_app("set-html").await;
    base_collection(&app, "hook_set_html", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event.set_html(StatusCode::OK, "<h1>teapot</h1>");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_html/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "set_html status must win");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("text/html; charset=utf-8"),
        "set_html must answer with PocketBase's HTML content type"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "<h1>teapot</h1>",
        "set_html must write the given markup"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_html").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_html override"
    );
}

/// `set_xml` pins PocketBase's `e.XML` content type and XML declaration
/// (`tools/router/event.go:222`).
#[tokio::test]
async fn record_create_request_set_xml_returns_the_xml_response() {
    let mut app = test_app("set-xml").await;
    base_collection(&app, "hook_set_xml", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event
            .set_xml(StatusCode::OK, "response", &json!({"ok": true}))
            .expect("the payload serializes");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_xml/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "set_xml status must win");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("application/xml; charset=utf-8"),
        "set_xml must answer with PocketBase's XML content type"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<response><ok>true</ok></response>",
        "set_xml must prepend Go's xml.Header and render the payload"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_xml").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_xml override"
    );
}

/// `set_xml` matches Go's `xml.Marshal` bytes for a nested struct: the
/// `xml.Header` prologue, attributes from `@`-prefixed fields, an omitted
/// `None` field (Go's `omitempty`), repeated elements for a sequence and Go's
/// escaping inside text.
///
/// The expected string is the body Go 1.26's `xml.NewEncoder(...).Encode`
/// produces for an equivalent struct, with the root element renamed from the
/// type name (`Post`) to the explicit `post` argument — the one documented
/// difference.
#[tokio::test]
async fn record_create_request_set_xml_matches_go_golden_bytes() {
    #[derive(serde::Serialize)]
    struct Author {
        #[serde(rename = "@id")]
        id: u32,
        name: String,
    }

    #[derive(serde::Serialize)]
    struct Post {
        #[serde(rename = "@lang")]
        lang: String,
        title: String,
        author: Author,
        subtitle: Option<String>,
        tags: Vec<String>,
    }

    let mut app = test_app("set-xml-golden").await;
    base_collection(&app, "hook_set_xml_golden", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        let post = Post {
            lang: "en".to_owned(),
            title: "Hello & <world>".to_owned(),
            author: Author {
                id: 7,
                name: "Ada".to_owned(),
            },
            subtitle: None,
            tags: vec!["a".to_owned(), "b".to_owned()],
        };
        event
            .set_xml(StatusCode::OK, "post", &post)
            .expect("the payload serializes");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_xml_golden/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "set_xml status must win");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("application/xml; charset=utf-8"),
        "set_xml must answer with PocketBase's XML content type"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <post lang=\"en\">\
         <title>Hello &amp; &lt;world&gt;</title>\
         <author id=\"7\"><name>Ada</name></author>\
         <tags>a</tags><tags>b</tags>\
         </post>",
        "set_xml must encode like Go's xml.Marshal (root name passed explicitly)"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_xml_golden").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_xml override"
    );
}

/// `set_blob` pins PocketBase's `e.Blob` contract: caller status, caller
/// content type, raw bytes.
#[tokio::test]
async fn record_create_request_set_blob_returns_the_blob_response() {
    let mut app = test_app("set-blob").await;
    base_collection(&app, "hook_set_blob", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event.set_blob(
            StatusCode::CREATED,
            "image/png",
            vec![0x89, b'P', b'N', b'G'],
        );
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_blob/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "set_blob status must win");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("image/png"),
        "set_blob must use the caller's content type verbatim"
    );
    assert_eq!(&body[..], &[0x89, b'P', b'N', b'G'], "set_blob bytes");
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_blob").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_blob override"
    );
}

/// `set_stream` forwards a chunk stream unchanged, like `e.Stream`'s
/// `io.Copy`.
#[tokio::test]
async fn record_create_request_set_stream_forwards_a_chunk_stream() {
    let mut app = test_app("set-stream").await;
    base_collection(&app, "hook_set_stream", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        let chunks = futures_util::stream::iter([
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"data: one\n")),
            Ok(axum::body::Bytes::from_static(b"data: two\n")),
        ]);
        event.set_stream(StatusCode::OK, "text/event-stream", chunks);
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_stream/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "set_stream status must win");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("text/event-stream"),
        "set_stream must use the caller's content type verbatim"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "data: one\ndata: two\n",
        "every streamed chunk must reach the response body"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_stream").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_stream override"
    );
}

/// `set_file` serves a filesystem file like `e.FileFS`: the extension's
/// content type plus PocketBase's `Content-Disposition`.
#[tokio::test]
async fn record_create_request_set_file_returns_the_file_response() {
    let dir = unique_dir("set-file");
    std::fs::create_dir_all(&dir).expect("create file dir");
    let path = dir.join("hook-file.txt");
    std::fs::write(&path, "from disk").expect("write served file");

    let mut app = test_app("set-file").await;
    base_collection(&app, "hook_set_file", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(move |event| {
        event.set_file(&path).expect("the file is readable");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_file/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "set_file status must win");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("text/plain; charset=utf-8"),
        "set_file must guess the content type from the extension"
    );
    assert_eq!(
        header(&headers, header::CONTENT_DISPOSITION),
        Some("attachment; filename=\"hook-file.txt\""),
        "set_file must send PocketBase's Content-Disposition"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "from disk",
        "set_file must write the file bytes"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_file").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_file override"
    );
}

/// `set_file` answers a byte `Range` like Go's `http.ServeContent`
/// (`tools/router/event.go:281`): `206 Partial Content`, `Content-Range`,
/// `Accept-Ranges: bytes` and only the requested bytes.
#[tokio::test]
async fn record_create_request_set_file_serves_a_byte_range() {
    let dir = unique_dir("set-file-range");
    std::fs::create_dir_all(&dir).expect("create file dir");
    let path = dir.join("hook-range.txt");
    std::fs::write(&path, "0123456789").expect("write served file");

    let mut app = test_app("set-file-range").await;
    base_collection(&app, "hook_set_file_range", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(move |event| {
        event.set_file(&path).expect("the file is readable");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full_with_headers(
        &app,
        Method::POST,
        "/api/collections/hook_set_file_range/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
        &[("range", "bytes=2-5")],
    )
    .await;

    assert_eq!(
        status,
        StatusCode::PARTIAL_CONTENT,
        "a satisfiable Range must answer 206"
    );
    assert_eq!(
        header(&headers, header::CONTENT_RANGE),
        Some("bytes 2-5/10"),
        "a 206 must describe the served slice"
    );
    assert_eq!(
        header(&headers, header::ACCEPT_RANGES),
        Some("bytes"),
        "http.ServeContent advertises byte ranges"
    );
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH),
        Some("4"),
        "the length must be the range length, not the file size"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "2345",
        "only the requested bytes are sent"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_file_range").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_file override"
    );
}

/// `set_file` answers `If-Modified-Since` with `304 Not Modified` like
/// `http.ServeContent`, keeping `Last-Modified` and dropping the body and the
/// representation metadata.
#[tokio::test]
async fn record_create_request_set_file_answers_not_modified() {
    let dir = unique_dir("set-file-modified");
    std::fs::create_dir_all(&dir).expect("create file dir");
    let path = dir.join("hook-cached.txt");
    std::fs::write(&path, "cached bytes").expect("write served file");

    let mut app = test_app("set-file-modified").await;
    base_collection(&app, "hook_set_file_modified", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(move |event| {
        event.set_file(&path).expect("the file is readable");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);
    let uri = "/api/collections/hook_set_file_modified/records";
    let body = json!({"title": "must not be stored"}).to_string();

    let (status, headers, _) =
        send_full_with_headers(&app, Method::POST, uri, Some(body.clone()), None, &[]).await;
    assert_eq!(status, StatusCode::OK, "a plain GET serves the file");
    let last_modified = header(&headers, header::LAST_MODIFIED)
        .expect("http.ServeContent sends Last-Modified for a known mtime")
        .to_owned();

    let (status, headers, body) = send_full_with_headers(
        &app,
        Method::POST,
        uri,
        Some(body),
        None,
        &[("if-modified-since", last_modified.as_str())],
    )
    .await;

    assert_eq!(
        status,
        StatusCode::NOT_MODIFIED,
        "a fresh If-Modified-Since must answer 304"
    );
    assert!(body.is_empty(), "a 304 carries no representation bytes");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        None,
        "writeNotModified drops Content-Type"
    );
    assert_eq!(
        header(&headers, header::LAST_MODIFIED),
        Some(last_modified.as_str()),
        "Last-Modified stays on a 304"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_file_modified").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_file override"
    );
}

/// `set_file` falls back to a directory's `index.html`, like `e.FileFS`
/// (`tools/router/event.go:262-274`).
#[tokio::test]
async fn record_create_request_set_file_serves_the_directory_index() {
    let dir = unique_dir("set-file-index");
    std::fs::create_dir_all(&dir).expect("create site dir");
    let path = dir.clone();
    std::fs::write(dir.join("index.html"), "<h1>index</h1>").expect("write index");

    let mut app = test_app("set-file-index").await;
    base_collection(&app, "hook_set_file_index", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(move |event| {
        event
            .set_file(&path)
            .expect("the directory resolves to its index.html");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_file_index/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "the directory index is served");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("text/html; charset=utf-8"),
        "the index.html extension decides the content type"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "<h1>index</h1>",
        "the directory's index.html bytes are served"
    );
}

/// A missing file (or a directory without an `index.html`) stores
/// PocketBase's `ErrFileNotFound` answer (`tools/router/event.go:252,266`).
#[tokio::test]
async fn record_create_request_set_file_answers_404_for_a_missing_file() {
    let dir = unique_dir("set-file-missing");
    std::fs::create_dir_all(&dir).expect("create file dir");
    let path = dir.join("does-not-exist.txt");

    let mut app = test_app("set-file-missing").await;
    base_collection(&app, "hook_set_file_missing", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(move |event| {
        event
            .set_file(&path)
            .expect("a missing file answers 404 instead of an I/O error");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_file_missing/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "ErrFileNotFound must render as 404"
    );
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("application/json"),
        "ErrFileNotFound renders through the API error envelope"
    );
    let payload = String::from_utf8_lossy(&body);
    assert!(
        payload.contains("File not found."),
        "the 404 envelope carries PocketBase's message: {payload}"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_file_missing").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_file override"
    );
}

/// `set_file_with_status` is the documented Ferrobase extension over
/// PocketBase's `e.FileFS` (`tools/router/event.go:249`): the Go helper has no
/// status argument (a full representation is always `200`), so this test pins
/// the custom-status behavior on the full-representation outcome.
#[tokio::test]
async fn record_create_request_set_file_with_status_keeps_the_custom_status() {
    let dir = unique_dir("set-file-status");
    std::fs::create_dir_all(&dir).expect("create file dir");
    let path = dir.join("hook-created.txt");
    std::fs::write(&path, "created").expect("write served file");

    let mut app = test_app("set-file-status").await;
    base_collection(&app, "hook_set_file_status", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(move |event| {
        event
            .set_file_with_status(StatusCode::CREATED, &path)
            .expect("the file is readable");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_file_status/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::CREATED,
        "the Ferrobase extension keeps the caller's status"
    );
    assert_eq!(
        header(&headers, header::CONTENT_DISPOSITION),
        Some("attachment; filename=\"hook-created.txt\""),
        "the extension keeps the e.FileFS response headers"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "created",
        "the extension serves the file bytes"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_file_status").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_file_with_status override"
    );
}

/// An unknown extension is classified with Go's `http.DetectContentType`
/// (`net/http/sniff.go`), exactly like `http.ServeContent`'s fallback: the HTML
/// signature wins over the text heuristic.
#[tokio::test]
async fn record_create_request_set_file_sniffs_an_unknown_extension() {
    let dir = unique_dir("set-file-sniff");
    std::fs::create_dir_all(&dir).expect("create file dir");
    let path = dir.join("asset.hooksniff");
    std::fs::write(&path, "<!DOCTYPE HTML><h1>sniffed</h1>").expect("write served file");

    let mut app = test_app("set-file-sniff").await;
    base_collection(&app, "hook_set_file_sniff", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(move |event| {
        event.set_file(&path).expect("the file is readable");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_file_sniff/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("text/html; charset=utf-8"),
        "an unknown extension falls back to Go's DetectContentType table"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "<!DOCTYPE HTML><h1>sniffed</h1>",
        "the sniffed file's bytes are served"
    );
}

/// Binary bytes behind an unknown extension answer Go's
/// `application/octet-stream` fallback (the `textSig` heuristic rejects the
/// NUL control byte).
#[tokio::test]
async fn record_create_request_set_file_sniffs_binary_as_octet_stream() {
    let dir = unique_dir("set-file-sniff-binary");
    std::fs::create_dir_all(&dir).expect("create file dir");
    let path = dir.join("asset.hookbin");
    std::fs::write(&path, [0x00, 0x01, 0x02, 0x03]).expect("write served file");

    let mut app = test_app("set-file-sniff-binary").await;
    base_collection(
        &app,
        "hook_set_file_sniff_binary",
        vec![Field::text("title")],
    )
    .await;

    app.hooks_mut().on_record_create_request.bind(move |event| {
        event.set_file(&path).expect("the file is readable");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_file_sniff_binary/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("application/octet-stream"),
        "Go's DetectContentType answers octet-stream for binary bytes"
    );
    assert_eq!(&body[..], &[0x00, 0x01, 0x02, 0x03]);
}

/// `set_stream` copies an `AsyncRead` into the response, like `e.Stream`'s
/// `io.Copy` (`tools/router/event.go:233`).
#[tokio::test]
async fn record_create_request_set_stream_reads_an_async_read() {
    let mut app = test_app("set-stream-reader").await;
    base_collection(&app, "hook_set_stream_reader", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        // `&[u8]` is tokio's in-memory `AsyncRead`, the `strings.Reader`
        // equivalent Go handlers pass to `e.Stream`.
        event.set_stream(
            StatusCode::OK,
            "text/plain",
            ReaderBody::new(&b"hello from a reader"[..]),
        );
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_stream_reader/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "set_stream status must win");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        Some("text/plain"),
        "set_stream must use the caller's content type verbatim"
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        "hello from a reader",
        "the reader's bytes must reach the response body"
    );
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_stream_reader").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_stream override"
    );
}

/// `set_no_content` writes the status line only, like `e.NoContent`.
#[tokio::test]
async fn record_create_request_set_no_content_returns_an_empty_response() {
    let mut app = test_app("set-no-content").await;
    base_collection(&app, "hook_set_no_content", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event.set_no_content(StatusCode::NO_CONTENT);
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_no_content/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "set_no_content status must win"
    );
    assert_eq!(
        header(&headers, header::CONTENT_TYPE),
        None,
        "e.NoContent writes no Content-Type"
    );
    assert!(body.is_empty(), "e.NoContent writes no body");
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_no_content").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_no_content override"
    );
}

/// `set_redirect` writes the status and `Location`, like `e.Redirect`.
#[tokio::test]
async fn record_create_request_set_redirect_returns_the_redirect_response() {
    let mut app = test_app("set-redirect").await;
    base_collection(&app, "hook_set_redirect", vec![Field::text("title")]).await;

    app.hooks_mut().on_record_create_request.bind(|event| {
        event
            .set_redirect(StatusCode::FOUND, "/login")
            .expect("302 is a redirect");
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, headers, body) = send_full(
        &app,
        Method::POST,
        "/api/collections/hook_set_redirect/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::FOUND, "set_redirect status must win");
    assert_eq!(
        header(&headers, header::LOCATION),
        Some("/login"),
        "e.Redirect sets the Location header"
    );
    assert!(body.is_empty(), "e.Redirect writes no body");
    let count = db_count(&app, "SELECT COUNT(*) FROM hook_set_redirect").await;
    assert_eq!(
        count, 0,
        "the default create pipeline must not run after a set_redirect override"
    );
}

// ---------------------------------------------------------------------------
// `e.Written()` readable: a handler reads back the response it already wrote
// ---------------------------------------------------------------------------

/// PocketBase's `e.Written()` / `e.Status()`: after the writer runs, the same
/// handler can read the response back — and reading does not consume it, so the
/// client still receives exactly that answer. PocketBase only *reports* the
/// fact; the read-only content is the Ferrobase extension this ticket adds.
#[tokio::test]
async fn record_create_request_hook_reads_back_the_written_response() {
    let mut app = test_app("read-back").await;
    base_collection(&app, "hook_read_back", vec![Field::text("title")]).await;

    let seen: Arc<Mutex<Option<ReadBack>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&seen);
    app.hooks_mut().on_record_create_request.bind(move |event| {
        event.set_text(StatusCode::IM_A_TEAPOT, TEAPOT_BODY);

        let written = event.written();
        let response = event.response().expect("the response was just written");
        let status = response.status();
        let content_type = response
            .headers()
            .and_then(|headers| headers.get(header::CONTENT_TYPE).cloned())
            .and_then(|value| value.to_str().ok().map(str::to_owned));
        let body = response.body_bytes();
        *captured.lock().unwrap() = Some((written, status, content_type, body));
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_read_back/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::IM_A_TEAPOT,
        "reading the response must not consume it: the written answer still wins"
    );
    assert_eq!(String::from_utf8_lossy(&body), TEAPOT_BODY);

    let (written, status, content_type, stored_body) = seen
        .lock()
        .unwrap()
        .clone()
        .expect("the create-request hook ran");
    assert!(
        written,
        "e.Written() must report the response set_text wrote"
    );
    assert_eq!(status, Some(StatusCode::IM_A_TEAPOT));
    assert_eq!(
        content_type.as_deref(),
        Some("text/plain; charset=utf-8"),
        "e.String's content type is readable from the slot"
    );
    assert_eq!(
        stored_body.as_deref(),
        Some(TEAPOT_BODY.as_bytes()),
        "the buffered body is readable from the slot"
    );

    let count = db_count(&app, "SELECT COUNT(*) FROM hook_read_back").await;
    assert_eq!(count, 0, "the default create pipeline must still not run");
}

/// `e.Written()` across handlers: a later handler sees what an earlier one
/// wrote (`tools/router/event.go:51`), and the earlier answer is what the
/// client receives.
#[tokio::test]
async fn a_later_handler_reads_the_response_an_earlier_one_wrote() {
    let mut app = test_app("read-after-write").await;
    base_collection(&app, "hook_read_after_write", vec![Field::text("title")]).await;

    // The writer continues the chain with `e.Next()`, so the observer runs.
    app.hooks_mut().on_record_create_request.bind(|event| {
        event.set_text(StatusCode::IM_A_TEAPOT, TEAPOT_BODY);
        Box::pin(async move { event.next().await })
    });

    let seen: Arc<Mutex<Option<Observation>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&seen);
    app.hooks_mut().on_record_create_request.bind(move |event| {
        let written = event.written();
        let status = event.response().and_then(|response| response.status());
        *captured.lock().unwrap() = Some((written, status));
        // Returning without `e.Next()` stops the chain before the default; the
        // first handler's response still wins.
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_read_after_write/records",
        Some(json!({"title": "must not be stored"}).to_string()),
        None,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::IM_A_TEAPOT,
        "the first handler's stored response must survive the chain"
    );
    assert_eq!(String::from_utf8_lossy(&body), TEAPOT_BODY);
    assert_eq!(
        *seen.lock().unwrap(),
        Some((true, Some(StatusCode::IM_A_TEAPOT))),
        "the later handler must see the earlier handler's written response"
    );

    let count = db_count(&app, "SELECT COUNT(*) FROM hook_read_after_write").await;
    assert_eq!(count, 0, "the default create pipeline must not run");
}
