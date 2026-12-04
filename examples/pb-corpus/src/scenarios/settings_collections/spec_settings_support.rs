//! Shared harness for the settings/logs/backups spec scenarios.
//!
//! The scenarios in this directory drive the real router through the
//! superuser-authenticated [`Corpus`](super::Corpus) harness. A few endpoints
//! need infrastructure the in-process router cannot provide:
//!
//! * **SMTP** — [`RecordingSmtp`] is a scriptable ESMTP peer (the same wire
//!   conversation `ferrobase_jobs::mailer::SmtpMailer` produces), so a scenario
//!   can assert `EHLO`/`AUTH`/`MAIL FROM` without a network.
//! * **S3** — [`MockS3`] speaks the path-style subset the S3 client uses
//!   (`PUT`/`GET`/`HEAD`/`DELETE` and `ListObjectsV2`), keeping the uploaded
//!   objects in memory so the record-file flow can be inspected.
//! * **Logs** — [`seed_logs`] writes rows straight into the auxiliary database
//!   (`_logs`), which is the same table `/api/logs` reads.
//! * **Backups** — [`backup_dir`]/[`write_backup`] place archives in
//!   `pb_data/backups`, the local backups filesystem.
//!
//! [`multipart_body`]/[`post_multipart`] frame raw multipart/form-data bodies
//! for the loopback [`TestServer`], because the `TestApp::oneshot` helper only
//! sends JSON.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrobase_schema::{Collection, Field};
use ferrobase_testkit::{Reply, TestApp, TestServer};
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A valid 1x1 RGBA PNG (the same fixture the files tests use) so the record
/// file flow has a thumbnailable image.
pub(super) const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

/// A deterministic minimal ZIP archive (`x.txt`, empty) — the same bytes the
/// PocketBase v0.42.3 compat case uploads.
pub(super) const ZIP_BYTES: &[u8] = &[
    0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x78,
    0x2e, 0x74, 0x78, 0x74, 0x50, 0x4b, 0x01, 0x02, 0x14, 0x00, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x78, 0x2e, 0x74, 0x78, 0x74, 0x50, 0x4b, 0x05, 0x06, 0x00, 0x00, 0x00,
    0x00, 0x01, 0x00, 0x01, 0x00, 0x33, 0x00, 0x00, 0x00, 0x23, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// EC P-256 private key used by the Apple client-secret scenario (the fixture
/// the Go oracle vector was captured with).
pub(super) const APPLE_PRIVATE_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgunkpcZW/WUJ5cVt/
et3oAK9WRihOx8PD3Lr4li/VEvyhRANCAAS9y2xRutaHhhVJQMu6IXFILAddf6Ru
pEsKHh1y5Gd+bdN6qVuOG/4L3uxx40wR2VmzWrC7uNYiWB9TMjY9dorF
-----END PRIVATE KEY-----"#;

/// Starts the real router on an ephemeral loopback port.
pub(super) async fn start_server(app: &TestApp) -> TestServer {
    TestServer::start(app)
        .await
        .expect("start the pb-corpus settings test server")
}

/// Builds an `Authorization` header map for a loopback request.
pub(super) fn auth_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(token).expect("auth token is a valid header value"),
    );
    headers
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

/// Creates a public base collection with a `title` text field and a `files`
/// file field, so a record upload can be routed to the storage backend.
pub(super) async fn create_file_collection(app: &TestApp, name: &str) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    collection.add_field(Field::text("title"));
    collection.add_field(Field::file("files", 0));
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

/// One log row seeded straight into `pb_data/auxiliary.db`'s `_logs` table.
pub(super) struct LogSeed {
    /// Primary key (`r<...>` in PocketBase).
    pub(super) id: String,
    /// PocketBase's date layout (`YYYY-MM-DD HH:MM:SS.sssZ`).
    pub(super) created: String,
    /// Numeric level (`0` info, `8` error).
    pub(super) level: i64,
    /// Log message.
    pub(super) message: String,
    /// JSON `data` payload.
    pub(super) data: Value,
}

impl LogSeed {
    /// Builds one seed row.
    pub(super) fn new(
        id: impl Into<String>,
        created: impl Into<String>,
        level: i64,
        message: impl Into<String>,
        data: Value,
    ) -> Self {
        Self {
            id: id.into(),
            created: created.into(),
            level,
            message: message.into(),
            data,
        }
    }
}

/// Inserts `rows` into the auxiliary `_logs` table, creating the table first.
pub(super) async fn seed_logs(app: &TestApp, rows: &[LogSeed]) {
    let statements: Vec<String> = rows
        .iter()
        .map(|row| {
            format!(
                "INSERT INTO `_logs` (`id`, `created`, `level`, `message`, `data`) \
                 VALUES ({}, {}, {}, {}, {});",
                sql_string(&row.id),
                sql_string(&row.created),
                row.level,
                sql_string(&row.message),
                sql_string(&row.data.to_string()),
            )
        })
        .collect();
    app.app()
        .aux_db()
        .with_conn(move |conn| {
            ferrobase_jobs::logs::ensure_logs_table(conn)
                .expect("create the PocketBase-compatible _logs table");
            for statement in &statements {
                conn.execute(statement, [])?;
            }
            Ok(())
        })
        .await
        .expect("seed the auxiliary _logs rows");
}

/// Escapes one SQLite string literal.
fn sql_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The local backups directory the API manages (`pb_data/backups`).
pub(super) fn backup_dir(app: &TestApp) -> std::path::PathBuf {
    app.data_dir().join("backups")
}

/// Writes one archive into the local backups filesystem.
pub(super) fn write_backup(app: &TestApp, key: &str, bytes: &[u8]) {
    let dir = backup_dir(app);
    std::fs::create_dir_all(&dir).expect("create the local backups directory");
    std::fs::write(dir.join(key), bytes).expect("write the seeded backup archive");
}

/// A scriptable ESMTP peer that records the client's command lines.
pub(super) struct RecordingSmtp {
    port: u16,
    events: Arc<Mutex<Vec<String>>>,
    handle: tokio::task::JoinHandle<String>,
}

impl RecordingSmtp {
    /// Binds a loopback port and starts the peer, optionally advertising AUTH.
    pub(super) async fn start(advertise_auth: bool) -> Self {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the recording SMTP peer");
        let port = listener
            .local_addr()
            .expect("recording SMTP local address")
            .port();
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&events);
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept the SMTP client");
            let (reader, mut writer) = stream.into_split();
            writer
                .write_all(b"220 mock ESMTP\r\n")
                .await
                .expect("write the SMTP greeting");
            let mut reader = BufReader::new(reader);
            let mut data = String::new();

            loop {
                let mut line = String::new();
                if reader
                    .read_line(&mut line)
                    .await
                    .expect("read an SMTP command")
                    == 0
                {
                    return data;
                }
                let command = line.trim_end().to_string();
                recorded
                    .lock()
                    .expect("recording SMTP log")
                    .push(command.clone());
                let upper = command.to_ascii_uppercase();

                if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                    let capability = if advertise_auth {
                        "250-mock\r\n250-8BITMIME\r\n250 AUTH PLAIN LOGIN\r\n"
                    } else {
                        "250-mock\r\n250-8BITMIME\r\n250 OK\r\n"
                    };
                    writer
                        .write_all(capability.as_bytes())
                        .await
                        .expect("write the EHLO response");
                } else if upper.starts_with("AUTH") {
                    writer
                        .write_all(b"235 2.7.0 Authentication successful\r\n")
                        .await
                        .expect("write the AUTH response");
                } else if upper.starts_with("MAIL") || upper.starts_with("RCPT") {
                    writer
                        .write_all(b"250 OK\r\n")
                        .await
                        .expect("write the envelope response");
                } else if upper == "DATA" {
                    writer
                        .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                        .await
                        .expect("write the DATA response");
                    loop {
                        let mut data_line = String::new();
                        if reader
                            .read_line(&mut data_line)
                            .await
                            .expect("read the message body")
                            == 0
                        {
                            return data;
                        }
                        if data_line.trim_end() == "." {
                            break;
                        }
                        data.push_str(&data_line);
                    }
                    writer
                        .write_all(b"250 OK\r\n")
                        .await
                        .expect("write the message-accepted response");
                } else if upper == "QUIT" {
                    writer
                        .write_all(b"221 Bye\r\n")
                        .await
                        .expect("write the QUIT response");
                    return data;
                } else {
                    writer
                        .write_all(b"250 OK\r\n")
                        .await
                        .expect("write the SMTP fallback response");
                }
            }
        });
        Self {
            port,
            events,
            handle,
        }
    }

    /// The loopback port the peer is listening on.
    pub(super) fn port(&self) -> u16 {
        self.port
    }

    /// Waits for the conversation to finish and returns the recorded commands.
    pub(super) async fn finish(self) -> Vec<String> {
        let Self { events, handle, .. } = self;
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        events.lock().expect("recording SMTP log").clone()
    }
}

/// One object stored by [`MockS3`].
#[derive(Debug, Clone)]
struct MockObject {
    data: Vec<u8>,
    content_type: String,
}

/// A request the mock S3 endpoint received.
#[derive(Debug, Clone)]
struct MockRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

/// A canned response from the mock S3 endpoint.
struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockResponse {
    fn new(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
        }
    }

    fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }
}

/// A small stateful in-memory S3 bucket speaking the path-style HTTP subset the
/// `ferrobase_files::S3Client` uses.
pub(super) struct MockS3 {
    endpoint: String,
    objects: Arc<Mutex<BTreeMap<String, MockObject>>>,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    deny: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockS3 {
    /// Starts the mock bucket on an ephemeral loopback port.
    pub(super) async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the mock S3 endpoint");
        let endpoint = format!(
            "http://{}",
            listener.local_addr().expect("mock S3 local address")
        );
        let objects = Arc::new(Mutex::new(BTreeMap::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let deny = Arc::new(AtomicBool::new(false));

        let task_objects = Arc::clone(&objects);
        let task_requests = Arc::clone(&requests);
        let task_deny = Arc::clone(&deny);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let objects = Arc::clone(&task_objects);
                let requests = Arc::clone(&task_requests);
                let deny = Arc::clone(&task_deny);
                tokio::spawn(async move {
                    let Some(request) = read_mock_request(&mut socket).await else {
                        return;
                    };
                    requests
                        .lock()
                        .expect("mock S3 request log")
                        .push((request.method.clone(), request.target.clone()));
                    let response = if deny.load(Ordering::SeqCst) {
                        access_denied()
                    } else {
                        respond_mock_s3(&request, &objects)
                    };
                    write_mock_response(&mut socket, response).await;
                });
            }
        });

        Self {
            endpoint,
            objects,
            requests,
            deny,
            handle,
        }
    }

    /// Base URL of the mock endpoint.
    pub(super) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Returns a stored object's bytes.
    pub(super) fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .expect("mock S3 objects")
            .get(key)
            .map(|object| object.data.clone())
    }

    /// Every stored key, sorted.
    pub(super) fn keys(&self) -> Vec<String> {
        self.objects
            .lock()
            .expect("mock S3 objects")
            .keys()
            .cloned()
            .collect()
    }

    /// Every received `(method, target)` pair.
    pub(super) fn requests(&self) -> Vec<(String, String)> {
        self.requests.lock().expect("mock S3 request log").clone()
    }

    /// Makes every subsequent request answer `403 AccessDenied`.
    pub(super) fn deny_requests(&self) {
        self.deny.store(true, Ordering::SeqCst);
    }
}

impl Drop for MockS3 {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Reads one HTTP/1.1 request from `socket`.
async fn read_mock_request(socket: &mut TcpStream) -> Option<MockRequest> {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        let read = socket.read(&mut buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&buffer[..read]);
        if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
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
    let content_length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = socket.read(&mut buffer).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(content_length);
    Some(MockRequest {
        method,
        target,
        headers,
        body,
    })
}

/// Writes one canned response and closes the connection.
async fn write_mock_response(socket: &mut TcpStream, response: MockResponse) {
    let mut head = format!("HTTP/1.1 {} OK\r\n", response.status);
    let has_length = response
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    if !has_length {
        head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
    }
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(&response.body).await;
    let _ = socket.flush().await;
}

/// Answers one S3 operation (`PUT`/`GET`/`HEAD`/`DELETE` + `ListObjectsV2`).
fn respond_mock_s3(
    request: &MockRequest,
    objects: &Mutex<BTreeMap<String, MockObject>>,
) -> MockResponse {
    let (path, query) = request
        .target
        .split_once('?')
        .unwrap_or((request.target.as_str(), ""));
    let key = path
        .trim_start_matches('/')
        .split_once('/')
        .map(|(_, key)| key.to_owned())
        .unwrap_or_default();

    if request.method == "GET" && query.split('&').any(|pair| pair == "list-type=2") {
        let prefix = query_param(query, "prefix");
        let objects = objects.lock().expect("mock S3 objects");
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ListBucketResult><IsTruncated>false</IsTruncated>",
        );
        for (key, object) in objects.iter().filter(|(key, _)| key.starts_with(&prefix)) {
            xml.push_str(&format!(
                "<Contents><Key>{}</Key><Size>{}</Size>\
                 <LastModified>2015-10-21T07:28:00.000Z</LastModified></Contents>",
                xml_escape(key),
                object.data.len()
            ));
        }
        xml.push_str("</ListBucketResult>");
        return MockResponse::new(200, xml.into_bytes())
            .with_header("content-type", "application/xml");
    }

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
                    data: request.body.clone(),
                    content_type,
                },
            );
            MockResponse::new(200, Vec::new())
        }
        "GET" => match objects.lock().expect("mock S3 objects").get(&key) {
            Some(object) => MockResponse::new(200, object.data.clone())
                .with_header("content-type", object.content_type.clone())
                .with_header("last-modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
            None => not_found(),
        },
        "HEAD" => match objects.lock().expect("mock S3 objects").get(&key) {
            Some(object) => MockResponse::new(200, Vec::new())
                .with_header("content-type", object.content_type.clone())
                .with_header("last-modified", "Wed, 21 Oct 2015 07:28:00 GMT")
                .with_header("content-length", object.data.len().to_string()),
            None => not_found(),
        },
        "DELETE" => {
            objects.lock().expect("mock S3 objects").remove(&key);
            MockResponse::new(204, Vec::new())
        }
        other => MockResponse::new(400, format!("unsupported method {other}").into_bytes()),
    }
}

/// PocketBase's `NoSuchKey` S3 error.
fn not_found() -> MockResponse {
    MockResponse::new(
        404,
        b"<Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>"
            .to_vec(),
    )
    .with_header("content-type", "application/xml")
}

/// An S3 `AccessDenied` error (used to fail credential checks).
fn access_denied() -> MockResponse {
    MockResponse::new(
        403,
        b"<Error><Code>AccessDenied</Code><Message>Access Denied</Message></Error>".to_vec(),
    )
    .with_header("content-type", "application/xml")
}

/// Reads one query parameter (percent-decoded), or an empty string.
fn query_param(query: &str, name: &str) -> String {
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=')
            && key == name
        {
            return percent_decode(value);
        }
    }
    String::new()
}

/// Percent-decodes a query value.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex(bytes[index + 1]);
            let low = hex(bytes[index + 2]);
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

/// Decodes one hexadecimal digit.
fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Escapes the few characters that appear in the mock's object keys.
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
