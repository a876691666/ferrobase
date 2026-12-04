//! Request-context (`e.Request`) integration tests for request-level hooks.
//!
//! PocketBase's request events embed `*router.Event`, so a handler reads
//! `e.Request` (method, URL, headers, cookies, remote address, body, staged
//! multipart files) and keeps values on the event store (`e.Set`/`e.Get`).
//! Ferrobase's core carries a framework-neutral
//! [`ferrobase_core::RequestContext`] instead; the API layer builds it once per
//! HTTP request and every request-level event exposes it through `request()`.
//!
//! These tests pin the contract end to end through the real router:
//!
//! * a record request hook reads the method, path, a header, a cookie, a query
//!   parameter and the remote IP;
//! * a settings update hook reads the header/cookie/query and decodes the JSON
//!   body (`request().json::<T>()`);
//! * a batch hook sees the raw body bytes and the staged upload descriptors in
//!   `uploads()`;
//! * an auth request hook sees the request snapshot too;
//! * the KV bag is shared by every handler of one request (PocketBase's
//!   `e.Set`/`e.Get`);
//! * events built without an HTTP request (the Rust service path or a direct
//!   construction) expose `request() == None`.

mod common;

use common::boot_app;

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::router;
use ferrobase_auth::jwt;
use ferrobase_auth::password::hash_password_with_cost;
use ferrobase_core::{
    App, BatchRequestEvent, ChainEvent, RecordAuthRequestEvent, RecordRequestEvent,
    RequestContext as HookRequestContext,
};
use ferrobase_record::RequestContext as RecordRequestContext;
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn test_app(label: &str) -> App {
    boot_app(label).await
}

async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    common::base_collection(app, name, fields).await
}

/// A point-in-time copy of what the hook could read from `e.Request`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RequestSeen {
    method: Option<String>,
    path: Option<String>,
    header: Option<String>,
    cookie: Option<String>,
    query: Option<String>,
    remote_ip: Option<String>,
    body_len: Option<usize>,
    uploads: Vec<String>,
}

/// The `e.RemoteIP()` / `e.RealIP()` pair a hook read for one request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct IpSeen {
    remote_ip: Option<String>,
    real_ip: Option<String>,
}

/// Flattens the request snapshot the hook sees, `None` when the event has no
/// request context.
fn capture(request: Option<&HookRequestContext>) -> RequestSeen {
    let Some(request) = request else {
        return RequestSeen::default();
    };
    RequestSeen {
        method: Some(request.method().to_owned()),
        path: Some(request.path().to_owned()),
        header: request.header("x-token").map(str::to_owned),
        cookie: request.cookie("sid").map(str::to_owned),
        query: request.query("perPage").map(str::to_owned),
        remote_ip: request.remote_ip().map(str::to_owned),
        body_len: request.body_bytes().map(<[u8]>::len),
        uploads: request
            .uploads()
            .iter()
            .map(|upload| upload.name.clone())
            .collect(),
    }
}

async fn send(
    app: &Arc<App>,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    send_from(app, method, uri, headers, content_type, body, None).await
}

/// Sends one request, optionally with the TCP peer address the serve stack
/// would install as `ConnectInfo<SocketAddr>` (`None` keeps the in-process
/// router's peer-less request).
async fn send_from(
    app: &Arc<App>,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    content_type: Option<&str>,
    body: Vec<u8>,
    peer: Option<SocketAddr>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::from(body)).expect("build request");
    if let Some(peer) = peer {
        request.extensions_mut().insert(ConnectInfo(peer));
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
        .expect("read response body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json response")
    };
    (status, value)
}

#[tokio::test]
async fn record_request_hook_reads_the_http_request() {
    let mut app = test_app("record").await;
    base_collection(&app, "ctx_posts", vec![Field::text("title")]).await;
    let seen = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    app.hooks_mut().on_records_list_request.bind(move |event| {
        let captured = capture(event.request());
        *sink.lock().unwrap() = Some(captured);
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send_from(
        &app,
        Method::GET,
        "/api/collections/ctx_posts/records?perPage=2",
        &[
            ("x-token", "tok-123"),
            ("cookie", "sid=session-1"),
            ("x-forwarded-for", "203.0.113.9, 10.0.0.1"),
        ],
        None,
        Vec::new(),
        Some(SocketAddr::from(([127, 0, 0, 1], 54321))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let captured = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(captured.method.as_deref(), Some("GET"));
    assert_eq!(
        captured.path.as_deref(),
        Some("/api/collections/ctx_posts/records")
    );
    assert_eq!(captured.header.as_deref(), Some("tok-123"));
    assert_eq!(captured.cookie.as_deref(), Some("session-1"));
    assert_eq!(captured.query.as_deref(), Some("2"));
    assert_eq!(
        captured.remote_ip.as_deref(),
        Some("127.0.0.1"),
        "e.RemoteIP is the connection address; the X-Forwarded-For header is ignored"
    );
    assert_eq!(captured.body_len, None, "a GET list has no body snapshot");
}

/// Boots an app with a seeded superuser and returns its bearer token.
async fn superuser_app(label: &str) -> (App, String) {
    let app = test_app(label).await;
    app.db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES ('su_request_context', '', 'request_context_key', 'ctx@example.com', 0, 1,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("seed superuser");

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
    let claims = jwt::auth_claims("su_request_context", collection.id.clone());
    let token = jwt::sign_for(
        claims,
        &format!("request_context_key{secret}"),
        Duration::from_secs(3_600),
        ferrobase_auth::now_unix(),
    )
    .expect("sign superuser token");
    (app, token)
}

#[tokio::test]
async fn settings_update_hook_reads_a_json_body_through_the_request_context() {
    let (mut app, token) = superuser_app("settings").await;
    let seen = Arc::new(Mutex::new(None::<(RequestSeen, Result<Value, String>)>));
    let sink = Arc::clone(&seen);
    app.hooks_mut()
        .on_settings_update_request
        .bind(move |event| {
            let captured = capture(event.request());
            // PocketBase's `e.BindBody`: the settings handler read the body
            // before the hook, so the snapshot carries the raw bytes.
            let body = event
                .request()
                .expect("HTTP request context")
                .json::<Value>()
                .map_err(|error| error.to_string());
            *sink.lock().unwrap() = Some((captured, body));
            Box::pin(async move {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send_from(
        &app,
        Method::PATCH,
        "/api/settings?perPage=7",
        &[
            ("authorization", &token),
            ("x-token", "settings-token"),
            ("cookie", "sid=settings-session"),
            ("x-forwarded-for", "203.0.113.9, 10.0.0.1"),
        ],
        Some("application/json"),
        br#"{"meta":{"appName":"ctx-app"}}"#.to_vec(),
        Some(SocketAddr::from(([198, 51, 100, 4], 40001))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let (captured, payload) = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(captured.method.as_deref(), Some("PATCH"));
    assert_eq!(captured.path.as_deref(), Some("/api/settings"));
    assert_eq!(captured.header.as_deref(), Some("settings-token"));
    assert_eq!(captured.cookie.as_deref(), Some("settings-session"));
    assert_eq!(captured.query.as_deref(), Some("7"));
    assert_eq!(
        captured.remote_ip.as_deref(),
        Some("198.51.100.4"),
        "the connection address wins over the forwarded header"
    );
    assert!(
        captured.body_len.is_some_and(|len| len > 0),
        "the settings handler snapshot carries the raw body"
    );
    let payload = payload.expect("json body binds");
    assert_eq!(payload["meta"]["appName"], json!("ctx-app"));
}

/// Boots an app with a public collection with a file field and the batch
/// endpoint enabled.
async fn batch_app(label: &str) -> App {
    let app = test_app(label).await;
    let mut collection = Collection::new_base("ctx_files");
    collection.add_field(Field::text("title").with_required(true));
    collection.add_field(Field::file("files", 0).with_option("maxSelect", json!(3)));
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    collection.create_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");

    let mut settings = (*app.settings()).clone();
    settings.batch.enabled = true;
    settings.batch.max_requests = 50;
    app.save_settings(settings).await.expect("enable batch");
    app
}

/// Builds a multipart batch body with the JSON payload plus `files` parts on
/// the first item (`requests.0.files`).
fn upload_item_body(boundary: &str, payload: &Value, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"@jsonPayload\"\r\n\r\n{payload}\r\n"
        )
        .as_bytes(),
    );
    for (filename, content) in files {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"requests.0.files\"; filename=\"{filename}\"\r\nContent-Type: text/plain\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// Builds a `multipart/form-data` record body with a `title` text field and the
/// uploads submitted under `field`.
fn record_upload_body(
    boundary: &str,
    field: &str,
    title: &str,
    files: &[(&str, &[u8])],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\n{title}\r\n"
        )
        .as_bytes(),
    );
    for (filename, content) in files {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: text/plain\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

#[tokio::test]
async fn batch_hook_sees_the_body_bytes_and_the_staged_uploads() {
    const BOUNDARY: &str = "ferrobase-request-context-batch";
    let mut app = batch_app("batch").await;
    let seen = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    app.hooks_mut().on_batch_request.bind(move |event| {
        let captured = capture(event.request());
        *sink.lock().unwrap() = Some(captured);
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let payload = json!({
        "requests": [{
            "method": "POST",
            "url": "/api/collections/ctx_files/records",
            "body": {"title": "withfiles"},
        }]
    });
    let multipart = upload_item_body(BOUNDARY, &payload, &[("a.txt", b"hello")]);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/batch?perPage=9",
        &[("x-token", "batch-token"), ("cookie", "sid=batch-session")],
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let captured = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(captured.method.as_deref(), Some("POST"));
    assert_eq!(captured.path.as_deref(), Some("/api/batch"));
    assert_eq!(captured.header.as_deref(), Some("batch-token"));
    assert_eq!(captured.cookie.as_deref(), Some("batch-session"));
    assert_eq!(captured.query.as_deref(), Some("9"));
    assert!(
        captured.body_len.is_some_and(|len| len > 0),
        "the batch body is already in memory, so the snapshot carries it"
    );
    assert_eq!(
        captured.uploads.len(),
        1,
        "the staged uploads are exposed through request().uploads()"
    );
    assert!(
        captured.uploads[0].ends_with(".txt"),
        "the descriptor carries the normalized filename: {:?}",
        captured.uploads
    );
}

/// `find_uploaded_files(field)` keys the staged parts by the multipart field
/// they were attached under (PocketBase's `e.FindUploadedFiles(key)`): a
/// multi-file field returns every part, an unknown field returns an empty list,
/// and the descriptors carry the field itself.
#[tokio::test]
async fn batch_hook_finds_uploaded_files_by_their_multipart_field() {
    const BOUNDARY: &str = "ferrobase-request-context-upload-field";
    let mut app = batch_app("upload-field").await;

    #[derive(Clone, Debug, Default)]
    struct UploadsSeen {
        files: Vec<String>,
        missing: usize,
        fields: Vec<Option<String>>,
    }

    let seen: Arc<Mutex<Option<UploadsSeen>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    app.hooks_mut().on_batch_request.bind(move |event| {
        let request = event.request().expect("HTTP request context");
        let files: Vec<String> = request
            .find_uploaded_files("files")
            .iter()
            .map(|upload| upload.name.clone())
            .collect();
        let missing = request.find_uploaded_files("missing").len();
        let fields = request
            .uploads()
            .iter()
            .map(|upload| upload.field.clone())
            .collect();
        *sink.lock().unwrap() = Some(UploadsSeen {
            files,
            missing,
            fields,
        });
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let payload = json!({
        "requests": [{
            "method": "POST",
            "url": "/api/collections/ctx_files/records",
            "body": {"title": "two files"},
        }]
    });
    let multipart = upload_item_body(
        BOUNDARY,
        &payload,
        &[("first.txt", b"first"), ("second.txt", b"second")],
    );

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/batch",
        &[],
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let UploadsSeen {
        files,
        missing,
        fields,
    } = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(
        files.len(),
        2,
        "both parts of the multi-file field are returned in submission order: {files:?}"
    );
    assert!(
        files[0].starts_with("first_") && files[1].starts_with("second_"),
        "the lookup keeps the submission order: {files:?}"
    );
    assert_eq!(
        missing, 0,
        "PocketBase returns http.ErrMissingFile; Ferrobase returns an empty list"
    );
    assert_eq!(
        fields,
        vec![Some("files".to_owned()), Some("files".to_owned())],
        "the descriptors carry the multipart field they were attached under"
    );

    let stored = body[0]["body"]["files"].as_array().expect("files array");
    assert_eq!(
        stored.len(),
        2,
        "the sub-request still stores both files: {body}"
    );
}

/// PocketBase binds `e.RequestInfo()` (multipart form included) before it
/// triggers `OnRecordCreateRequest` (`apis/record_crud.go:253`), so a request
/// hook can call `e.FindUploadedFiles(field)` on an ordinary record create.
#[tokio::test]
async fn record_create_hook_finds_the_multipart_uploads() {
    const BOUNDARY: &str = "ferrobase-request-context-create-upload";
    let mut app = test_app("record-create-upload").await;
    base_collection(
        &app,
        "ctx_record_files",
        vec![
            Field::text("title"),
            Field::file("files", 0).with_option("maxSelect", json!(3)),
        ],
    )
    .await;

    type UploadsSeen = (Vec<(Option<String>, String)>, usize, Option<usize>);
    let seen: Arc<Mutex<Option<UploadsSeen>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    app.hooks_mut().on_record_create_request.bind(move |event| {
        let request = event.request().expect("HTTP request context");
        let files: Vec<(Option<String>, String)> = request
            .find_uploaded_files("files")
            .iter()
            .map(|upload| (upload.field.clone(), upload.name.clone()))
            .collect();
        let missing = request.find_uploaded_files("missing").len();
        let body_len = request.body_bytes().map(<[u8]>::len);
        *sink.lock().unwrap() = Some((files, missing, body_len));
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let multipart = record_upload_body(
        BOUNDARY,
        "files",
        "two uploads",
        &[("first.txt", b"first"), ("second.txt", b"second")],
    );
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/ctx_record_files/records",
        &[],
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body["title"], "two uploads");
    assert_eq!(
        body["files"].as_array().map(Vec::len),
        Some(2),
        "the record still stores both files: {body}"
    );

    let (files, missing, body_len) = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(
        files.len(),
        2,
        "the hook sees every staged file before `next()`: {files:?}"
    );
    assert!(
        files
            .iter()
            .all(|(field, _)| field.as_deref() == Some("files")),
        "the descriptors carry the multipart field: {files:?}"
    );
    assert!(
        files[0].1.starts_with("first_") && files[1].1.starts_with("second_"),
        "the hook keeps the submission order: {files:?}"
    );
    assert_eq!(
        missing, 0,
        "an unknown field matches nothing (PocketBase answers http.ErrMissingFile)"
    );
    assert!(
        body_len.is_some_and(|len| len > 0),
        "the decoded body snapshot stays readable"
    );
}

/// Same contract for an ordinary record update
/// (`apis/record_crud.go:441`).
#[tokio::test]
async fn record_update_hook_finds_the_multipart_uploads() {
    const BOUNDARY: &str = "ferrobase-request-context-update-upload";
    let mut app = test_app("record-update-upload").await;
    base_collection(
        &app,
        "ctx_record_update_files",
        vec![
            Field::text("title"),
            Field::file("files", 0).with_option("maxSelect", json!(3)),
        ],
    )
    .await;

    type FoundUploads = Vec<(Option<String>, String)>;
    let seen: Arc<Mutex<Option<FoundUploads>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    app.hooks_mut().on_record_update_request.bind(move |event| {
        let request = event.request().expect("HTTP request context");
        *sink.lock().unwrap() = Some(
            request
                .find_uploaded_files("files")
                .iter()
                .map(|upload| (upload.field.clone(), upload.name.clone()))
                .collect(),
        );
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/ctx_record_update_files/records",
        &[],
        Some("application/json"),
        json!({"title": "before"}).to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");
    let id = created["id"].as_str().expect("created id");

    let multipart = record_upload_body(BOUNDARY, "files", "patched", &[("patch.txt", b"patch")]);
    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/ctx_record_update_files/records/{id}"),
        &[],
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body["title"], "patched");
    assert_eq!(
        body["files"].as_array().map(Vec::len),
        Some(1),
        "the record stores the patched file: {body}"
    );

    let files = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(
        files.len(),
        1,
        "the update hook sees the staged file: {files:?}"
    );
    assert_eq!(files[0].0.as_deref(), Some("files"));
    assert!(files[0].1.starts_with("patch_"));
}

/// Seeds one auth record in the system `users` collection through SQL.
async fn seed_user(app: &App, email: &str, password: &str) -> String {
    let id = "ctxuser00000001".to_owned();
    let id_for_insert = id.clone();
    let hash = hash_password_with_cost(password, 4).expect("hash password");
    let token_key = ferrobase_auth::random::random_string(50);
    let now = "2026-01-01 00:00:00.000Z";
    app.db()
        .with_write(move |conn| {
            conn.execute(
                "INSERT INTO users (`id`, `password`, `tokenKey`, `email`, `emailVisibility`, `verified`, `created`, `updated`)
                 VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?5)",
                rusqlite::params![id_for_insert, hash, token_key, email, now],
            )?;
            Ok(())
        })
        .await
        .expect("seed auth record");
    id
}

#[tokio::test]
async fn auth_request_hook_sees_the_http_request() {
    let mut app = test_app("auth").await;
    seed_user(&app, "ctx-user@example.com", "correct-horse").await;
    let seen = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    app.hooks_mut()
        .on_record_auth_with_password_request
        .bind(move |event| {
            let captured = capture(event.request());
            *sink.lock().unwrap() = Some(captured);
            Box::pin(async move {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send_from(
        &app,
        Method::POST,
        "/api/collections/users/auth-with-password?perPage=4",
        &[
            ("x-token", "auth-token"),
            ("cookie", "sid=auth-session"),
            ("x-forwarded-for", "203.0.113.9"),
        ],
        Some("application/json"),
        json!({"identity": "ctx-user@example.com", "password": "correct-horse"})
            .to_string()
            .into_bytes(),
        Some(SocketAddr::from(([192, 0, 2, 55], 40002))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let captured = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(captured.method.as_deref(), Some("POST"));
    assert_eq!(
        captured.path.as_deref(),
        Some("/api/collections/users/auth-with-password")
    );
    assert_eq!(captured.header.as_deref(), Some("auth-token"));
    assert_eq!(captured.cookie.as_deref(), Some("auth-session"));
    assert_eq!(captured.query.as_deref(), Some("4"));
    assert_eq!(
        captured.remote_ip.as_deref(),
        Some("192.0.2.55"),
        "the connection address wins over the forwarded header"
    );
}

#[tokio::test]
async fn the_request_store_is_shared_by_every_handler_of_the_request() {
    let mut app = test_app("store").await;
    base_collection(&app, "ctx_store", vec![Field::text("title")]).await;
    let values = Arc::new(Mutex::new(Vec::new()));

    let writer_values = Arc::clone(&values);
    app.hooks_mut().on_records_list_request.bind(move |event| {
        event
            .request()
            .expect("HTTP request context")
            .set("user", json!({"id": "u1"}));
        writer_values.lock().unwrap().push("writer");
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let reader_values = Arc::clone(&values);
    app.hooks_mut().on_records_list_request.bind(move |event| {
        let value = event.request().expect("HTTP request context").get("user");
        reader_values.lock().unwrap().push("reader");
        assert_eq!(
            value,
            Some(json!({"id": "u1"})),
            "the later handler sees the value the earlier one stored"
        );
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::GET,
        "/api/collections/ctx_store/records",
        &[],
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(*values.lock().unwrap(), vec!["writer", "reader"]);
}

/// PocketBase's `e.RemoteIP()` is the connection address, never a forwarded
/// header, and IPv6 is rendered expanded: `2001:db8::1` becomes
/// `2001:0db8:0000:0000:0000:0000:0000:0001`. With no trusted proxy
/// configured, `event.real_ip()` (`e.RealIP()`) falls back to it.
#[tokio::test]
async fn remote_ip_is_the_connection_address_and_expands_ipv6() {
    let mut app = test_app("connection-ip").await;
    base_collection(&app, "ctx_remote", vec![Field::text("title")]).await;
    let seen: Arc<Mutex<Option<IpSeen>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    app.hooks_mut().on_records_list_request.bind(move |event| {
        let remote_ip = event
            .request()
            .and_then(|request| request.remote_ip().map(str::to_owned));
        // `settings.trusted_proxy` is empty here, so `e.RealIP()` falls back to
        // `e.RemoteIP()`.
        let real_ip = event.real_ip();
        *sink.lock().unwrap() = Some(IpSeen { remote_ip, real_ip });
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let peer = SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
        40003,
    );
    let (status, body) = send_from(
        &app,
        Method::GET,
        "/api/collections/ctx_remote/records",
        &[("x-forwarded-for", "203.0.113.9, 10.0.0.1")],
        None,
        Vec::new(),
        Some(peer),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let captured = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(
        captured.remote_ip.as_deref(),
        Some("2001:0db8:0000:0000:0000:0000:0000:0001"),
        "IPv6 is expanded like Go's netip.Addr.StringExpanded"
    );
    assert_eq!(
        captured.real_ip, captured.remote_ip,
        "without a trusted proxy, e.RealIP falls back to the connection address"
    );
}

/// PocketBase's `e.RealIP()` walks `settings.trustedProxy.headers` in order,
/// takes the leftmost or rightmost address of the first header that carries
/// one, and falls back to `e.RemoteIP()` when nothing yields an address.
#[tokio::test]
async fn real_ip_honours_the_configured_trusted_proxy_headers() {
    let mut app = test_app("trusted-proxy").await;
    base_collection(&app, "ctx_proxy", vec![Field::text("title")]).await;
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    app.hooks_mut().on_records_list_request.bind(move |event| {
        let real = event.real_ip();
        sink.lock().unwrap().push(real);
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });

    let mut settings = (*app.settings()).clone();
    settings.trusted_proxy.headers = vec!["X-Forwarded-For".to_owned()];
    settings.trusted_proxy.use_leftmost_ip = true;
    app.save_settings(settings)
        .await
        .expect("configure the trusted proxy");
    let app = Arc::new(app);

    let peer = SocketAddr::from(([127, 0, 0, 1], 40004));
    let (status, body) = send_from(
        &app,
        Method::GET,
        "/api/collections/ctx_proxy/records",
        &[("x-forwarded-for", "203.0.113.9, 10.0.0.1")],
        None,
        Vec::new(),
        Some(peer),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    // Rightmost is the default PocketBase mode: the value appended by the
    // nearest trusted proxy.
    let mut settings = (*app.settings()).clone();
    settings.trusted_proxy.use_leftmost_ip = false;
    app.save_settings(settings)
        .await
        .expect("switch to the rightmost address");
    let (status, body) = send_from(
        &app,
        Method::GET,
        "/api/collections/ctx_proxy/records",
        &[("x-forwarded-for", "203.0.113.9, 10.0.0.1")],
        None,
        Vec::new(),
        Some(peer),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    // A configured header the request does not carry contributes nothing, so
    // the connection address is the fallback.
    let mut settings = (*app.settings()).clone();
    settings.trusted_proxy.headers = vec!["X-Real-IP".to_owned()];
    app.save_settings(settings)
        .await
        .expect("configure a missing header");
    let (status, body) = send_from(
        &app,
        Method::GET,
        "/api/collections/ctx_proxy/records",
        &[("x-forwarded-for", "203.0.113.9, 10.0.0.1")],
        None,
        Vec::new(),
        Some(peer),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            Some("203.0.113.9".to_owned()),
            Some("10.0.0.1".to_owned()),
            Some("127.0.0.1".to_owned()),
        ],
        "leftmost, then rightmost, then the connection-address fallback"
    );
}

/// Go's `http.Header` keeps repeated header lines as separate values, so a
/// proxy that appends a second `X-Forwarded-For` line produces two entries;
/// `e.RealIP()` reads `Header.Values(h).last` and only then splits on commas
/// (`core/event_request.go:41-75`), so it must use the **second** line, not the
/// first one.
#[tokio::test]
async fn real_ip_reads_the_last_duplicate_forwarded_header_line() {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct LinesSeen {
        first: Option<String>,
        all: Vec<String>,
        real_ip: Option<String>,
    }

    let mut app = test_app("duplicate-proxy").await;
    base_collection(&app, "ctx_duplicate", vec![Field::text("title")]).await;
    let seen: Arc<Mutex<Option<LinesSeen>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&seen);
    app.hooks_mut().on_records_list_request.bind(move |event| {
        let request = event.request().expect("HTTP request context");
        let captured = LinesSeen {
            first: request.header("x-forwarded-for").map(str::to_owned),
            all: request.header_values("x-forwarded-for").to_vec(),
            real_ip: event.real_ip(),
        };
        *sink.lock().unwrap() = Some(captured);
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });

    let mut settings = (*app.settings()).clone();
    settings.trusted_proxy.headers = vec!["X-Forwarded-For".to_owned()];
    settings.trusted_proxy.use_leftmost_ip = false;
    app.save_settings(settings)
        .await
        .expect("configure the trusted proxy");
    let app = Arc::new(app);

    let (status, body) = send_from(
        &app,
        Method::GET,
        "/api/collections/ctx_duplicate/records",
        &[
            ("x-forwarded-for", "198.51.100.7, 10.1.1.1"),
            ("x-forwarded-for", "203.0.113.5, 10.2.2.2"),
        ],
        None,
        Vec::new(),
        Some(SocketAddr::from(([127, 0, 0, 1], 40005))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let captured = seen.lock().unwrap().clone().expect("hook fired");
    assert_eq!(
        captured.first.as_deref(),
        Some("198.51.100.7, 10.1.1.1"),
        "Header.Get still answers the first line"
    );
    assert_eq!(
        captured.all,
        vec![
            "198.51.100.7, 10.1.1.1".to_owned(),
            "203.0.113.5, 10.2.2.2".to_owned(),
        ],
        "every repeated line is preserved in submission order"
    );
    assert_eq!(
        captured.real_ip.as_deref(),
        Some("10.2.2.2"),
        "e.RealIP reads the last line and its rightmost address"
    );
}

#[test]
fn request_events_without_an_http_request_carry_no_request_context() {
    let collection = Collection::new_base("ctx_absent");
    let record = RecordRequestEvent::new(
        collection.clone(),
        None,
        None,
        RecordRequestContext::default(),
    );
    assert!(
        record.request().is_none(),
        "the Rust service path builds events without an HTTP request"
    );

    let auth =
        RecordAuthRequestEvent::new(collection.clone(), None, RecordRequestContext::default());
    assert!(auth.request().is_none());

    let batch = BatchRequestEvent::new(Vec::new(), None, RecordRequestContext::default());
    assert!(batch.request().is_none());

    // ... and the API layer attaches one when the event did come from HTTP.
    let context = Arc::new(HookRequestContext::new(
        "POST",
        "/api/collections/ctx_absent/records",
        Default::default(),
        Default::default(),
        Default::default(),
        None,
        None,
    ));
    let record = record.with_request(Some(context));
    assert_eq!(
        record.request().map(HookRequestContext::method),
        Some("POST")
    );
}
