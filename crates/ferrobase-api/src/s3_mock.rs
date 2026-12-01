//! In-process mock S3 endpoint shared by the API tests.
//!
//! The mock speaks just enough HTTP to exercise [`ferrobase_files::S3Client`]:
//! object `PUT`/`GET`/`HEAD`/`DELETE` and the `ListObjectsV2` paging used by
//! `delete_prefix`. It records every request so tests can assert the exact
//! signed operations without a network or an AWS account.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// One request received by the mock server.
#[derive(Debug, Clone)]
pub(crate) struct S3MockRequest {
    /// HTTP method.
    pub method: String,
    /// Raw request target (path + query).
    pub target: String,
    /// Lower-cased request headers.
    pub headers: BTreeMap<String, String>,
    /// Request body.
    pub body: Vec<u8>,
}

impl S3MockRequest {
    /// Returns a header value by its lower-cased name.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// Returns the request path without the query string.
    pub(crate) fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    /// Returns the raw query string (without `?`).
    pub(crate) fn query(&self) -> &str {
        self.target
            .split_once('?')
            .map(|(_, query)| query)
            .unwrap_or("")
    }
}

/// A canned response returned by an [`S3MockHandler`].
#[derive(Debug, Clone, Default)]
pub(crate) struct S3MockResponse {
    /// HTTP status code.
    pub status: u16,
    /// Extra response headers (the mock adds `Content-Length` unless present).
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
}

impl S3MockResponse {
    /// Builds a response from a status and a body.
    pub(crate) fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        S3MockResponse {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// Adds a response header.
    pub(crate) fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }
}

impl From<(u16, String)> for S3MockResponse {
    fn from((status, body): (u16, String)) -> Self {
        S3MockResponse::new(status, body)
    }
}

/// Callback deciding how the mock answers a request.
pub(crate) type S3MockHandler = Arc<dyn Fn(&S3MockRequest) -> S3MockResponse + Send + Sync>;

/// A running mock S3 server.
pub(crate) struct S3Mock {
    /// Base URL (`http://127.0.0.1:<port>`).
    pub endpoint: String,
    /// Every request received so far.
    pub requests: Arc<Mutex<Vec<S3MockRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for S3Mock {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Starts a mock S3 server on a random loopback port.
pub(crate) async fn spawn_s3_mock(handler: S3MockHandler) -> S3Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buffer = [0u8; 4096];
                let header_end = loop {
                    let Ok(read) = socket.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buffer[..read]);
                    if let Some(position) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break position;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let mut lines = head.split("\r\n");
                let mut request_line = lines.next().unwrap_or_default().split_whitespace();
                let method = request_line.next().unwrap_or_default().to_owned();
                let target = request_line.next().unwrap_or_default().to_owned();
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
                    let Ok(read) = socket.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        break;
                    }
                    body.extend_from_slice(&buffer[..read]);
                }
                body.truncate(content_length);

                let request = S3MockRequest {
                    method,
                    target,
                    headers,
                    body,
                };
                recorded.lock().unwrap().push(request.clone());
                let response = handler(&request);
                let mut head = format!("HTTP/1.1 {} X\r\n", response.status);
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
            });
        }
    });

    S3Mock {
        endpoint,
        requests,
        handle,
    }
}

/// One object stored by [`MemoryS3`].
#[derive(Debug, Clone)]
pub(crate) struct MemoryObject {
    /// Object bytes.
    pub data: Vec<u8>,
    /// Stored content type.
    pub content_type: String,
}

/// One in-flight multipart upload stored by [`MemoryS3`].
#[derive(Debug, Default, Clone)]
pub(crate) struct MemoryUpload {
    /// Content type of the `CreateMultipartUpload` request (the object's final
    /// content type, like S3).
    pub content_type: String,
    /// Uploaded parts by part number.
    pub parts: BTreeMap<u32, Vec<u8>>,
}

const MOCK_LAST_MODIFIED: &str = "Wed, 21 Oct 2015 07:28:00 GMT";

/// A small stateful in-memory S3 bucket.
///
/// Unlike a handler-only [`S3Mock`], this keeps the uploaded objects so the
/// record-file flow (upload → serve → thumb → delete) can be verified end to
/// end. It also implements the multipart init/part/complete/abort flow so
/// record uploads above Go's 6 MiB threshold can be exercised through the HTTP
/// API.
pub(crate) struct MemoryS3 {
    mock: S3Mock,
    objects: Arc<Mutex<BTreeMap<String, MemoryObject>>>,
    uploads: Arc<Mutex<BTreeMap<String, MemoryUpload>>>,
}

impl MemoryS3 {
    /// Starts a stateful mock bucket.
    pub(crate) async fn start() -> Self {
        let objects = Arc::new(Mutex::new(BTreeMap::<String, MemoryObject>::new()));
        let uploads = Arc::new(Mutex::new(BTreeMap::<String, MemoryUpload>::new()));
        let next_upload_id = Arc::new(Mutex::new(0u32));
        let handler_objects = Arc::clone(&objects);
        let handler_uploads = Arc::clone(&uploads);
        let handler_next = Arc::clone(&next_upload_id);
        let handler: S3MockHandler = Arc::new(move |request| {
            handle_memory_s3(request, &handler_objects, &handler_uploads, &handler_next)
        });
        MemoryS3 {
            mock: spawn_s3_mock(handler).await,
            objects,
            uploads,
        }
    }

    /// Base URL of the mock endpoint.
    pub(crate) fn endpoint(&self) -> &str {
        &self.mock.endpoint
    }

    /// Every request received so far.
    pub(crate) fn requests(&self) -> Vec<S3MockRequest> {
        self.mock.requests.lock().unwrap().clone()
    }

    /// Number of requests received so far.
    pub(crate) fn request_count(&self) -> usize {
        self.mock.requests.lock().unwrap().len()
    }

    /// Returns a stored object.
    pub(crate) fn object(&self, key: &str) -> Option<MemoryObject> {
        self.objects.lock().unwrap().get(key).cloned()
    }

    /// Returns every stored key, sorted.
    pub(crate) fn keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }

    /// Returns the still-in-flight multipart upload ids, sorted.
    pub(crate) fn pending_upload_ids(&self) -> Vec<String> {
        self.uploads.lock().unwrap().keys().cloned().collect()
    }
}

fn handle_memory_s3(
    request: &S3MockRequest,
    objects: &Mutex<BTreeMap<String, MemoryObject>>,
    uploads: &Mutex<BTreeMap<String, MemoryUpload>>,
    next_upload_id: &Mutex<u32>,
) -> S3MockResponse {
    let key = object_key(request.path());
    let query = request.query();
    if request.method == "POST"
        && query
            .split('&')
            .any(|pair| pair == "uploads" || pair == "uploads=")
    {
        let mut next = next_upload_id.lock().unwrap();
        *next += 1;
        let upload_id = format!("mock-upload-{next}");
        uploads.lock().unwrap().insert(
            upload_id.clone(),
            MemoryUpload {
                content_type: request
                    .header("content-type")
                    .unwrap_or_default()
                    .to_owned(),
                parts: BTreeMap::new(),
            },
        );
        return S3MockResponse::new(
            200,
            format!(
                "<InitiateMultipartUploadResult><Bucket>test-bucket</Bucket>\
                 <Key>{}</Key><UploadId>{upload_id}</UploadId>\
                 </InitiateMultipartUploadResult>",
                xml_escape(&key)
            ),
        )
        .with_header("content-type", "application/xml");
    }

    let complete_upload_id = query_param(query, "uploadId");
    if request.method == "POST" && !complete_upload_id.is_empty() {
        let upload_id = complete_upload_id;
        let mut uploads = uploads.lock().unwrap();
        let Some(upload) = uploads.remove(&upload_id) else {
            return S3MockResponse::new(
                404,
                "<Error><Code>NoSuchUpload</Code><Message>unknown upload</Message></Error>",
            );
        };
        let raw = String::from_utf8_lossy(&request.body).into_owned();
        let mut data = Vec::new();
        for block in xml_blocks(&raw, "Part") {
            let Some(number) = xml_tag(block, "PartNumber").and_then(|value| value.parse().ok())
            else {
                continue;
            };
            if let Some(part) = upload.parts.get(&number) {
                data.extend_from_slice(part);
            }
        }
        objects.lock().unwrap().insert(
            key,
            MemoryObject {
                data,
                content_type: upload.content_type,
            },
        );
        return S3MockResponse::new(
            200,
            "<CompleteMultipartUploadResult><ETag>\"done\"</ETag>\
             </CompleteMultipartUploadResult>",
        )
        .with_header("content-type", "application/xml");
    }

    match request.method.as_str() {
        "PUT" if !query_param(query, "partNumber").is_empty() => {
            let number = query_param(query, "partNumber").parse::<u32>().unwrap_or(0);
            let upload_id = query_param(query, "uploadId");
            if upload_id.is_empty() {
                return S3MockResponse::new(400, "missing uploadId");
            }
            let mut uploads = uploads.lock().unwrap();
            let Some(upload) = uploads.get_mut(&upload_id) else {
                return S3MockResponse::new(
                    404,
                    "<Error><Code>NoSuchUpload</Code><Message>unknown upload</Message></Error>",
                );
            };
            upload.parts.insert(number, request.body.clone());
            S3MockResponse::new(200, Vec::new()).with_header("etag", format!("\"etag-{number}\""))
        }
        "PUT" => {
            let content_type = request
                .header("content-type")
                .unwrap_or("application/octet-stream")
                .to_owned();
            objects.lock().unwrap().insert(
                key,
                MemoryObject {
                    data: request.body.clone(),
                    content_type,
                },
            );
            S3MockResponse::new(200, Vec::new())
        }
        "GET" if query.contains("list-type=2") => {
            let prefix = query_param(query, "prefix");
            let objects = objects.lock().unwrap();
            let mut xml = String::from(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListBucketResult><IsTruncated>false</IsTruncated>",
            );
            for (key, object) in objects.iter().filter(|(key, _)| key.starts_with(&prefix)) {
                xml.push_str(&format!(
                    "<Contents><Key>{}</Key><Size>{}</Size><LastModified>2015-10-21T07:28:00.000Z</LastModified></Contents>",
                    xml_escape(key),
                    object.data.len()
                ));
            }
            xml.push_str("</ListBucketResult>");
            S3MockResponse::new(200, xml).with_header("content-type", "application/xml")
        }
        "GET" => match objects.lock().unwrap().get(&key) {
            Some(object) => S3MockResponse::new(200, object.data.clone())
                .with_header("content-type", object.content_type.clone())
                .with_header("last-modified", MOCK_LAST_MODIFIED),
            None => not_found(),
        },
        "HEAD" => match objects.lock().unwrap().get(&key) {
            Some(object) => S3MockResponse::new(200, Vec::new())
                .with_header("content-type", object.content_type.clone())
                .with_header("last-modified", MOCK_LAST_MODIFIED)
                .with_header("content-length", object.data.len().to_string()),
            None => not_found(),
        },
        "DELETE" if !query_param(query, "uploadId").is_empty() => {
            let upload_id = query_param(query, "uploadId");
            uploads.lock().unwrap().remove(&upload_id);
            S3MockResponse::new(204, Vec::new())
        }
        "DELETE" => {
            objects.lock().unwrap().remove(&key);
            S3MockResponse::new(204, Vec::new())
        }
        other => S3MockResponse::new(400, format!("unsupported method {other}")),
    }
}

fn not_found() -> S3MockResponse {
    S3MockResponse::new(
        404,
        "<Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>",
    )
    .with_header("content-type", "application/xml")
}

/// Extracts the object key from a path-style request path (`/bucket/key`).
fn object_key(path: &str) -> String {
    path.trim_start_matches('/')
        .split_once('/')
        .map(|(_, key)| key.to_owned())
        .unwrap_or_default()
}

fn query_param(query: &str, name: &str) -> String {
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key == name {
            return percent_decode(value);
        }
    }
    String::new()
}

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
        out.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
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

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim().to_owned())
}

fn xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else {
            break;
        };
        blocks.push(&after[..end]);
        rest = &after[end + close.len()..];
    }
    blocks
}
