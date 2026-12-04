//! `OnBatchRequest` integration tests.
//!
//! PocketBase fires `OnBatchRequest` once per `POST /api/batch`, after the batch
//! form was validated and before the transaction/sub-requests run. The event's
//! `items` are mutable. These tests pin: one event per request (also across a
//! busy/locked transaction replay), the item payload (including the staged
//! upload descriptors), body rewriting, upload deletion/reordering and the
//! `400` abort path.

mod common;

use common::unique_dir;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::router;
use ferrobase_core::{App, ChainEvent, Config, Error, hooks::hook_error};
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use tower::ServiceExt;

/// Lock wait used by the app in the replay test: low enough that SQLite gives
/// up immediately and the batch-level retry loop has to bridge the window.
const TEST_BUSY_TIMEOUT: Duration = Duration::from_millis(20);
/// How long the external writer holds the lock (inside the retry budget).
const TRANSIENT_LOCK: Duration = Duration::from_millis(300);

/// Bootstraps an app with a public `batch_hooked` collection (text + file
/// fields) and the batch endpoint enabled. Returns the app and its `data.db`.
async fn test_app(label: &str, busy_timeout: Option<Duration>) -> (App, std::path::PathBuf) {
    let dir = unique_dir(label);
    let mut config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
    if let Some(busy_timeout) = busy_timeout {
        config = config.with_db_busy_timeout(busy_timeout);
    }
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");

    let mut collection = Collection::new_base("batch_hooked");
    collection.add_field(Field::text("title").with_required(true));
    collection.add_field(Field::file("files", 0).with_option("maxSelect", json!(3)));
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");

    let mut settings = (*app.settings()).clone();
    settings.batch.enabled = true;
    settings.batch.max_requests = 50;
    app.save_settings(settings).await.expect("enable batch");

    (app, dir.join("data.db"))
}

async fn send(app: &Arc<App>, content_type: &str, body: Vec<u8>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/batch")
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .expect("build request");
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

/// Downloads a stored file and returns its status, declared size and bytes.
async fn get_file(app: &Arc<App>, uri: &str) -> (StatusCode, Option<usize>, Vec<u8>) {
    let request = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .expect("build file request");
    let response = router(Arc::clone(app))
        .oneshot(request)
        .await
        .expect("router response");
    let status = response.status();
    let length = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read file body")
        .to_bytes()
        .to_vec();
    (status, length, bytes)
}

fn batch_json(requests: Value) -> Vec<u8> {
    json!({ "requests": requests }).to_string().into_bytes()
}

fn create_item(title: &str) -> Value {
    json!({
        "method": "POST",
        "url": "/api/collections/batch_hooked/records",
        "body": {"title": title},
    })
}

/// Builds a multipart batch body with the regular payload plus `files` parts
/// attached to the first item (`requests.0.files`).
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

async fn list_titles(app: &Arc<App>) -> Vec<String> {
    let request = Request::builder()
        .method(Method::GET)
        .uri("/api/collections/batch_hooked/records")
        .body(Body::empty())
        .expect("build list request");
    let response = router(Arc::clone(app))
        .oneshot(request)
        .await
        .expect("router response");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read list body")
        .to_bytes();
    let value: Value = serde_json::from_slice(&bytes).expect("list json");
    value["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| item["title"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn assert_generic_400(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["status"], json!(400));
    assert_eq!(
        body["message"],
        "Something went wrong while processing your request."
    );
    assert_eq!(
        body["data"],
        json!({}),
        "a batch hook error is a generic 400, not the per-item batch envelope"
    );
}

#[tokio::test]
async fn batch_hook_fires_once_per_request_with_the_validated_items() {
    let (mut app, _db_path) = test_app("payload", None).await;
    let log: Arc<Mutex<Vec<(String, String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    let hooked = Arc::clone(&log);
    app.hooks_mut().on_batch_request.bind(move |event| {
        hooked.lock().unwrap().push((
            event
                .actor
                .as_ref()
                .map(|a| a.id.clone())
                .unwrap_or_default(),
            event.context.method.clone(),
            event.items.len(),
        ));
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    // One request with two items fires the hook once, not per item.
    let (status, body) = send(
        &app,
        "application/json",
        batch_json(json!([create_item("one"), create_item("two")])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body[0]["status"], json!(200));
    assert_eq!(body[0]["body"]["title"], json!("one"));
    assert_eq!(body[1]["status"], json!(200));

    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "OnBatchRequest fires once per batch request");
    assert_eq!(seen[0].0, "", "a guest batch has no actor");
    assert_eq!(seen[0].1, "POST");
    assert_eq!(seen[0].2, 2, "the event carries every validated item");
}

#[tokio::test]
async fn batch_hook_can_rewrite_an_item_body() {
    let (mut app, _db_path) = test_app("mutate", None).await;
    app.hooks_mut().on_batch_request.bind(|event| {
        if let Some(body) = event.items[0].body.as_mut() {
            body.insert("title".to_owned(), json!("hooked"));
        }
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        "application/json",
        batch_json(json!([create_item("original")])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(
        body[0]["body"]["title"],
        json!("hooked"),
        "the rewritten body is what the sub-request executes"
    );
    assert_eq!(list_titles(&app).await, vec!["hooked".to_owned()]);
}

#[tokio::test]
async fn batch_hook_can_rewrite_the_method_and_url() {
    let (mut app, _db_path) = test_app("rewrite-target", None).await;
    app.hooks_mut().on_batch_request.bind(|event| {
        let item = &mut event.items[0];
        item.url = "/api/collections/batch_hooked/records".to_owned();
        item.method = "POST".to_owned();
        // A DELETE-shaped item rewritten to a create: the resolved action comes
        // from the rewritten method/url, and the untouched body is submitted.
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        "application/json",
        batch_json(json!([{
            "method": "DELETE",
            "url": "/api/collections/batch_hooked/records/missing",
            "body": {"title": "rewritten"},
        }])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body[0]["status"], json!(200), "response: {body}");
    assert_eq!(list_titles(&app).await, vec!["rewritten".to_owned()]);
}

#[tokio::test]
async fn batch_hook_error_aborts_the_whole_batch_with_generic_400() {
    let (mut app, _db_path) = test_app("error", None).await;
    let fired = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&fired);
    app.hooks_mut().on_batch_request.bind(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(hook_error("batch boom")) })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        "application/json",
        batch_json(json!([create_item("never")])),
    )
    .await;
    assert_generic_400(status, &body);
    assert_eq!(fired.load(Ordering::SeqCst), 1);
    assert!(
        list_titles(&app).await.is_empty(),
        "no sub-request may run when the batch hook aborts"
    );
}

#[tokio::test]
async fn hook_can_clear_every_staged_upload() {
    const BOUNDARY: &str = "ferrobasebatchhooks";
    let (mut app, _db_path) = test_app("uploads", None).await;
    app.hooks_mut().on_batch_request.bind(|event| {
        event.items[0].uploads.clear();
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let payload = json!({
        "requests": [{
            "method": "POST",
            "url": "/api/collections/batch_hooked/records",
            "body": {"title": "withfiles"},
        }]
    });
    let multipart = upload_item_body(BOUNDARY, &payload, &[("a.txt", b"hello")]);

    let (status, body) = send(
        &app,
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body[0]["status"], json!(200), "response: {body}");
    assert_eq!(
        body[0]["body"]["files"],
        json!([]),
        "a handler that removes every descriptor submits the sub-request without files"
    );
}

#[tokio::test]
async fn hook_can_remove_one_staged_upload() {
    const BOUNDARY: &str = "ferrobasebatchuploadremove";
    let (mut app, _db_path) = test_app("upload-remove", None).await;

    // The descriptors describe the staged parts before the handler edits them.
    let seen: Arc<Mutex<Vec<(String, u64, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let descriptors = Arc::clone(&seen);
    app.hooks_mut().on_batch_request.bind(move |event| {
        descriptors.lock().unwrap().extend(
            event.items[0]
                .uploads
                .iter()
                .map(|upload| (upload.name.clone(), upload.size, upload.mime.clone())),
        );
        event.items[0]
            .uploads
            .retain(|upload| !upload.name.starts_with("drop"));
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let payload = json!({
        "requests": [{
            "method": "POST",
            "url": "/api/collections/batch_hooked/records",
            "body": {"title": "removed"},
        }]
    });
    let multipart = upload_item_body(
        BOUNDARY,
        &payload,
        &[("keep.txt", b"keep me\n"), ("drop.txt", b"drop me too\n")],
    );

    let (status, body) = send(
        &app,
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "both staged files are described: {seen:?}");
    assert_eq!(seen[0].1, 8, "upload size of keep.txt");
    assert_eq!(seen[1].1, 12, "upload size of drop.txt");
    assert!(
        seen[0].0.starts_with("keep_") && seen[1].0.starts_with("drop_"),
        "descriptors carry the parsed filenames: {seen:?}"
    );
    assert_eq!(
        seen[0].2, "text/plain",
        "mime comes from the multipart part"
    );

    let files = body[0]["body"]["files"].as_array().expect("files array");
    assert_eq!(
        files.len(),
        1,
        "only the descriptors left in the event are submitted: {body}"
    );
    let name = files[0].as_str().expect("file name");
    assert!(name.starts_with("keep_"), "the kept upload remains: {name}");
    assert!(
        !name.starts_with("drop_"),
        "the removed upload is gone: {name}"
    );
}

/// A handler that rewrites the staging list (reorder + replace bytes) must not
/// lose the multipart field: `apply_batch_items` carries the descriptor's field
/// back onto the matched staged part and the internal request still submits the
/// parts under their `files` key (PocketBase keys `InternalRequest.Body` by it).
#[tokio::test]
async fn batch_rewrite_preserves_the_multipart_field() {
    const BOUNDARY: &str = "ferrobasebatchuploadfield";
    const REPLACED: &[u8] = b"first replaced\n";
    let (mut app, _db_path) = test_app("upload-field", None).await;
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let fields = Arc::clone(&seen);
    app.hooks_mut().on_batch_request.bind(move |event| {
        let uploads = &mut event.items[0].uploads;
        fields
            .lock()
            .unwrap()
            .extend(uploads.iter().map(|upload| upload.field.clone()));
        uploads.reverse();
        let replaced = uploads
            .iter_mut()
            .find(|upload| upload.name.starts_with("first"))
            .expect("first.txt is staged");
        replaced
            .set_bytes(REPLACED)
            .expect("stage replacement bytes");
        fields
            .lock()
            .unwrap()
            .extend(uploads.iter().map(|upload| upload.field.clone()));
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let payload = json!({
        "requests": [{
            "method": "POST",
            "url": "/api/collections/batch_hooked/records",
            "body": {"title": "field-preserved"},
        }]
    });
    let multipart = upload_item_body(
        BOUNDARY,
        &payload,
        &[
            ("first.txt", b"first file\n"),
            ("second.txt", b"second file\n"),
        ],
    );

    let (status, body) = send(
        &app,
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![
            Some("files".to_owned()),
            Some("files".to_owned()),
            Some("files".to_owned()),
            Some("files".to_owned()),
        ],
        "the descriptors carry the field before and after the rewrite: {seen:?}"
    );

    let record_id = body[0]["body"]["id"].as_str().expect("record id");
    let files = body[0]["body"]["files"].as_array().expect("files array");
    assert_eq!(
        files.len(),
        2,
        "both rewritten uploads stay in the record's `files` field: {body}"
    );
    let second = files[0].as_str().expect("second file name");
    let first = files[1].as_str().expect("first file name");
    assert!(
        second.starts_with("second_") && first.starts_with("first_"),
        "the rewrite still submits in descriptor order: {files:?}"
    );

    let (status, _length, bytes) = get_file(
        &app,
        &format!("/api/files/batch_hooked/{record_id}/{first}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "download response");
    assert_eq!(
        bytes, REPLACED,
        "the replaced bytes are stored in the same multipart field"
    );
}

#[tokio::test]
async fn hook_can_reorder_staged_uploads() {
    const BOUNDARY: &str = "ferrobasebatchuploadorder";
    let (mut app, _db_path) = test_app("upload-order", None).await;
    app.hooks_mut().on_batch_request.bind(|event| {
        event.items[0].uploads.reverse();
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let payload = json!({
        "requests": [{
            "method": "POST",
            "url": "/api/collections/batch_hooked/records",
            "body": {"title": "reordered"},
        }]
    });
    let multipart = upload_item_body(
        BOUNDARY,
        &payload,
        &[
            ("first.txt", b"first file\n"),
            ("second.txt", b"second file\n"),
        ],
    );

    let (status, body) = send(
        &app,
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let files = body[0]["body"]["files"].as_array().expect("files array");
    assert_eq!(files.len(), 2, "reordering keeps both files: {body}");
    let first = files[0].as_str().expect("first file name");
    let second = files[1].as_str().expect("second file name");
    assert!(
        first.starts_with("second_"),
        "the sub-request submits the files in descriptor order: {first}"
    );
    assert!(
        second.starts_with("first_"),
        "the sub-request submits the files in descriptor order: {second}"
    );
}

/// A handler may replace the bytes of a staged upload: the sub-request stores
/// the new content under the same name and the descriptor's `size` tracks the
/// replacement (PocketBase's mutable `*filesystem.File`).
#[tokio::test]
async fn hook_can_replace_staged_upload_bytes() {
    const BOUNDARY: &str = "ferrobasebatchuploadreplace";
    const ORIGINAL: &[u8] = b"original photo\n";
    const REPLACED: &[u8] = b"replaced payload\n";
    let (mut app, _db_path) = test_app("upload-replace", None).await;
    let sizes: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&sizes);
    app.hooks_mut().on_batch_request.bind(move |event| {
        let upload = &mut event.items[0].uploads[0];
        let before = upload.size;
        upload.set_bytes(REPLACED).expect("stage replacement bytes");
        seen.lock().unwrap().push((before, upload.size));
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let payload = json!({
        "requests": [{
            "method": "POST",
            "url": "/api/collections/batch_hooked/records",
            "body": {"title": "replaced"},
        }]
    });
    let multipart = upload_item_body(BOUNDARY, &payload, &[("photo.txt", ORIGINAL)]);

    let (status, body) = send(
        &app,
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body[0]["status"], json!(200), "response: {body}");

    let seen = sizes.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![(ORIGINAL.len() as u64, REPLACED.len() as u64)],
        "set_bytes updates the descriptor size: {seen:?}"
    );

    let record_id = body[0]["body"]["id"].as_str().expect("record id");
    let files = body[0]["body"]["files"].as_array().expect("files array");
    assert_eq!(
        files.len(),
        1,
        "the replaced upload is still submitted: {body}"
    );
    let name = files[0].as_str().expect("file name");
    assert!(
        name.starts_with("photo_"),
        "the replacement keeps the staged name: {name}"
    );

    let (status, length, bytes) =
        get_file(&app, &format!("/api/files/batch_hooked/{record_id}/{name}")).await;
    assert_eq!(status, StatusCode::OK, "download response");
    assert_eq!(
        length,
        Some(REPLACED.len()),
        "the stored file size is the replacement length"
    );
    assert_eq!(
        bytes, REPLACED,
        "the stored file content is the replacement"
    );
}

/// Replacing one upload's bytes does not disturb the drop semantics for the
/// other descriptors of the same item.
#[tokio::test]
async fn replacing_one_upload_keeps_drop_semantics_for_the_others() {
    const BOUNDARY: &str = "ferrobasebatchuploadreplacemix";
    const REPLACED: &[u8] = b"keep replaced\n";
    let (mut app, _db_path) = test_app("upload-replace-mix", None).await;
    app.hooks_mut().on_batch_request.bind(|event| {
        let uploads = &mut event.items[0].uploads;
        let kept = uploads
            .iter_mut()
            .find(|upload| upload.name.starts_with("keep"))
            .expect("keep.txt is staged");
        kept.set_bytes(REPLACED).expect("stage replacement bytes");
        uploads.retain(|upload| !upload.name.starts_with("drop"));
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let payload = json!({
        "requests": [{
            "method": "POST",
            "url": "/api/collections/batch_hooked/records",
            "body": {"title": "replaced and dropped"},
        }]
    });
    let multipart = upload_item_body(
        BOUNDARY,
        &payload,
        &[("keep.txt", b"keep original\n"), ("drop.txt", b"drop me\n")],
    );

    let (status, body) = send(
        &app,
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        multipart,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");

    let record_id = body[0]["body"]["id"].as_str().expect("record id");
    let files = body[0]["body"]["files"].as_array().expect("files array");
    assert_eq!(
        files.len(),
        1,
        "only the replaced, kept descriptor is submitted: {body}"
    );
    let name = files[0].as_str().expect("file name");
    assert!(
        name.starts_with("keep_"),
        "the kept upload survives the drop: {name}"
    );

    let (status, length, bytes) =
        get_file(&app, &format!("/api/files/batch_hooked/{record_id}/{name}")).await;
    assert_eq!(status, StatusCode::OK, "download response");
    assert_eq!(length, Some(REPLACED.len()));
    assert_eq!(bytes, REPLACED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_hook_fires_once_even_when_the_transaction_is_replayed() {
    let (mut app, db_path) = test_app("replay", Some(TEST_BUSY_TIMEOUT)).await;
    let fired = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&fired);
    app.hooks_mut().on_batch_request.bind(move |event| {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    // Hold the write lock so the first attempt fails with SQLITE_BUSY and the
    // batch-level retry loop replays the transaction.
    let holder = Connection::open(&db_path).expect("open external connection");
    holder
        .busy_timeout(Duration::from_millis(0))
        .expect("external busy timeout");
    holder
        .execute_batch("BEGIN IMMEDIATE")
        .expect("external writer takes the lock");

    let request_app = Arc::clone(&app);
    let request = tokio::spawn(async move {
        send(
            &request_app,
            "application/json",
            batch_json(json!([create_item("replayed")])),
        )
        .await
    });
    tokio::time::sleep(TRANSIENT_LOCK).await;
    holder
        .execute_batch("COMMIT")
        .expect("external writer releases the lock");

    let (status, body) = tokio::time::timeout(Duration::from_secs(30), request)
        .await
        .expect("request finishes after the lock is released")
        .expect("request task");
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(
        fired.load(Ordering::SeqCst),
        1,
        "a replayed batch transaction must not fire OnBatchRequest again"
    );
    assert_eq!(list_titles(&app).await, vec!["replayed".to_owned()]);
}

/// A typed `Error::Api` from the batch hook keeps its status/message/data.
#[tokio::test]
async fn batch_hook_typed_error_is_verbatim() {
    let (mut app, _db_path) = test_app("typed", None).await;
    app.hooks_mut()
        .on_batch_request
        .bind(|_| Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "batch"}))) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        "application/json",
        batch_json(json!([create_item("one")])),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["status"], 403);
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "batch"}));
    assert!(
        list_titles(&app).await.is_empty(),
        "the aborted batch must not run any sub-request"
    );
}
