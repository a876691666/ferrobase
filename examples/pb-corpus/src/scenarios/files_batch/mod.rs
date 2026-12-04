//! files-batch scenarios: the file-token/file-download hooks and `/api/batch`.
//!
//! Files and batch bodies are multipart, so these scenarios start
//! [`ferrobase_testkit::TestServer`] and send hand-built multipart bodies
//! through [`TestServer::request_raw`] — the same wire bytes PocketBase's
//! `mime/multipart` parser sees. The JSON batch path still goes through
//! [`TestApp::oneshot`].
//!
//! # Helpers
//!
//! [`multipart_body`] frames fields and file parts exactly like Go's
//! `multipart.Writer`; [`post_multipart`] sends one through the real router.
//! [`create_file_collection`] builds a base collection with a `files` file field
//! (maxSelect 3) for the upload scenarios, [`enable_batch`] turns the
//! `settings.batch` endpoint on (off by default), and [`register_user`] /
//! [`login_token`] seed the auth record the file-token scenario needs.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::boot_with_app;
use ferrobase_schema::{Collection, Field};
use ferrobase_testkit::{Reply, TestApp, TestServer};
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[path = "files-001.rs"]
pub mod files_001;
#[path = "files-003.rs"]
pub mod files_003;
#[path = "files-004.rs"]
pub mod files_004;
#[path = "files-005.rs"]
pub mod files_005;
#[path = "files-006.rs"]
pub mod files_006;
#[path = "files-007.rs"]
pub mod files_007;

// The 14 `provenance == "spec"` scenarios (manifest order).
#[path = "spec_files_001.rs"]
pub mod spec_files_001;
#[path = "spec_files_002.rs"]
pub mod spec_files_002;
#[path = "spec_files_003.rs"]
pub mod spec_files_003;
#[path = "spec_files_004.rs"]
pub mod spec_files_004;
#[path = "spec_files_005.rs"]
pub mod spec_files_005;
#[path = "spec_files_006.rs"]
pub mod spec_files_006;
#[path = "spec_files_007.rs"]
pub mod spec_files_007;
#[path = "spec_files_008.rs"]
pub mod spec_files_008;
#[path = "spec_files_009.rs"]
pub mod spec_files_009;
#[path = "spec_files_010.rs"]
pub mod spec_files_010;
#[path = "spec_files_011.rs"]
pub mod spec_files_011;
#[path = "spec_files_012.rs"]
pub mod spec_files_012;
#[path = "spec_files_013.rs"]
pub mod spec_files_013;
#[path = "spec_files_014.rs"]
pub mod spec_files_014;

/// Password the seeded `users` records use.
pub(super) const PASSWORD: &str = "corpus-secret-123";

/// Starts the real router on an ephemeral loopback port.
pub(super) async fn start_server(app: &TestApp) -> TestServer {
    TestServer::start(app)
        .await
        .expect("start the pb-corpus files test server")
}

/// Frames a `multipart/form-data` body like Go's `multipart.Writer`.
pub(super) fn multipart_body(
    boundary: &str,
    fields: &[(&str, &str)],
    files: &[(&str, &str, &[u8])],
) -> Vec<u8> {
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

/// Sends one multipart request through the loopback server.
pub(super) async fn post_multipart(
    server: &TestServer,
    path: &str,
    boundary: &str,
    fields: &[(&str, &str)],
    files: &[(&str, &str, &[u8])],
    token: Option<&str>,
) -> Reply {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
            .expect("multipart content type"),
    );
    if let Some(token) = token {
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(token).expect("auth token is a valid header value"),
        );
    }
    server
        .request_raw(
            Method::POST,
            path,
            Some(multipart_body(boundary, fields, files)),
            headers,
        )
        .await
}

/// Creates a public base collection holding `title` plus a multi-file `files`
/// field (PocketBase's file field with `maxSelect: 3`).
pub(super) async fn create_file_collection(app: &TestApp, name: &str) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    collection.add_field(Field::text("title").with_required(true));
    collection.add_field(Field::file("files", 0).with_option("maxSelect", json!(3)));
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the pb-corpus file collection");
    app.app()
        .collection(name)
        .expect("the saved file collection is cached")
}

/// Enables `settings.batch` (PocketBase ships it enabled; the Ferrobase default
/// is off, so a scenario that exercises `/api/batch` turns it on explicitly).
pub(super) async fn enable_batch(app: &TestApp) {
    let mut settings = (*app.app().settings()).clone();
    settings.batch.enabled = true;
    settings.batch.max_requests = 50;
    app.app()
        .save_settings(settings)
        .await
        .expect("enable the batch endpoint");
}

/// Registers a `users` record through the real signup endpoint and returns its
/// id.
pub(super) async fn register_user(app: &TestApp, email: &str) -> String {
    let reply = crate::post_json(
        app,
        "/api/collections/users/records",
        json!({
            "email": email,
            "password": PASSWORD,
            "passwordConfirm": PASSWORD,
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "signup response: {}", reply.text());
    reply.json()["id"]
        .as_str()
        .expect("signup response carries the record id")
        .to_owned()
}

/// Logs a `users` record in and returns its auth token.
pub(super) async fn login_token(app: &TestApp, email: &str) -> String {
    let reply = crate::post_json(
        app,
        "/api/collections/users/auth-with-password",
        json!({ "identity": email, "password": PASSWORD }),
    )
    .await;
    assert_eq!(reply.status, 200, "login response: {}", reply.text());
    reply.json()["token"]
        .as_str()
        .expect("login response carries the token")
        .to_owned()
}

/// Counts the rows of `collection` through the pooled database handle.
pub(super) async fn count_rows(app: &TestApp, collection: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM `{collection}`");
    app.app()
        .db()
        .with_conn(move |conn| conn.query_row(&sql, [], |row| row.get(0)))
        .await
        .expect("count the collection rows")
}

/// Asserts the PocketBase envelope shape.
pub(super) fn assert_envelope(reply: &Reply, status: u16, message: &str) {
    assert_eq!(reply.status, status, "response body: {}", reply.text());
    let body: Value = reply.json();
    assert_eq!(body["status"], json!(status));
    assert_eq!(body["message"], json!(message));
    assert_eq!(body["data"], json!({}));
}

// ---------------------------------------------------------------------------
// Fixtures shared by the spec scenarios
// ---------------------------------------------------------------------------

/// 8x8 PNG used by the serving-header and protected-file scenarios.
pub(super) const PNG_8X8: &[u8] = include_bytes!("fixtures/tiny.png");
/// 400x300 baseline JPEG used by the thumbnail scenarios.
pub(super) const JPEG_400X300: &[u8] = include_bytes!("fixtures/photo_400x300.jpg");
/// The first bytes of [`JPEG_400X300`]: detects as `image/jpeg`, fails to decode.
pub(super) const CORRUPT_JPEG: &[u8] = include_bytes!("fixtures/corrupt_photo.jpg");
/// 8x8 GIF89a used by the "a GIF stays a GIF" thumbnail scenario.
pub(super) const GIF_8X8: &[u8] = include_bytes!("fixtures/tiny.gif");

/// Width/height of a JPEG, read from its first SOF marker.
///
/// The package has no image decoder, so a scenario asserts dimensions from the
/// header rather than decoding pixels — the same numbers a browser reports.
pub(super) fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut index = 2;
    while index + 8 < bytes.len() {
        if bytes[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = bytes[index + 1];
        index += 2;
        // Standalone markers carry no length segment.
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([bytes[index], bytes[index + 1]]));
        if length < 2 {
            return None;
        }
        let is_sof = (0xC0..=0xC3).contains(&marker)
            || (0xC5..=0xC7).contains(&marker)
            || (0xC9..=0xCB).contains(&marker)
            || (0xCD..=0xCF).contains(&marker);
        if is_sof {
            let height = u32::from(u16::from_be_bytes([bytes[index + 3], bytes[index + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[index + 5], bytes[index + 6]]));
            return Some((width, height));
        }
        index += length;
    }
    None
}

/// Width/height of a GIF, read from its logical screen descriptor.
pub(super) fn gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 || !bytes.starts_with(b"GIF") {
        return None;
    }
    Some((
        u32::from(u16::from_le_bytes([bytes[6], bytes[7]])),
        u32::from(u16::from_le_bytes([bytes[8], bytes[9]])),
    ))
}

/// Decodes a JWT payload (unpadded base64url + JSON).
pub(super) fn jwt_payload(token: &str) -> Value {
    let payload = token
        .split('.')
        .nth(1)
        .unwrap_or_else(|| panic!("token has a payload segment: {token:?}"));
    let bytes = base64url_decode(payload);
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("the JWT payload is JSON: {error}"))
}

/// Decodes unpadded base64url (the JWT alphabet).
fn base64url_decode(input: &str) -> Vec<u8> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }

    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut accumulator: u32 = 0;
    let mut bits = 0;
    for byte in input.bytes() {
        if byte == b'=' {
            break;
        }
        let Some(value) = value(byte) else {
            panic!("invalid base64url byte in a JWT payload: {byte}");
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((accumulator >> bits) & 0xff).expect("a byte"));
        }
    }
    out
}

/// Builds the `Authorization` header PocketBase expects (raw token, no scheme).
pub(super) fn bearer(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(token).expect("auth token is a valid header value"),
    );
    headers
}

/// Sends an authorized JSON `POST` through the in-process router.
pub(super) async fn post_json_authorized(
    app: &TestApp,
    path: &str,
    body: Value,
    token: &str,
) -> Reply {
    app.oneshot(Method::POST, path, Some(body), bearer(token))
        .await
}

/// Uploads one record with a multipart body and returns the endpoint reply.
pub(super) async fn upload_record(
    server: &TestServer,
    collection: &str,
    fields: &[(&str, &str)],
    field: &str,
    filename: &str,
    bytes: &[u8],
    token: Option<&str>,
) -> Reply {
    post_multipart(
        server,
        &format!("/api/collections/{collection}/records"),
        "pb-corpus-files-boundary",
        fields,
        &[(field, filename, bytes)],
        token,
    )
    .await
}

/// Saves a public base collection whose fields are `fields`.
async fn save_public_collection(app: &TestApp, mut collection: Collection) -> Arc<Collection> {
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    let name = collection.name.clone();
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the pb-corpus collection");
    app.app()
        .collection(&name)
        .expect("the saved collection is cached")
}

/// Creates a public base collection with `title` plus `file_field`.
pub(super) async fn create_uploads_collection(
    app: &TestApp,
    name: &str,
    file_field: Field,
) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    collection.add_field(Field::text("title"));
    collection.add_field(file_field);
    save_public_collection(app, collection).await
}

/// Creates a public base collection with a `public` boolean, `title` and a
/// `protected` file field. `view_rule` is evaluated with the file-token auth.
pub(super) async fn create_protected_collection(
    app: &TestApp,
    name: &str,
    view_rule: &str,
) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    collection.add_field(Field::text("title"));
    collection.add_field(Field::bool("public"));
    collection.add_field(Field::file("doc", 0).with_option("protected", json!(true)));
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(view_rule.to_owned());
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the protected collection");
    app.app()
        .collection(name)
        .expect("the saved protected collection is cached")
}

/// Creates a public collection whose `title` has a UNIQUE index, so a duplicate
/// value reproduces PocketBase's `validation_not_unique`.
pub(super) async fn create_unique_collection(app: &TestApp, name: &str) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    collection.add_field(Field::text("title").with_required(true));
    collection.add_index(&format!("idx_{name}_title"), true, "`title`", "");
    save_public_collection(app, collection).await
}

/// Enables/disables `settings.batch` and sets its request cap.
pub(super) async fn configure_batch(app: &TestApp, enabled: bool, max_requests: i64) {
    let mut settings = (*app.app().settings()).clone();
    settings.batch.enabled = enabled;
    settings.batch.max_requests = max_requests;
    app.app()
        .save_settings(settings)
        .await
        .expect("configure the batch endpoint");
}

/// Restricts superuser requests to `ips` (PocketBase's `superuserIPs`).
pub(super) async fn restrict_superuser_ips(app: &TestApp, ips: &[&str]) {
    let mut settings = (*app.app().settings()).clone();
    settings.superuser_ips = ips.iter().map(|ip| (*ip).to_owned()).collect();
    app.app()
        .save_settings(settings)
        .await
        .expect("restrict the superuser IPs");
}

/// Seeds a `_superusers` record whose password the auth endpoint accepts.
///
/// The package has no `ferrobase-auth` dependency, so a throwaway `users`
/// signup produces the bcrypt hash that is copied into the superuser row (both
/// collections store the same column format).
pub(super) async fn seed_superuser(app: &TestApp, email: &str) {
    let seed_email = format!("hash-source-{email}");
    let reply = crate::post_json(
        app,
        "/api/collections/users/records",
        json!({
            "email": seed_email,
            "password": PASSWORD,
            "passwordConfirm": PASSWORD,
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "hash-source signup: {}", reply.text());
    let lookup = seed_email.clone();
    let hash = app
        .app()
        .db()
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT password FROM users WHERE email = ?1",
                [lookup],
                |row| row.get::<_, String>(0),
            )
        })
        .await
        .expect("read the seeded users password hash");
    assert!(
        hash.starts_with("$2"),
        "the signup pipeline stored a bcrypt hash, got {hash:?}"
    );

    let email = email.to_owned();
    app.app()
        .db()
        .with_write(move |conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES ('sucorpus0000001', ?1, ?2, ?3, 0, 1,
                         '2026-01-01 00:00:00.000Z', '2026-01-01 00:00:00.000Z')",
                [
                    hash,
                    "superuser-token-key-0000000000000000000000000001".to_owned(),
                    email,
                ],
            )?;
            Ok(())
        })
        .await
        .expect("seed the superuser row");
}

// ---------------------------------------------------------------------------
// Minimal in-process S3 endpoint
// ---------------------------------------------------------------------------

/// One object stored by [`MockS3`].
struct MockObject {
    bytes: Vec<u8>,
    content_type: String,
}

/// A minimal path-style S3 endpoint for the storage-via-S3 scenario.
///
/// It speaks enough HTTP for the record-file flow — `PUT`/`GET`/`HEAD`/`DELETE`
/// and the `ListObjectsV2` paging used when a record directory is deleted — and
/// keeps the objects in memory so a scenario can assert the exact key layout
/// (`{collectionId}/{recordId}/{filename}` and `thumbs_<filename>/...`).
pub(super) struct MockS3 {
    endpoint: String,
    objects: Arc<Mutex<BTreeMap<String, MockObject>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockS3 {
    /// Binds an ephemeral loopback port and starts serving.
    pub(super) async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind the mock S3 listener");
        let endpoint = format!(
            "http://{}",
            listener.local_addr().expect("the mock S3 address")
        );
        let objects: Arc<Mutex<BTreeMap<String, MockObject>>> = Arc::default();
        let shared = Arc::clone(&objects);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let objects = Arc::clone(&shared);
                tokio::spawn(async move {
                    let Some(request) = read_mock_request(&mut socket).await else {
                        return;
                    };
                    let response = respond_mock_s3(&request, &objects);
                    let _ = socket.write_all(&response).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            endpoint,
            objects,
            handle,
        }
    }

    /// Base URL the S3 client should target.
    pub(super) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Returns the stored bytes for `key`.
    pub(super) fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .expect("mock S3 objects")
            .get(key)
            .map(|object| object.bytes.clone())
    }

    /// Returns the stored content type for `key`.
    pub(super) fn content_type(&self, key: &str) -> Option<String> {
        self.objects
            .lock()
            .expect("mock S3 objects")
            .get(key)
            .map(|object| object.content_type.clone())
    }

    /// Stored keys, sorted.
    pub(super) fn keys(&self) -> Vec<String> {
        self.objects
            .lock()
            .expect("mock S3 objects")
            .keys()
            .cloned()
            .collect()
    }
}

impl Drop for MockS3 {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Enables record-file storage on S3 through the real settings pipeline.
pub(super) async fn enable_s3(app: &TestApp, endpoint: &str) {
    let mut settings = (*app.app().settings()).clone();
    settings.s3 = ferrobase_core::S3Config {
        enabled: true,
        bucket: "corpus-bucket".to_owned(),
        region: "us-east-1".to_owned(),
        endpoint: endpoint.to_owned(),
        access_key: "corpus-key".to_owned(),
        secret: "corpus-secret".to_owned(),
        force_path_style: true,
    };
    app.app()
        .save_settings(settings)
        .await
        .expect("enable S3 storage");
}

struct MockRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn read_mock_request(socket: &mut tokio::net::TcpStream) -> Option<MockRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 1024 * 1024 {
            return None;
        }
    };
    let head = std::str::from_utf8(&buffer[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_owned();
    let target = request_line.next()?.to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if headers
        .get("expect")
        .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
    {
        socket
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .ok()?;
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(MockRequest {
        method,
        target,
        headers,
        body,
    })
}

fn respond_mock_s3(
    request: &MockRequest,
    objects: &Mutex<BTreeMap<String, MockObject>>,
) -> Vec<u8> {
    let (path, query) = request
        .target
        .split_once('?')
        .map_or((request.target.as_str(), ""), |(path, query)| (path, query));
    let key = path
        .trim_start_matches('/')
        .split_once('/')
        .map(|(_, key)| key.to_owned())
        .unwrap_or_default();

    match request.method.as_str() {
        "PUT" => {
            let content_type = request
                .headers
                .get("content-type")
                .cloned()
                .unwrap_or_else(|| "application/octet-stream".to_owned());
            objects.lock().expect("mock S3 objects").insert(
                key,
                MockObject {
                    bytes: request.body.clone(),
                    content_type,
                },
            );
            mock_http_response(200, &[], b"")
        }
        "GET" if query.contains("list-type=2") => {
            let prefix = query_parameter(query, "prefix");
            let mut xml = String::from(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListBucketResult><IsTruncated>false</IsTruncated>",
            );
            let objects = objects.lock().expect("mock S3 objects");
            for (key, object) in objects.iter().filter(|(key, _)| key.starts_with(&prefix)) {
                xml.push_str(&format!(
                    "<Contents><Key>{}</Key><Size>{}</Size>\
                     <LastModified>2024-01-01T00:00:00.000Z</LastModified></Contents>",
                    xml_escape(key),
                    object.bytes.len()
                ));
            }
            xml.push_str("</ListBucketResult>");
            mock_http_response(
                200,
                &[("content-type", "application/xml".to_owned())],
                xml.as_bytes(),
            )
        }
        "GET" => match objects.lock().expect("mock S3 objects").get(&key) {
            Some(object) => mock_http_response(
                200,
                &[
                    ("content-type", object.content_type.clone()),
                    ("last-modified", MOCK_LAST_MODIFIED.to_owned()),
                ],
                &object.bytes,
            ),
            None => mock_not_found(),
        },
        "HEAD" => match objects.lock().expect("mock S3 objects").get(&key) {
            Some(object) => mock_http_response(
                200,
                &[
                    ("content-type", object.content_type.clone()),
                    ("last-modified", MOCK_LAST_MODIFIED.to_owned()),
                    ("content-length", object.bytes.len().to_string()),
                ],
                b"",
            ),
            None => mock_not_found(),
        },
        "DELETE" => {
            objects.lock().expect("mock S3 objects").remove(&key);
            mock_http_response(204, &[], b"")
        }
        _ => mock_http_response(400, &[], b""),
    }
}

const MOCK_LAST_MODIFIED: &str = "Wed, 21 Oct 2015 07:28:00 GMT";

fn mock_not_found() -> Vec<u8> {
    mock_http_response(
        404,
        &[("content-type", "application/xml".to_owned())],
        b"<Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>",
    )
}

fn mock_http_response(status: u16, headers: &[(&str, String)], body: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "OK",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\n");
    let mut has_length = false;
    for (name, value) in headers {
        has_length |= name.eq_ignore_ascii_case("content-length");
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !has_length {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut response = head.into_bytes();
    response.extend_from_slice(body);
    response
}

/// Reads one raw query parameter (`application/x-www-form-urlencoded`-style).
fn query_parameter(query: &str, name: &str) -> String {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| percent_decode(value))
        .unwrap_or_default()
}

/// Decodes `%XX` escapes from an S3 query value.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_digit(bytes[index + 1]);
            let low = hex_digit(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
