//! Record-file wiring through the S3 object store.
//!
//! These tests exercise the full HTTP path against an in-process mock S3
//! server: multipart record create (object `PUT`), file serving (`GET`), lazy
//! thumbnails (thumb `PUT` + `GET`), record delete (`ListObjectsV2` +
//! `DELETE`), and settings toggles replacing the cached storage backend.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode, header};
use ferrobase_core::App;
use ferrobase_schema::{Collection, Field};
use http_body::Body as _;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::s3_mock::MemoryS3;

const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

struct TestServer {
    app: Arc<App>,
    router: axum::Router,
    data_dir: std::path::PathBuf,
}

async fn test_server() -> TestServer {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let data_dir = std::env::temp_dir().join(format!(
        "ferrobase-api-s3-wire-{}-{}-{id}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let config = ferrobase_core::Config::new(&data_dir, "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap");

    let mut collection = Collection::new_base("s3_files");
    collection.add_field(Field::text("title"));
    collection.add_field(Field::file("file", 0));
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");

    let app = Arc::new(app);
    TestServer {
        router: crate::router::router(Arc::clone(&app)),
        app,
        data_dir,
    }
}

async fn enable_s3(app: &App, endpoint: &str) {
    let mut settings = app.settings().as_ref().clone();
    settings.s3 = ferrobase_core::S3Config {
        enabled: true,
        bucket: "test-bucket".to_owned(),
        region: "us-east-1".to_owned(),
        endpoint: endpoint.to_owned(),
        access_key: "key".to_owned(),
        secret: "secret".to_owned(),
        force_path_style: true,
    };
    app.save_settings(settings).await.expect("enable S3");
}

async fn disable_s3(app: &App) {
    let mut settings = app.settings().as_ref().clone();
    settings.s3.enabled = false;
    app.save_settings(settings).await.expect("disable S3");
}

fn multipart_body(fields: &[(&str, &str)], files: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let boundary = "ferrobase-s3-boundary";
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    for (name, filename, content) in files {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

fn record_request(method: &str, uri: &str, body: Option<Vec<u8>>) -> HttpRequest<Body> {
    let mut builder = HttpRequest::builder().method(method).uri(uri);
    if let Some(_body) = body.as_ref() {
        builder = builder.header(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=ferrobase-s3-boundary",
        );
    }
    builder
        .body(body.map(Body::from).unwrap_or_else(Body::empty))
        .unwrap()
}

async fn send(router: &axum::Router, request: HttpRequest<Body>) -> (StatusCode, Vec<u8>) {
    let response = router.clone().oneshot(request).await.expect("request");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}

async fn create_record(
    router: &axum::Router,
    title: &str,
    filename: &str,
    bytes: &[u8],
) -> (Value, String) {
    let body = multipart_body(&[("title", title)], &[("file", filename, bytes)]);
    let (status, raw) = send(
        router,
        record_request("POST", "/api/collections/s3_files/records", Some(body)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&raw));
    let value: Value = serde_json::from_slice(&raw).expect("json body");
    let filename = value["file"].as_str().expect("stored file name").to_owned();
    (value, filename)
}

fn record_key(collection_id: &str, record_id: &str, filename: &str) -> String {
    format!("{collection_id}/{record_id}/{filename}")
}

#[tokio::test]
async fn record_files_use_s3_and_settings_toggle_rebuilds_the_store() {
    let server_a = MemoryS3::start().await;
    let test = test_server().await;
    enable_s3(&test.app, server_a.endpoint()).await;

    let collection = test.app.collection("s3_files").expect("collection");
    let collection_id = collection.id.clone();

    // --- create: multipart upload becomes one signed PUT ------------------
    let (record, filename) = create_record(&test.router, "first", "pic.png", PNG_1X1).await;
    let record_id = record["id"].as_str().expect("record id").to_owned();
    let key = record_key(&collection_id, &record_id, &filename);
    assert!(key.starts_with(&format!("{collection_id}/{record_id}/pic_")));
    let object = server_a.object(&key).expect("uploaded object");
    assert_eq!(object.data, PNG_1X1);
    assert_eq!(object.content_type, "image/png");
    assert!(
        server_a
            .requests()
            .iter()
            .any(|request| request.method == "PUT" && request.path().ends_with(&key)),
        "the upload must be a signed S3 PUT: {:?}",
        server_a.requests()
    );

    // --- serve the original from S3 --------------------------------------
    let uri = format!("/api/files/s3_files/{record_id}/{filename}");
    let requests_before = server_a.requests().len();
    let (status, bytes) = send(&test.router, record_request("GET", &uri, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, PNG_1X1);
    let plain_download: Vec<_> = server_a
        .requests()
        .into_iter()
        .skip(requests_before)
        .collect();
    assert_eq!(
        plain_download.len(),
        1,
        "a plain download must be a single GET like Go: {plain_download:?}"
    );
    assert_eq!(plain_download[0].method, "GET");
    assert!(plain_download[0].path().ends_with(&key));

    // A HEAD download resolves metadata without reading the object: one HEAD,
    // never a body-carrying GET.
    let requests_before = server_a.requests().len();
    let (status, bytes) = send(&test.router, record_request("HEAD", &uri, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(bytes.is_empty());
    let head_requests: Vec<_> = server_a
        .requests()
        .into_iter()
        .skip(requests_before)
        .collect();
    assert_eq!(
        head_requests.len(),
        1,
        "HEAD must not fetch the body: {head_requests:?}"
    );
    assert_eq!(head_requests[0].method, "HEAD");

    // --- thumbnails live in the same object store (Go's filesystem) ------
    let thumb_uri = format!("{uri}?thumb=100x100");
    let (status, thumb_bytes) = send(&test.router, record_request("GET", &thumb_uri, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!thumb_bytes.is_empty());
    let thumb_key = format!("{collection_id}/{record_id}/thumbs_{filename}/100x100_{filename}");
    let thumb_object = server_a.object(&thumb_key).expect("thumb object");
    assert_eq!(thumb_bytes, thumb_object.data);
    assert_eq!(thumb_object.content_type, "image/png");
    assert!(
        server_a
            .requests()
            .iter()
            .any(|request| request.method == "PUT" && request.path().ends_with(&thumb_key)),
        "the thumbnail must be PUT into the S3 bucket"
    );

    // --- deleting the record removes the whole S3 prefix -----------------
    let delete_uri = format!("/api/collections/s3_files/records/{record_id}");
    let (status, _) = send(&test.router, record_request("DELETE", &delete_uri, None)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        server_a
            .keys()
            .iter()
            .all(|key| !key.starts_with(&format!("{collection_id}/{record_id}/"))),
        "record files and thumbnails must be deleted: {:?}",
        server_a.keys()
    );
    assert!(
        server_a
            .requests()
            .iter()
            .any(|request| request.method == "GET" && request.query().contains("list-type=2")),
        "delete_record_dir must list the prefix before deleting"
    );

    // --- a new settings snapshot points the handlers at a new bucket ------
    let server_b = MemoryS3::start().await;
    enable_s3(&test.app, server_b.endpoint()).await;
    let (record_b, filename_b) = create_record(&test.router, "second", "pic.png", PNG_1X1).await;
    let record_b_id = record_b["id"].as_str().expect("record id").to_owned();
    let key_b = record_key(&collection_id, &record_b_id, &filename_b);
    assert!(
        server_b.object(&key_b).is_some(),
        "save_settings must invalidate the cached S3 store"
    );
    assert!(
        server_a.object(&key_b).is_none(),
        "the previous endpoint must not receive new uploads"
    );

    // --- disabling S3 falls back to local storage -------------------------
    let requests_before = server_b.request_count();
    disable_s3(&test.app).await;
    let (record_c, filename_c) = create_record(&test.router, "third", "pic.png", PNG_1X1).await;
    let record_c_id = record_c["id"].as_str().expect("record id").to_owned();
    let local_path = test
        .data_dir
        .join("storage")
        .join(&collection_id)
        .join(&record_c_id)
        .join(&filename_c);
    assert!(
        local_path.is_file(),
        "disabling S3 must write through local storage: {}",
        local_path.display()
    );
    assert_eq!(
        server_b.request_count(),
        requests_before,
        "no S3 request may be made while S3 is disabled"
    );

    let (status, bytes) = send(
        &test.router,
        record_request(
            "GET",
            &format!("/api/files/s3_files/{record_c_id}/{filename_c}"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, PNG_1X1);

    let _ = std::fs::remove_dir_all(&test.data_dir);
}

#[tokio::test]
async fn invalid_s3_configuration_reports_a_server_error() {
    let test = test_server().await;
    let mut settings = test.app.settings().as_ref().clone();
    settings.s3 = ferrobase_core::S3Config {
        enabled: true,
        bucket: String::new(),
        region: "us-east-1".to_owned(),
        endpoint: "http://127.0.0.1:1".to_owned(),
        access_key: "key".to_owned(),
        secret: "secret".to_owned(),
        force_path_style: true,
    };
    // Persist the invalid config directly (an editable settings row can hold a
    // legacy/broken S3 config; only the API save validates it), then reload it
    // into the live snapshot exactly like a restart would.
    settings
        .save(test.app.db(), &test.app.config().settings_encryption())
        .await
        .expect("persist invalid settings");
    test.app.reload_settings().await.expect("reload settings");

    let body = multipart_body(&[("title", "broken")], &[("file", "pic.png", PNG_1X1)]);
    let (status, raw) = send(
        &test.router,
        record_request("POST", "/api/collections/s3_files/records", Some(body)),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let value: Value = serde_json::from_slice(&raw).expect("json body");
    assert_eq!(value["message"], json!("Failed to save file."));

    // Downloading a record file with a broken S3 configuration is Go's
    // "Filesystem initialization failure." 500, not a 404.
    let sql = "INSERT INTO `s3_files` (`id`, `title`, `file`) \
               VALUES ('rec_broken', '', 'pic_test.png')"
        .to_owned();
    test.app
        .db()
        .with_write(move |conn| {
            conn.execute(&sql, [])?;
            Ok(())
        })
        .await
        .expect("seed record");
    let (status, raw) = send(
        &test.router,
        record_request("GET", "/api/files/s3_files/rec_broken/pic_test.png", None),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let value: Value = serde_json::from_slice(&raw).expect("json body");
    assert_eq!(
        value["message"],
        json!("Filesystem initialization failure.")
    );

    let _ = std::fs::remove_dir_all(&test.data_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_s3_downloads_stream_and_ranges_start_at_the_offset() {
    const RECORD: &str = "rec_streamed_0001";
    const NAME: &str = "big.bin";
    const SIZE: usize = 8 * 1024 * 1024;

    let server = MemoryS3::start().await;
    let test = test_server().await;
    enable_s3(&test.app, server.endpoint()).await;
    let collection = test.app.collection("s3_files").expect("collection");
    let key = record_key(&collection.id, RECORD, NAME);

    // Seed an 8 MiB object with a single PUT: the in-process mock has no
    // multipart part support, so the standard 6 MiB threshold is raised.
    let data: Vec<u8> = (0..SIZE).map(|index| (index % 251) as u8).collect();
    let client = ferrobase_files::S3Client::new(ferrobase_files::S3Config {
        bucket: "test-bucket".to_owned(),
        region: "us-east-1".to_owned(),
        endpoint: server.endpoint().to_owned(),
        access_key: "key".to_owned(),
        secret_key: "secret".to_owned(),
        force_path_style: true,
    })
    .expect("s3 client")
    .with_multipart_part_size(32 * 1024 * 1024);
    client
        .put_object(
            &key,
            &data,
            &ferrobase_files::S3PutOptions::new("application/octet-stream"),
        )
        .await
        .expect("seed object");

    let sql =
        format!("INSERT INTO `s3_files` (`id`, `title`, `file`) VALUES ('{RECORD}', '', '{NAME}')");
    test.app
        .db()
        .with_write(move |conn| {
            conn.execute(&sql, [])?;
            Ok(())
        })
        .await
        .expect("seed record");

    let uri = format!("/api/files/s3_files/{RECORD}/{NAME}");

    // --- full GET: streamed body, exact bytes, one GET --------------------
    let before = server.request_count();
    let response = test
        .router
        .clone()
        .oneshot(record_request("GET", &uri, None))
        .await
        .expect("full download");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.body().size_hint().exact().is_none(),
        "an S3 download must be streamed instead of being buffered into one body"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.len(), SIZE);
    assert_eq!(&body[..], &data[..], "streamed bytes must be exact");
    let full: Vec<_> = server.requests().into_iter().skip(before).collect();
    assert_eq!(
        full.len(),
        1,
        "a plain S3 download must be a single GET like Go: {full:?}"
    );
    assert_eq!(full[0].method, "GET");
    assert_eq!(full[0].header("range"), None);

    // --- range GET: one ranged GET, no metadata HEAD first ----------------
    let before = server.request_count();
    let response = test
        .router
        .clone()
        .oneshot(
            HttpRequest::builder()
                .method("GET")
                .uri(&uri)
                .header(header::RANGE, "bytes=1048576-1048585")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("range download");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 1048576-1048585/8388608"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], &data[1048576..1048586]);
    let ranged: Vec<_> = server.requests().into_iter().skip(before).collect();
    assert_eq!(
        ranged.len(),
        1,
        "a range download must be a single ranged GET (no HEAD): {ranged:?}"
    );
    assert_eq!(ranged[0].method, "GET");
    assert_eq!(ranged[0].header("range"), Some("bytes=1048576-"));

    let _ = std::fs::remove_dir_all(&test.data_dir);
}

#[tokio::test]
async fn failed_s3_create_runs_go_file_field_cleanup() {
    use crate::s3_mock::{S3MockResponse, spawn_s3_mock};

    // Reject every upload with a 500 and answer the record-directory cleanup
    // calls the way S3 would: an empty ListObjectsV2 page and a 204 DELETE.
    let handler: crate::s3_mock::S3MockHandler =
        Arc::new(|request| match request.method.as_str() {
            "PUT" => S3MockResponse::new(
                500,
                "<Error><Code>InternalError</Code><Message>boom</Message></Error>",
            ),
            "GET" if request.query().contains("list-type=2") => S3MockResponse::new(
                200,
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
            ),
            "DELETE" => S3MockResponse::new(204, Vec::new()),
            other => S3MockResponse::new(400, format!("unexpected {other}")),
        });
    let server = spawn_s3_mock(handler).await;

    let test = test_server().await;
    enable_s3(&test.app, &server.endpoint).await;

    let body = multipart_body(&[("title", "fail")], &[("file", "pic.png", PNG_1X1)]);
    let (status, raw) = send(
        &test.router,
        record_request("POST", "/api/collections/s3_files/records", Some(body)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let value: Value = serde_json::from_slice(&raw).expect("json body");
    assert_eq!(value["message"], json!("Failed to create record."));

    // The collection has one file field, so Go's `AfterCreateError` cleanup is
    // one `ListObjectsV2` + `DELETE` pair for the record directory. Without it
    // the aborted upload would leave the directory prefix behind.
    let requests = server.requests.lock().unwrap().clone();
    let methods: Vec<&str> = requests
        .iter()
        .map(|request| request.method.as_str())
        .collect();
    assert_eq!(
        methods,
        vec!["PUT", "GET", "DELETE"],
        "a failed create must clean the record directory: {methods:?}"
    );
    assert!(requests[1].query().contains("list-type=2"));
    assert!(requests[1].query().contains("prefix="));
    let dir_key = requests[2].path().trim_start_matches("/test-bucket/");
    assert!(
        dir_key.starts_with("pbc_") || dir_key.starts_with('_') || !dir_key.contains('/'),
        "the cleanup must delete the record directory marker, got {dir_key:?}"
    );

    let _ = std::fs::remove_dir_all(&test.data_dir);
}
