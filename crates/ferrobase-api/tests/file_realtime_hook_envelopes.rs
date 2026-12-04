//! Hook-abort error envelopes for the file and realtime endpoints.
//!
//! PocketBase returns the raw `OnFileDownloadRequest` / `OnRealtimeConnectRequest`
//! handler error (`apis/file.go:207`, `apis/realtime.go:84`); Go's router wraps a
//! non-`*ApiError` error in `NewBadRequestError("", err)`, which renders the
//! generic `400` (`Something went wrong while processing your request.`) with an
//! empty `data` object. These tests pin that envelope end to end through the real
//! router, so a hook abort can never regress into the `500` used for internal
//! failures.

mod common;

use common::{boot_app_at, unique_dir};

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::hook_response::{HookResponseRead, ReaderBody};
use ferrobase_api::{HookResponseExt, router};
use ferrobase_core::app::FilesystemKind;
use ferrobase_core::events::ResponseSlot;
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{App, ChainEvent, Config, Error};
use ferrobase_files::{SaveOptions, Storage, Upload, file_key};
use ferrobase_schema::quote_identifier;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const GENERIC_HOOK_MESSAGE: &str = "Something went wrong while processing your request.";
const RECORD_ID: &str = "rec_file_hook_0001";

/// Boots a real app, lets `setup` bind hooks, then builds the router.
async fn test_app<F>(label: &str, setup: F) -> (Arc<App>, PathBuf)
where
    F: FnOnce(&mut App),
{
    let data_dir = unique_dir(label);
    let mut app = boot_app_at(data_dir.clone()).await;
    setup(&mut app);
    (Arc::new(app), data_dir)
}

/// Stores one file for `RECORD_ID` and inserts the row that points at it.
async fn seed_file(app: &App, data_dir: &PathBuf) -> (String, String) {
    let mut collection = ferrobase_schema::Collection::new_base("docs_hook");
    let mut field = ferrobase_schema::Field::file("doc", 0);
    field = field.with_option("maxSelect", json!(1));
    collection.add_field(field);
    // An empty rule is public; `null` would make the file superuser-only.
    collection.view_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");
    let collection = app.collection("docs_hook").expect("persisted collection");

    let storage = Storage::local(data_dir).expect("storage");
    let stored = storage
        .save(
            &collection.id,
            RECORD_ID,
            Upload::new(b"hook envelope body".to_vec(), "note.txt"),
            &SaveOptions::unlimited(),
        )
        .expect("save file");

    let table = quote_identifier(&collection.name);
    let sql = format!("INSERT INTO {table} (`id`, `doc`) VALUES (?1, ?2)");
    let filename = stored.name.clone();
    app.db()
        .with_write(move |conn| conn.execute(&sql, rusqlite::params![RECORD_ID, filename]))
        .await
        .expect("insert record");

    (collection.name.clone(), stored.name)
}

async fn get(router: &Router, uri: &str) -> axum::response::Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("request")
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn assert_generic_400(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["status"], 400, "{body}");
    assert_eq!(body["message"], GENERIC_HOOK_MESSAGE, "{body}");
    assert_eq!(body["data"], json!({}), "{body}");
}

/// `OnFileDownloadRequest` abort → generic `400` (not the internal `500`).
#[tokio::test]
async fn file_download_hook_error_returns_a_generic_400() {
    let (app, data_dir) = test_app("download", |app| {
        app.hooks_mut()
            .on_file_download
            .bind(|_| Box::pin(async { Err(hook_error("download blocked")) }));
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let status = response.status();
    let body = body_json(response).await;
    assert_generic_400(status, &body);
}

/// `OnRealtimeConnectRequest` abort → generic `400`, and nothing is registered.
#[tokio::test]
async fn realtime_connect_hook_error_returns_a_generic_400() {
    let (app, _data_dir) = test_app("realtime", |app| {
        app.hooks_mut()
            .on_realtime_connect
            .bind(|_| Box::pin(async { Err(hook_error("connect blocked")) }));
    })
    .await;

    let response = get(&router(Arc::clone(&app)), "/api/realtime").await;
    let status = response.status();
    let body = body_json(response).await;
    assert_generic_400(status, &body);
    // The connect hook fires before the broker registers the client.
    assert_eq!(app.realtime_broker().total_clients(), 0);
}

/// A typed `Error::Api` from the download hook keeps its status/message/data.
#[tokio::test]
async fn file_download_hook_typed_error_is_verbatim() {
    let (app, data_dir) = test_app("download-typed", |app| {
        app.hooks_mut()
            .on_file_download
            .bind(|_| Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "file"}))) }));
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["status"], 403);
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "file"}));
}

/// A typed `Error::Api` from the realtime connect hook keeps its envelope.
#[tokio::test]
async fn realtime_connect_hook_typed_error_is_verbatim() {
    let (app, _data_dir) = test_app("realtime-typed", |app| {
        app.hooks_mut().on_realtime_connect.bind(|_| {
            Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "realtime"}))) })
        });
    })
    .await;

    let response = get(&router(Arc::clone(&app)), "/api/realtime").await;
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["status"], 403);
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "realtime"}));
    assert_eq!(app.realtime_broker().total_clients(), 0);
}

/// `OnFileDownloadRequest` is a chain: `next()` runs the response action
/// (`fsys.Serve`), so the bytes are streamed.
#[tokio::test]
async fn file_download_hook_next_serves_the_bytes() {
    let (app, data_dir) = test_app("download-chain", |app| {
        app.hooks_mut()
            .on_file_download
            .bind(|event| Box::pin(async move { event.next().await }));
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/plain; charset=utf-8"),
        "the default response action runs after next()"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"hook envelope body");
}

/// `OnFileDownloadRequest` is a chain: a handler that returns without `next()`
/// skips the response action and answers PocketBase's empty `200 OK`.
#[tokio::test]
async fn file_download_hook_without_next_serves_nothing() {
    let (app, data_dir) = test_app("download-skip", |app| {
        app.hooks_mut()
            .on_file_download
            .bind(|_| Box::pin(async { Ok(()) }));
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(bytes.is_empty(), "no next() must not serve the file bytes");
}

/// `OnRealtimeConnectRequest` is a chain: `next()` registers the client and
/// starts the SSE stream.
#[tokio::test]
async fn realtime_connect_hook_next_registers_the_client() {
    let (app, _data_dir) = test_app("realtime-chain", |app| {
        app.hooks_mut()
            .on_realtime_connect
            .bind(|event| Box::pin(async move { event.next().await }));
    })
    .await;

    let response = get(&router(Arc::clone(&app)), "/api/realtime").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream"),
        "the default connect action runs after next()"
    );
    assert_eq!(
        app.realtime_broker().total_clients(),
        1,
        "next() must register the client"
    );
}

// ---------------------------------------------------------------------------
// `e.Request` + `e.Written()` for the file and realtime events
// ---------------------------------------------------------------------------

/// Sends one GET with extra headers.
async fn get_with_headers(
    router: &Router,
    uri: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    let mut builder = Request::builder().method(Method::GET).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("build request"))
        .await
        .expect("request")
}

/// Sends one JSON POST with extra headers.
async fn post_json(
    router: &Router,
    uri: &str,
    body: Value,
    headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = router
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.to_string()))
                .expect("build request"),
        )
        .await
        .expect("request");
    let status = response.status();
    (status, body_json(response).await)
}

/// Seeds one superuser row so `POST /api/files/token` passes `RequireAuth`.
async fn seed_superuser(app: &App) {
    app.db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES ('su_file_hook', '', 'su_file_hook_key', 'su-file-hook@test.local', 0, 1,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("insert superuser");
}

/// Signs the seeded superuser's bearer token.
fn superuser_token(app: &App) -> String {
    let collection = app
        .collection("_superusers")
        .expect("superusers collection");
    let secret = collection
        .options
        .as_auth()
        .expect("auth options")
        .auth_token
        .secret
        .clone();
    ferrobase_auth::jwt::sign_for(
        ferrobase_auth::jwt::auth_claims("su_file_hook", collection.id.clone()),
        &format!("su_file_hook_key{secret}"),
        std::time::Duration::from_secs(3_600),
        ferrobase_auth::now_unix(),
    )
    .expect("sign superuser token")
}

/// Extracts the `clientId` from the `PB_CONNECT` SSE frame.
fn client_id_from_frame(data: &[u8]) -> String {
    let text = std::str::from_utf8(data).expect("SSE frame is UTF-8");
    let marker = "\"clientId\":\"";
    let start = text.find(marker).expect("PB_CONNECT carries a clientId") + marker.len();
    let rest = &text[start..];
    let end = rest.find('"').expect("clientId is a JSON string");
    rest[..end].to_owned()
}

/// `e.Request` data captured by the file-token hook: method, path, header.
type TokenRequestSeen = (String, String, Option<String>);
/// `e.Request` data captured by the frame/subscribe hooks: path, header.
type FrameRequestSeen = (String, Option<String>);

/// `OnFileTokenRequest` embeds `*RequestEvent`: the handler reads the live
/// request snapshot and a response it writes keeps its status/headers, while
/// `next()` still runs the default token body — Go's `net/http` appends the
/// token JSON after the hook body (`apis/file.go:78` always triggers the
/// one-off default).
#[tokio::test]
async fn file_token_hook_sees_the_request_and_answers_it() {
    let seen: Arc<Mutex<Option<TokenRequestSeen>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    let (app, _data_dir) = test_app("token-request", move |app| {
        app.hooks_mut().on_file_token.bind(move |event| {
            let request = event.request().expect("token event carries the request");
            *sink.lock().unwrap() = Some((
                request.method().to_owned(),
                request.path().to_owned(),
                request.header("x-hook-token").map(str::to_owned),
            ));
            event
                .set_json(StatusCode::OK, json!({"from": "token-hook"}))
                .expect("the hook payload serializes");
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    seed_superuser(&app).await;
    let token = superuser_token(&app);

    let response = router(Arc::clone(&app))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/files/token")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header("x-hook-token", "token-hook")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "the hook's content type wins (first write)"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    let hook_json = r#"{"from":"token-hook"}"#;
    assert!(
        text.starts_with(hook_json),
        "the hook body comes first: {text}"
    );
    let token_json: Value =
        serde_json::from_str(&text[hook_json.len()..]).expect("the default token body is appended");
    assert!(
        token_json["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "next() still runs the default token body: {text}"
    );

    let captured = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(captured.0, "POST");
    assert_eq!(captured.1, "/api/files/token");
    assert_eq!(captured.2.as_deref(), Some("token-hook"));
}

/// `OnFileDownloadRequest` embeds `*RequestEvent`: the handler reads the live
/// request snapshot and a response it writes skips the default `fsys.Serve`
/// bytes.
///
/// Ferrobase extension: `apis/file.go:207` never checks `e.Written()`, so
/// PocketBase would still run the default and append its body.
#[tokio::test]
async fn file_download_hook_sees_the_request_and_answers_it() {
    let (app, data_dir) = test_app("download-request", |app| {
        app.hooks_mut().on_file_download.bind(|event| {
            let request = event.request().expect("download event carries the request");
            let seen = json!({
                "method": request.method(),
                "path": request.path(),
                "query": request.query("token"),
                "header": request.header("x-hook-token"),
            });
            event
                .set_json(StatusCode::OK, seen)
                .expect("the hook payload serializes");
            Box::pin(async { Ok(()) })
        });
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    let response = get_with_headers(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}?token=abc"),
        &[("x-hook-token", "download-hook")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["method"], "GET");
    assert_eq!(
        body["path"],
        format!("/api/files/{collection}/{RECORD_ID}/{filename}")
    );
    assert_eq!(body["query"], "abc");
    assert_eq!(body["header"], "download-hook");
}

/// `OnRealtimeConnectRequest` embeds `*RequestEvent`: the handler reads the
/// live request; a response it writes keeps its status/headers and `next()`
/// still registers the client and appends the SSE stream after the hook body
/// (`apis/realtime.go:84` always triggers the one-off default, Go's `net/http`
/// appends the later writes).
#[tokio::test]
async fn realtime_connect_hook_sees_the_request_and_answers_it() {
    let (app, _data_dir) = test_app("realtime-request", |app| {
        app.hooks_mut().on_realtime_connect.bind(|event| {
            let request = event.request().expect("connect event carries the request");
            let seen = json!({
                "path": request.path(),
                "query": request.query("perPage"),
                "header": request.header("x-hook-token"),
            });
            event
                .set_json(StatusCode::IM_A_TEAPOT, seen)
                .expect("the hook payload serializes");
            Box::pin(async move { event.next().await })
        });
    })
    .await;

    let response = get_with_headers(
        &router(Arc::clone(&app)),
        "/api/realtime?perPage=7",
        &[("x-hook-token", "connect-hook")],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::IM_A_TEAPOT,
        "the first status line (the hook's 418) wins"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "the hook's content type wins (first write)"
    );
    assert_eq!(
        app.realtime_broker().total_clients(),
        1,
        "next() must still register the client"
    );

    let mut body = response.into_body();
    let first = body
        .frame()
        .await
        .expect("hook body frame")
        .expect("hook body frame");
    let hook_body: Value = serde_json::from_slice(&first.into_data().expect("hook body data"))
        .expect("the hook body is valid JSON");
    assert_eq!(hook_body["path"], "/api/realtime");
    assert_eq!(hook_body["query"], "7");
    assert_eq!(hook_body["header"], "connect-hook");

    // The default SSE stream follows the hook bytes.
    assert!(
        next_sse_frame(&mut body).await.contains("PB_CONNECT"),
        "next() must append the default SSE stream"
    );
    drop(body);
    assert_eq!(
        app.realtime_broker().total_clients(),
        0,
        "dropping the SSE body unregisters the client"
    );
}

/// `OnRealtimeMessageSend` embeds the connect event's `*RequestEvent`
/// (`apis/realtime.go:101-102`), so the `PB_CONNECT` frame handler sees the
/// originating request snapshot.
#[tokio::test]
async fn realtime_message_hook_inherits_the_connect_request() {
    let seen: Arc<Mutex<Option<FrameRequestSeen>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    let (app, _data_dir) = test_app("realtime-message-request", move |app| {
        app.hooks_mut().on_realtime_message.bind(move |event| {
            if event.name == "PB_CONNECT" {
                let request = event.request().expect("message event carries the request");
                *sink.lock().unwrap() = Some((
                    request.path().to_owned(),
                    request.header("x-hook-token").map(str::to_owned),
                ));
            }
            // Writing the frame is the message chain's default.
            Box::pin(async move { event.next().await })
        });
    })
    .await;

    let response = get_with_headers(
        &router(Arc::clone(&app)),
        "/api/realtime",
        &[("x-hook-token", "frame-hook")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let frame = body
        .frame()
        .await
        .expect("first SSE frame")
        .expect("SSE frame");
    let data = frame.into_data().expect("SSE data frame");
    assert!(
        String::from_utf8_lossy(&data).contains("PB_CONNECT"),
        "the message hook runs for the connect frame"
    );

    let captured = seen.lock().unwrap().clone().expect("message hook fired");
    assert_eq!(captured.0, "/api/realtime");
    assert_eq!(captured.1.as_deref(), Some("frame-hook"));
}

/// `OnRealtimeSubscribeRequest` embeds `*RequestEvent`: the handler reads the
/// live subscribe request and a response it writes wins over the default
/// `204 No Content` (or the stopped chain's `200`).
///
/// Ferrobase extension: `apis/realtime.go:222` never checks `e.Written()`;
/// PocketBase would apply the list and append its `204` after the hook body.
#[tokio::test]
async fn realtime_subscribe_hook_sees_the_request_and_answers_it() {
    let seen: Arc<Mutex<Option<FrameRequestSeen>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    let (app, _data_dir) = test_app("realtime-subscribe-request", move |app| {
        app.hooks_mut().on_realtime_subscribe.bind(move |event| {
            let request = event
                .request()
                .expect("subscribe event carries the request");
            *sink.lock().unwrap() = Some((
                request.path().to_owned(),
                request.header("x-hook-token").map(str::to_owned),
            ));
            event
                .set_json(StatusCode::OK, json!({"from": "subscribe-hook"}))
                .expect("the hook payload serializes");
            Box::pin(async { Ok(()) })
        });
    })
    .await;
    let router = router(Arc::clone(&app));

    // Open one client and read its `PB_CONNECT` frame for the client id. The
    // body must stay alive until the subscribe request runs: dropping it
    // unregisters the client.
    let response = get_with_headers(&router, "/api/realtime", &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let frame = body
        .frame()
        .await
        .expect("first SSE frame")
        .expect("SSE frame");
    let client_id = client_id_from_frame(&frame.into_data().expect("SSE data frame"));

    let (status, payload) = post_json(
        &router,
        "/api/realtime",
        json!({"clientId": client_id, "subscriptions": []}),
        &[("x-hook-token", "subscribe-hook")],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {payload}");
    assert_eq!(payload, json!({"from": "subscribe-hook"}));

    let captured = seen.lock().unwrap().clone().expect("subscribe hook fired");
    assert_eq!(captured.0, "/api/realtime");
    assert_eq!(captured.1.as_deref(), Some("subscribe-hook"));
}

// ---------------------------------------------------------------------------
// `e.Written()` under an error: a stored response wins over the handler error
// ---------------------------------------------------------------------------

/// A JSON response built by hand — the shape a handler stores through the file
/// and realtime events' inherent `set_response` (PocketBase's `e.JSON`).
fn hook_json_response(status: StatusCode, body: Value) -> axum::response::Response {
    axum::response::Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("hook response")
}

/// `OnFileDownloadRequest` that writes a response and then returns an error:
/// the stored response is returned and the error is ignored.
///
/// PocketBase's `ErrorHandler` returns early on `Written()`
/// (`tools/router/router.go:166`): the handler already answered the request, so
/// the returned error must not rewrite that answer into the generic `400`. The
/// inherent `event.set_response` writer is exercised here too.
#[tokio::test]
async fn file_download_hook_response_wins_over_the_returned_error() {
    let (app, data_dir) = test_app("download-error-response", |app| {
        app.hooks_mut().on_file_download.bind(|event| {
            event.set_response(hook_json_response(
                StatusCode::OK,
                json!({"from": "download-hook"}),
            ));
            Box::pin(async { Err(hook_error("blocked after writing")) })
        });
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the stored response status must survive the handler error"
    );
    assert_eq!(
        body_json(response).await,
        json!({"from": "download-hook"}),
        "the stored body wins; the default fsys.Serve bytes must not be appended"
    );
}

/// `OnFileTokenRequest` that writes a response and then returns an error keeps
/// the stored response instead of the generic `400`.
#[tokio::test]
async fn file_token_hook_response_wins_over_the_returned_error() {
    let (app, _data_dir) = test_app("token-error-response", |app| {
        app.hooks_mut().on_file_token.bind(|event| {
            event
                .set_json(StatusCode::OK, json!({"from": "token-hook"}))
                .expect("the hook payload serializes");
            Box::pin(async { Err(hook_error("blocked after writing")) })
        });
    })
    .await;
    seed_superuser(&app).await;
    let token = superuser_token(&app);

    let response = router(Arc::clone(&app))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/files/token")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({"from": "token-hook"}),
        "the stored body replaces the default token JSON despite the error"
    );
}

/// `OnFileTokenRequest` with `set_json` reads its own answer back through
/// `e.Written()` and the read-only accessors; the endpoint still returns it.
#[tokio::test]
async fn file_token_hook_reads_back_the_written_response() {
    let (app, _data_dir) = test_app("token-read-back", |app| {
        app.hooks_mut().on_file_token.bind(|event| {
            event
                .set_json(StatusCode::OK, json!({"from": "token-hook"}))
                .expect("the hook payload serializes");
            assert!(event.written(), "e.Written() must be true after set_json");
            let response = event.response().expect("the response was just written");
            assert_eq!(response.status(), Some(StatusCode::OK));
            assert_eq!(
                response.body_bytes().as_deref(),
                Some(&br#"{"from":"token-hook"}"#[..]),
                "set_json keeps its buffered body readable"
            );
            Box::pin(async { Ok(()) })
        });
    })
    .await;
    seed_superuser(&app).await;
    let token = superuser_token(&app);

    let response = router(Arc::clone(&app))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/files/token")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, json!({"from": "token-hook"}));
}

/// `OnRealtimeConnectRequest` that writes a response and then returns an error
/// keeps the stored response (status included) and registers no client.
#[tokio::test]
async fn realtime_connect_hook_response_wins_over_the_returned_error() {
    let (app, _data_dir) = test_app("realtime-error-response", |app| {
        app.hooks_mut().on_realtime_connect.bind(|event| {
            event.set_response(hook_json_response(
                StatusCode::IM_A_TEAPOT,
                json!({"from": "connect-hook"}),
            ));
            Box::pin(async { Err(hook_error("blocked after writing")) })
        });
    })
    .await;

    let response = get(&router(Arc::clone(&app)), "/api/realtime").await;
    assert_eq!(
        response.status(),
        StatusCode::IM_A_TEAPOT,
        "the stored response status must survive the handler error"
    );
    assert_eq!(body_json(response).await, json!({"from": "connect-hook"}));
    assert_eq!(
        app.realtime_broker().total_clients(),
        0,
        "the error still aborts before registration"
    );
}

/// `OnRealtimeSubscribeRequest` that writes a response and then returns an
/// error keeps the stored response and leaves the subscriptions untouched.
#[tokio::test]
async fn realtime_subscribe_hook_response_wins_over_the_returned_error() {
    let (app, _data_dir) = test_app("subscribe-error-response", |app| {
        app.hooks_mut().on_realtime_subscribe.bind(|event| {
            event
                .set_json(StatusCode::OK, json!({"from": "subscribe-hook"}))
                .expect("the hook payload serializes");
            Box::pin(async { Err(hook_error("blocked after writing")) })
        });
    })
    .await;
    let router = router(Arc::clone(&app));
    let (_body, client_id) = open_sse(&router).await;

    let (status, payload) = post_json(
        &router,
        "/api/realtime",
        json!({"clientId": client_id, "subscriptions": ["users/rec1"]}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {payload}");
    assert_eq!(payload, json!({"from": "subscribe-hook"}));

    let client = app
        .realtime_broker()
        .client_by_id(&client_id)
        .expect("registered client");
    assert!(
        !client.has_subscription("users/rec1"),
        "the error aborts before the default list apply"
    );
}

// ---------------------------------------------------------------------------
// `e.Written()` with `e.Next()`: Go's `net/http` appends the default body
// ---------------------------------------------------------------------------

/// A download handler that writes a response **and** calls `next()`: the hook's
/// `200`/content-type win and the default `fsys.Serve` bytes are appended after
/// the hook body, exactly what Go's `net/http` writes (`apis/file.go:207` always
/// runs the one-off default).
#[tokio::test]
async fn file_download_hook_response_with_next_appends_the_file_bytes() {
    let (app, data_dir) = test_app("download-response-next", |app| {
        app.hooks_mut().on_file_download.bind(|event| {
            event
                .set_json(StatusCode::OK, json!({"from": "download-next"}))
                .expect("the hook payload serializes");
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "the hook's content type wins (first write)"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    let hook_json = r#"{"from":"download-next"}"#;
    assert!(
        text.starts_with(hook_json),
        "the hook body comes first: {text}"
    );
    assert_eq!(
        &text[hook_json.len()..],
        "hook envelope body",
        "next() must append the default file bytes after the hook body"
    );
}

/// A subscribe handler that writes a response **and** calls `next()`: the
/// hook's `200`/JSON win (first write) while the default still applies the
/// (hook-mutated) list. The default's `204` has no body, so the merge appends
/// nothing — Go's `net/http` answer.
#[tokio::test]
async fn realtime_subscribe_hook_response_with_next_keeps_the_response() {
    let (app, _data_dir) = test_app("subscribe-response-next", |app| {
        app.hooks_mut().on_realtime_subscribe.bind(|event| {
            event
                .set_json(StatusCode::OK, json!({"from": "subscribe-next"}))
                .expect("the hook payload serializes");
            event.subscriptions = vec!["hooked/one".to_owned()];
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let router = router(Arc::clone(&app));
    let (_body, client_id) = open_sse(&router).await;

    let (status, payload) = post_subscribe(&router, &client_id, &["users/rec1"]).await;
    assert_eq!(status, StatusCode::OK, "response: {payload}");
    assert_eq!(
        payload,
        json!({"from": "subscribe-next"}),
        "the hook's first status/body win over the default 204 (which appends no bytes)"
    );

    let client = app
        .realtime_broker()
        .client_by_id(&client_id)
        .expect("registered client");
    assert_eq!(
        sorted_subscriptions(&client),
        vec!["hooked/one".to_owned()],
        "next() still runs the default that applies the hook-mutated list"
    );
}

/// A **streamed** hook response (`set_stream`) cannot be concatenated with the
/// default file bytes: the first response is kept whole and the default body is
/// dropped — the documented degradation for streamed writers.
#[tokio::test]
async fn file_download_hook_stream_with_next_keeps_the_stream_only() {
    let (app, data_dir) = test_app("download-stream-next", |app| {
        app.hooks_mut().on_file_download.bind(|event| {
            event.set_stream(
                StatusCode::OK,
                "application/json",
                ReaderBody::new(&br#"{"from":"stream-hook"}"#[..]),
            );
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        &bytes[..],
        br#"{"from":"stream-hook"}"#,
        "a streamed first response is kept and the default file bytes are dropped"
    );
}

// ---------------------------------------------------------------------------
// `e.Written()` + `e.Next()` + a later error: the default bytes stay
// ---------------------------------------------------------------------------

/// A download handler that writes, calls `next()` and **then** returns an
/// error: Go already ran the default `fsys.Serve` and wrote its bytes before
/// the handler error surfaced (`apis/file.go:207`), and `net/http` cannot
/// recall a body once written. The error must therefore not discard the file
/// bytes: the answer is the hook response plus the merged default body.
#[tokio::test]
async fn file_download_hook_response_with_next_then_error_keeps_the_file_bytes() {
    let (app, data_dir) = test_app("download-next-error", |app| {
        app.hooks_mut().on_file_download.bind(|event| {
            event
                .set_json(StatusCode::OK, json!({"from": "download-next-error"}))
                .expect("the hook payload serializes");
            Box::pin(async move {
                event.next().await?;
                Err(hook_error("failed after writing"))
            })
        });
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a written response beats the handler error"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "the hook's content type wins (first write)"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    let hook_json = r#"{"from":"download-next-error"}"#;
    assert!(
        text.starts_with(hook_json),
        "the hook body comes first: {text}"
    );
    assert_eq!(
        &text[hook_json.len()..],
        "hook envelope body",
        "the default file bytes that next() already wrote must not be dropped: {text}"
    );
}

/// The same rule for `POST /api/files/token`: a handler that writes, calls
/// `next()` and only then returns an error keeps the default token JSON that
/// `apis/file.go:78` already produced.
#[tokio::test]
async fn file_token_hook_response_with_next_then_error_keeps_the_token_body() {
    let (app, _data_dir) = test_app("token-next-error", |app| {
        app.hooks_mut().on_file_token.bind(|event| {
            event
                .set_json(StatusCode::OK, json!({"from": "token-next-error"}))
                .expect("the hook payload serializes");
            Box::pin(async move {
                event.next().await?;
                Err(hook_error("failed after writing"))
            })
        });
    })
    .await;
    seed_superuser(&app).await;
    let token = superuser_token(&app);

    let response = router(Arc::clone(&app))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/files/token")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("request");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the hook's written response beats the handler error"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "the hook's content type wins (first write)"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    let hook_json = r#"{"from":"token-next-error"}"#;
    assert!(
        text.starts_with(hook_json),
        "the hook body comes first: {text}"
    );
    let token_json: Value = serde_json::from_str(&text[hook_json.len()..])
        .expect("the default token body next() already wrote is appended");
    assert!(
        token_json["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "the default token body must not be dropped: {text}"
    );
}

/// A download handler that writes and calls `next()` while the stored file
/// cannot be served: the default answers its own `404` body after the hook's
/// bytes (`fsys.Serve` failing in `apis/file.go:207`). The merged response
/// keeps the hook's `200`/JSON and appends the `404` body — it must not turn
/// into a `404`/`500` envelope.
#[tokio::test]
async fn file_download_hook_response_with_next_and_a_missing_file_keeps_the_200() {
    let (app, data_dir) = test_app("download-next-missing", |app| {
        app.hooks_mut().on_file_download.bind(|event| {
            event
                .set_json(StatusCode::OK, json!({"from": "download-next-missing"}))
                .expect("the hook payload serializes");
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;
    let collection_id = app
        .collection(&collection)
        .expect("persisted collection")
        .id
        .clone();

    // Delete the stored bytes after the record was resolved but before the
    // request: the chain's default `fsys.Serve` then fails, exactly the
    // `apis/file.go:207` error path that answers a `404` body.
    let key = file_key(&collection_id, RECORD_ID, &filename).expect("storage key");
    std::fs::remove_file(ferrobase_files::storage_root(&data_dir).join(key))
        .expect("remove the stored file");

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the hook's status wins over the default's 404"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "the hook's content type wins (first write)"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    let hook_json = r#"{"from":"download-next-missing"}"#;
    assert!(
        text.starts_with(hook_json),
        "the hook body comes first: {text}"
    );
    let appended: Value = serde_json::from_str(&text[hook_json.len()..])
        .expect("the default's 404 body is appended after the hook body");
    assert_eq!(
        appended["status"], 404,
        "the default serve failure keeps its 404 body: {text}"
    );
}

/// A realtime connect handler that writes, calls `next()` and **then** returns
/// an error: the default already registered the client and queued the SSE
/// stream (`apis/realtime.go:84`), so the client must keep its hook status,
/// JSON body and the appended `PB_CONNECT` stream instead of a `400` envelope.
#[tokio::test]
async fn realtime_connect_hook_response_with_next_then_error_keeps_the_stream() {
    let (app, _data_dir) = test_app("realtime-connect-next-error", |app| {
        app.hooks_mut().on_realtime_connect.bind(|event| {
            event
                .set_json(
                    StatusCode::IM_A_TEAPOT,
                    json!({"from": "connect-next-error"}),
                )
                .expect("the hook payload serializes");
            Box::pin(async move {
                event.next().await?;
                Err(hook_error("failed after writing"))
            })
        });
    })
    .await;

    let response = get(&router(Arc::clone(&app)), "/api/realtime").await;
    assert_eq!(
        response.status(),
        StatusCode::IM_A_TEAPOT,
        "the first status line (the hook's 418) wins"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "the hook's content type wins (first write)"
    );
    assert_eq!(
        app.realtime_broker().total_clients(),
        1,
        "next() must still register the client even though the handler errored after it"
    );

    let mut body = response.into_body();
    let first = body
        .frame()
        .await
        .expect("hook body frame")
        .expect("hook body frame");
    let hook_body: Value = serde_json::from_slice(&first.into_data().expect("hook body data"))
        .expect("the hook body is valid JSON");
    assert_eq!(hook_body, json!({"from": "connect-next-error"}));
    assert!(
        next_sse_frame(&mut body).await.contains("PB_CONNECT"),
        "the SSE stream the default already started must not be dropped"
    );
    drop(body);
    assert_eq!(
        app.realtime_broker().total_clients(),
        0,
        "dropping the merged body unregisters the client"
    );
}

/// A subscribe handler that writes, calls `next()` and **then** returns an
/// error: the default already applied the hook-mutated list
/// (`apis/realtime.go:222`), so the hook's `200`/JSON and the applied list both
/// stay — the error does not discard the default outcome.
#[tokio::test]
async fn realtime_subscribe_hook_response_with_next_then_error_keeps_the_default_outcome() {
    let (app, _data_dir) = test_app("subscribe-next-error", |app| {
        app.hooks_mut().on_realtime_subscribe.bind(|event| {
            event
                .set_json(StatusCode::OK, json!({"from": "subscribe-next-error"}))
                .expect("the hook payload serializes");
            event.subscriptions = vec!["hooked/after-error".to_owned()];
            Box::pin(async move {
                event.next().await?;
                Err(hook_error("failed after writing"))
            })
        });
    })
    .await;
    let router = router(Arc::clone(&app));
    let (_body, client_id) = open_sse(&router).await;

    let (status, payload) = post_subscribe(&router, &client_id, &["users/rec1"]).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the hook's status wins over the handler error: {payload}"
    );
    assert_eq!(payload, json!({"from": "subscribe-next-error"}));

    let client = app
        .realtime_broker()
        .client_by_id(&client_id)
        .expect("registered client");
    assert_eq!(
        sorted_subscriptions(&client),
        vec!["hooked/after-error".to_owned()],
        "the default that next() already ran applied the hook-mutated list"
    );
}

// ---------------------------------------------------------------------------
// No `e.Written()` response + an error: the original generic 400 stays
// ---------------------------------------------------------------------------

/// A token hook error with no written response keeps the generic `400`.
#[tokio::test]
async fn file_token_hook_error_without_a_response_returns_a_generic_400() {
    let (app, _data_dir) = test_app("token-error-only", |app| {
        app.hooks_mut()
            .on_file_token
            .bind(|_| Box::pin(async { Err(hook_error("token blocked")) }));
    })
    .await;
    seed_superuser(&app).await;
    let token = superuser_token(&app);

    let response = router(Arc::clone(&app))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/files/token")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("request");
    let status = response.status();
    let body = body_json(response).await;
    assert_generic_400(status, &body);
}

/// A subscribe hook error with no written response keeps the generic `400` and
/// leaves the client's subscriptions untouched.
#[tokio::test]
async fn realtime_subscribe_hook_error_without_a_response_is_a_generic_400() {
    let (app, _data_dir) = test_app("subscribe-error-only", |app| {
        app.hooks_mut()
            .on_realtime_subscribe
            .bind(|_| Box::pin(async { Err(hook_error("subscribe blocked")) }));
    })
    .await;
    let router = router(Arc::clone(&app));
    let (_body, client_id) = open_sse(&router).await;

    let (status, payload) = post_json(
        &router,
        "/api/realtime",
        json!({"clientId": client_id, "subscriptions": ["users/rec1"]}),
        &[],
    )
    .await;
    assert_generic_400(status, &payload);

    let client = app
        .realtime_broker()
        .client_by_id(&client_id)
        .expect("registered client");
    assert!(
        !client.has_subscription("users/rec1"),
        "the aborted update must not apply the submitted list"
    );
}

// ---------------------------------------------------------------------------
// `e.Next()` chains: subscribe applies the list, message writes the frame
// ---------------------------------------------------------------------------

/// Opens one SSE connection and returns the live body plus the client id from
/// the `PB_CONNECT` frame.
async fn open_sse(router: &Router) -> (Body, String) {
    let response = get_with_headers(router, "/api/realtime", &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let frame = body
        .frame()
        .await
        .expect("first SSE frame")
        .expect("SSE frame");
    let client_id = client_id_from_frame(&frame.into_data().expect("SSE data frame"));
    (body, client_id)
}

/// `POST /api/realtime` with the subscription update payload.
///
/// Unlike [`post_json`] this tolerates the `204`/empty stopped-chain bodies.
async fn post_subscribe(
    router: &Router,
    client_id: &str,
    subscriptions: &[&str],
) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/realtime")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"clientId": client_id, "subscriptions": subscriptions}).to_string(),
                ))
                .expect("build request"),
        )
        .await
        .expect("request");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&bytes).unwrap_or_default()
    };
    (status, value)
}

/// Reads exactly one SSE frame as text.
async fn next_sse_frame(body: &mut Body) -> String {
    let frame = body
        .frame()
        .await
        .expect("SSE frame")
        .expect("SSE frame payload");
    let data = frame.into_data().expect("SSE data frame");
    String::from_utf8(data.to_vec()).expect("SSE frame is UTF-8")
}

/// The client's subscription topics, sorted for assertions.
fn sorted_subscriptions(client: &ferrobase_realtime::Client) -> Vec<String> {
    let mut subscriptions: Vec<String> = client.subscriptions().into_keys().collect();
    subscriptions.sort();
    subscriptions
}

/// `OnRealtimeSubscribeRequest` is a chain: `next()` runs the default body,
/// which applies the (hook-mutated) list and answers `204 No Content`.
#[tokio::test]
async fn realtime_subscribe_hook_next_applies_the_list() {
    let (app, _data_dir) = test_app("subscribe-chain", |app| {
        app.hooks_mut().on_realtime_subscribe.bind(|event| {
            event.subscriptions = vec!["hooked/one".to_owned(), "hooked/two".to_owned()];
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let router = router(Arc::clone(&app));
    let (_body, client_id) = open_sse(&router).await;

    let (status, value) = post_subscribe(&router, &client_id, &["users/rec1"]).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{value}");

    let client = app
        .realtime_broker()
        .client_by_id(&client_id)
        .expect("registered client");
    assert_eq!(
        sorted_subscriptions(&client),
        vec!["hooked/one".to_owned(), "hooked/two".to_owned()],
        "next() must run the default that applies the hook-mutated list"
    );
    assert!(!client.has_subscription("users/rec1"));
}

/// `OnRealtimeSubscribeRequest` is a chain: a handler that returns without
/// `next()` skips the default body, so the submitted list never replaces the
/// client's subscriptions and the endpoint answers Go's un-written `200 OK`.
#[tokio::test]
async fn realtime_subscribe_hook_without_next_keeps_the_list() {
    let (app, _data_dir) = test_app("subscribe-skip", |app| {
        app.hooks_mut().on_realtime_subscribe.bind(|event| {
            event.subscriptions = vec!["hooked/one".to_owned()];
            Box::pin(async { Ok(()) })
        });
    })
    .await;
    let router = router(Arc::clone(&app));
    let (_body, client_id) = open_sse(&router).await;

    let (status, value) = post_subscribe(&router, &client_id, &["users/rec1"]).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a stopped chain answers 200: {value}"
    );
    assert_eq!(value, json!({}), "a stopped chain writes no body");

    let client = app
        .realtime_broker()
        .client_by_id(&client_id)
        .expect("registered client");
    assert!(
        sorted_subscriptions(&client).is_empty(),
        "the submitted/hook-mutated list must not be applied"
    );
    assert!(!client.has_subscription("users/rec1"));
}

/// `OnRealtimeMessageSend` is a chain: `next()` runs the default body, which
/// writes the (possibly rewritten) frame to the SSE stream.
#[tokio::test]
async fn realtime_message_hook_next_writes_the_frame() {
    let (app, _data_dir) = test_app("message-chain", |app| {
        app.hooks_mut().on_realtime_message.bind(|event| {
            Box::pin(async move {
                if event.name != "PB_CONNECT" {
                    event.name = "renamed".to_owned();
                    event.message = "rewritten".to_owned();
                }
                event.next().await
            })
        });
    })
    .await;
    let router = router(Arc::clone(&app));
    let (mut body, client_id) = open_sse(&router).await;

    let (status, _) = post_subscribe(&router, &client_id, &["users/rec1"]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    app.realtime_broker().broadcast("users/rec1?", "original");
    assert_eq!(
        next_sse_frame(&mut body).await,
        format!("id:{client_id}\nevent:renamed\ndata:rewritten\n\n"),
        "next() must run the default that writes the rewritten frame"
    );
}

/// `OnRealtimeMessageSend` is a chain: a handler that returns without `next()`
/// drops that frame, and a later frame whose handler called `next()` is still
/// delivered on the same open connection.
#[tokio::test]
async fn realtime_message_hook_without_next_writes_no_frame() {
    let (app, _data_dir) = test_app("message-skip", |app| {
        app.hooks_mut().on_realtime_message.bind(|event| {
            Box::pin(async move {
                if event.name == "skip/me" {
                    Ok(())
                } else {
                    event.next().await
                }
            })
        });
    })
    .await;
    let router = router(Arc::clone(&app));
    let (mut body, client_id) = open_sse(&router).await;

    let (status, _) = post_subscribe(&router, &client_id, &["skip/me", "keep/me"]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    app.realtime_broker().broadcast("skip/me?", "dropped");
    app.realtime_broker().broadcast("keep/me?", "kept");

    assert_eq!(
        next_sse_frame(&mut body).await,
        format!("id:{client_id}\nevent:keep/me\ndata:kept\n\n"),
        "the skipped frame must not be written; the next one must be"
    );
    assert!(
        app.realtime_broker().contains(&client_id),
        "skipping a frame must keep the connection open"
    );
}

// ---------------------------------------------------------------------------
// OnFileDownloadRequest: ServedPath/ServedName/ThumbError
// ---------------------------------------------------------------------------

/// `OnFileDownloadRequest` may replace `ServedPath`/`ServedName` and the
/// response serves the rewritten storage key under the rewritten name
/// (`apis/file.go:209` passes both fields to `fsys.Serve`).
#[tokio::test]
async fn file_download_hook_can_reroute_the_served_path_and_name() {
    type Reroute = Arc<Mutex<Option<(String, String)>>>;
    let target: Reroute = Arc::new(Mutex::new(None));
    let hook_target = Arc::clone(&target);
    let (app, data_dir) = test_app("download-reroute", move |app| {
        app.hooks_mut().on_file_download.bind(move |event| {
            if let Some((path, name)) = hook_target.lock().unwrap().clone() {
                event.served_path = Some(path);
                event.served_name = Some(name);
            }
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;
    let collection_id = app
        .collection(&collection)
        .expect("persisted collection")
        .id
        .clone();

    // A second object the hook will point at instead of the requested file.
    let storage = Storage::local(&data_dir).expect("storage");
    let replacement = storage
        .save(
            &collection_id,
            RECORD_ID,
            Upload::new(b"rerouted body".to_vec(), "replacement.txt"),
            &SaveOptions::unlimited(),
        )
        .expect("save replacement");
    let path = file_key(&collection_id, RECORD_ID, &replacement.name).expect("reroute key");
    *target.lock().unwrap() = Some((path, "renamed.txt".to_owned()));

    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename=\"renamed.txt\""),
        "ServedName drives Content-Disposition"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"rerouted body", "ServedPath drives the bytes");
}

/// A requested `?thumb=` that cannot be served fills `ThumbError` and falls
/// back to the original file (`apis/file.go:190`, `:198-200`).
#[tokio::test]
async fn thumb_failure_fills_thumb_error_and_serves_the_original() {
    let seen: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    let (app, data_dir) = test_app("download-thumb-error", move |app| {
        app.hooks_mut().on_file_download.bind(move |event| {
            *sink.lock().unwrap() = Some(event.thumb_error.clone());
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let (collection, filename) = seed_file(&app, &data_dir).await;

    // The seeded file is `text/plain`, so PocketBase cannot generate a thumb
    // and reports the unsupported-size error.
    let response = get(
        &router(Arc::clone(&app)),
        &format!("/api/files/{collection}/{RECORD_ID}/{filename}?thumb=100x100"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        &bytes[..],
        b"hook envelope body",
        "a failed thumb falls back to the original bytes"
    );

    let thumb_error = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(
        thumb_error.as_deref(),
        Some("the thumb size \"100x100\" or the original file format are not supported")
    );
}

// ---------------------------------------------------------------------------
// OnFilesystemCreate
// ---------------------------------------------------------------------------

/// The filesystem-create hook fires once at settings/filesystem initialization
/// (bootstrap), sees an empty `filesystem` slot (PocketBase's terminal builds
/// the default after the handlers) and the result is cached for later storage
/// use.
#[tokio::test]
async fn filesystem_create_hook_fires_once_at_settings_initialization() {
    type Seen = Arc<Mutex<Vec<(FilesystemKind, bool)>>>;
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let data_dir = unique_dir("filesystem-create");

    let mut app = App::new(Config::new(
        data_dir,
        "127.0.0.1:0".parse().expect("valid socket addr"),
        true,
    ));
    app.hooks_mut().on_filesystem_create.bind(move |event| {
        let kind = event.kind.clone();
        let supplied = event.filesystem.is_some();
        let sink = Arc::clone(&sink);
        Box::pin(async move {
            sink.lock().unwrap().push((kind, supplied));
            Ok(())
        })
    });
    app.bootstrap().await.expect("bootstrap");

    {
        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1, "one filesystem per bootstrap snapshot");
        assert_eq!(events[0].0, FilesystemKind::Storage);
        assert!(
            !events[0].1,
            "the default filesystem is built after the handlers run"
        );
    }

    // The filesystem built at bootstrap is cached: the first storage use must
    // not fire the hook again.
    app.async_storage().expect("storage");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// A filesystem-create handler may supply the filesystem (PocketBase's
/// `e.Filesystem`), and the app serves record files through it instead of the
/// settings-selected default.
#[tokio::test]
async fn filesystem_create_hook_can_supply_the_filesystem() {
    let data_dir = unique_dir("filesystem-mount");
    let mount_dir = unique_dir("filesystem-mount-storage");
    let mount = Arc::new(Storage::local(&mount_dir).expect("mount storage"));
    let expected = Arc::clone(&mount);

    let mut app = App::new(Config::new(
        data_dir,
        "127.0.0.1:0".parse().expect("valid socket addr"),
        true,
    ));
    app.hooks_mut().on_filesystem_create.bind(move |event| {
        event.set_filesystem(Arc::clone(&mount));
        Box::pin(async { Ok(()) })
    });
    app.bootstrap().await.expect("bootstrap");

    let storage = app.async_storage().expect("storage");
    assert!(
        Arc::ptr_eq(&storage.shared(), &expected),
        "the app must use the filesystem supplied by the hook"
    );
}
