//! Minimal S3-compatible client with AWS Signature V4 request signing.
//!
//! This is a port of the subset of PocketBase's
//! `tools/filesystem/internal/s3blob` and `tools/filesystem/internal/s3blob/s3`
//! packages that Ferrobase needs:
//!
//! - [`S3Client::put_object`] — `PUT Object` (single request; multipart uploads
//!   are not implemented yet);
//! - [`S3Client::get_object`] / [`S3Client::head_object`] — `GET` / `HEAD`;
//! - [`S3Client::get_object_to_writer`] — `GET` streamed into a writer with a
//!   byte budget (used by the S3-backed backup restore);
//! - [`S3Client::delete_object`] — `DELETE Object`;
//! - [`S3Client::list_objects`] — paginated `ListObjectsV2` (without delimiter,
//!   i.e. recursive);
//! - [`S3Client::delete_prefix`] — the list + delete loop behind
//!   `filesystem.System.DeletePrefix`.
//!
//! The signer mirrors Go's `s3.S3.SignAndSend` byte for byte:
//!
//! - URI encoding follows the AWS `UriEncode` rules (unreserved characters are
//!   `A-Za-z0-9-._~`, everything else is `%XX` with uppercase hex, spaces are
//!   `%20`, never `+`);
//! - only `host`, `content-type` and `x-amz-*` headers are signed;
//! - `x-amz-content-sha256` defaults to `UNSIGNED-PAYLOAD` (Go's choice), which
//!   keeps large streamed uploads working; callers can additionally request a
//!   `x-amz-checksum-sha256` integrity header via [`S3PutOptions`];
//! - `Accept-Encoding: identity` is always sent to disable transparent
//!   decompression;
//! - endpoints can be path-style (`forcePathStyle`) or virtual-hosted, with or
//!   without a scheme, and may point at any S3-compatible provider.
//!
//! Error values follow Go's `s3.ResponseError`: an HTTP error is reported as
//! `"<status> <Code>: <Message>\n(RAW: <body>)"`, which is what the settings
//! endpoint surfaces after `"failed to upload a test file: "`.
//!
//! # Async and blocking use
//!
//! [`S3Client`] is async and uses `reqwest`. [`crate::S3ObjectStore`] wraps it in
//! the blocking [`crate::ObjectStore`] trait; that wrapper drives the async client
//! on a dedicated Tokio runtime so it is safe to call from synchronous code and
//! from inside an async handler (it never nests `block_on` calls on the caller's
//! runtime).

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use reqwest::header::HeaderMap;
use reqwest::{Method, StatusCode};
use sha2::{Digest, Sha256};
use url::Url;

use crate::object_store::S3Config;

/// AWS signing algorithm identifier.
const SIGN_ALGORITHM: &str = "AWS4-HMAC-SHA256";
/// S3 service code used in the credential scope.
const SERVICE: &str = "s3";
/// Credential scope terminator.
const TERMINATOR: &str = "aws4_request";
/// Sentinel payload hash used by Go's client (integrity can be provided by
/// `x-amz-checksum-*` / `Content-MD5` headers instead).
pub const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";
/// Prefix of user metadata headers.
const META_PREFIX: &str = "x-amz-meta-";
/// Default page size, matching Go's `s3blob` driver.
const LIST_PAGE_SIZE: u32 = 1000;

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Options for a single `PUT Object` request.
#[derive(Debug, Clone, Default)]
pub struct S3PutOptions {
    /// Value of the signed `Content-Type` header. An empty value omits it.
    pub content_type: String,
    /// User metadata, sent as `x-amz-meta-*` headers.
    ///
    /// Values are sent verbatim; [`crate::S3ObjectStore`] applies PocketBase's
    /// escaping before it calls [`S3Client::put_object`].
    pub metadata: BTreeMap<String, String>,
    /// When set, send `x-amz-checksum-sha256` with the base64 SHA-256 of the
    /// body (the object store does not enable this by default, matching Go).
    pub checksum_sha256: bool,
    /// Optional base64 `Content-MD5` header.
    pub content_md5: Option<String>,
}

impl S3PutOptions {
    /// Creates put options with the given content type.
    pub fn new(content_type: impl Into<String>) -> Self {
        S3PutOptions {
            content_type: content_type.into(),
            ..S3PutOptions::default()
        }
    }

    /// Adds a raw user metadata entry.
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Requests an `x-amz-checksum-sha256` integrity header.
    pub fn with_checksum_sha256(mut self) -> Self {
        self.checksum_sha256 = true;
        self
    }
}

/// Attributes returned by `HEAD Object` (and by `GET Object`).
#[derive(Debug, Clone, Default)]
pub struct S3HeadObject {
    /// Content type (`Content-Type` header, empty when not sent).
    pub content_type: String,
    /// Object size in bytes.
    pub size: i64,
    /// Last modification time (`Last-Modified` header).
    pub modified: Option<SystemTime>,
    /// Somewhat-unreliable entity tag.
    pub etag: Option<String>,
    /// User metadata (`x-amz-meta-*`), already unescaped.
    pub metadata: BTreeMap<String, String>,
}

/// A downloaded object.
#[derive(Debug, Clone)]
pub struct S3ObjectData {
    /// Raw bytes.
    pub data: Vec<u8>,
    /// Headers of the object.
    pub attributes: S3HeadObject,
}

/// Listing entry returned by [`S3Client::list_objects`].
#[derive(Debug, Clone, Default)]
pub struct S3ObjectInfo {
    /// Full object key.
    pub key: String,
    /// Object size in bytes.
    pub size: i64,
    /// Last modification time.
    pub modified: Option<SystemTime>,
    /// Entity tag, if the provider returned one.
    pub etag: Option<String>,
}

/// An HTTP-level error response, formatted like Go's `s3.ResponseError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3ResponseError {
    /// HTTP status code.
    pub status: u16,
    /// S3 error code (`<Code>` from the XML body, empty when not present).
    pub code: String,
    /// S3 error message (`<Message>`).
    pub message: String,
    /// Raw response body.
    pub raw: String,
}

impl S3ResponseError {
    fn from_body(status: StatusCode, raw: String) -> Self {
        let (code, message) = parse_error_body(&raw);
        S3ResponseError {
            status: status.as_u16(),
            code,
            message,
            raw,
        }
    }
}

impl fmt::Display for S3ResponseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ", self.status)?;
        if self.code.is_empty() {
            f.write_str("S3ResponseError")?;
        } else {
            f.write_str(&self.code)?;
        }
        if !self.message.is_empty() {
            write!(f, ": {}", self.message)?;
        }
        if !self.raw.is_empty() {
            write!(f, "\n(RAW: {})", self.raw)?;
        }
        Ok(())
    }
}

/// Errors returned by [`S3Client`].
#[derive(Debug, thiserror::Error)]
pub enum S3Error {
    /// The client configuration is invalid (or the endpoint cannot be parsed).
    #[error("{0}")]
    Config(String),
    /// The request could not be sent (DNS, TLS, connection reset, timeout, ...).
    #[error("{0}")]
    Transport(String),
    /// The server answered with a 4xx/5xx status.
    #[error("{0}")]
    Response(S3ResponseError),
    /// The server answered with a body Ferrobase could not parse.
    #[error("{0}")]
    Protocol(String),
    /// The background S3 runtime/worker failed.
    #[error("{0}")]
    Internal(String),
    /// A streamed download exceeded the caller's byte limit.
    #[error("object exceeds the maximum allowed size of {max} bytes")]
    TooLarge {
        /// Maximum number of bytes the caller allowed.
        max: u64,
    },
}

impl S3Error {
    /// Returns `true` when the error describes a missing object or bucket.
    ///
    /// PocketBase's driver treats `404`, `NoSuchBucket`, `NoSuchKey` and
    /// `NotFound` as `blob.ErrNotFound`.
    pub fn is_not_found(&self) -> bool {
        match self {
            S3Error::Response(error) => {
                error.status == 404
                    || matches!(
                        error.code.as_str(),
                        "NoSuchBucket" | "NoSuchKey" | "NotFound"
                    )
            }
            _ => false,
        }
    }
}

/// Parsed endpoint used to build request URLs.
#[derive(Debug, Clone)]
struct Endpoint {
    scheme: String,
    /// `host[:port]` as it appears in the `Host` header.
    authority: String,
}

/// A minimal S3 client with SigV4 signing.
///
/// The client is cheap to clone (`reqwest::Client` is reference counted).
#[derive(Clone)]
pub struct S3Client {
    config: S3Config,
    endpoint: Endpoint,
    http: reqwest::Client,
}

impl fmt::Debug for S3Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Client")
            .field("bucket", &self.config.bucket)
            .field("region", &self.config.region)
            .field("endpoint", &self.config.endpoint)
            .field("force_path_style", &self.config.force_path_style)
            .finish_non_exhaustive()
    }
}

impl S3Client {
    /// Creates a client with the default timeouts (10s connect, 300s request).
    pub fn new(config: S3Config) -> Result<Self, S3Error> {
        Self::with_timeouts(config, Duration::from_secs(10), Duration::from_secs(300))
    }

    /// Creates a client with explicit connect/request timeouts.
    ///
    /// The request timeout bounds the whole exchange, including a body write;
    /// use a generous value for record-file uploads and a short one for the
    /// settings connection test.
    pub fn with_timeouts(
        config: S3Config,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Result<Self, S3Error> {
        if config.bucket.trim().is_empty() {
            return Err(S3Error::Config("s3blob.New: missing bucket name".into()));
        }
        if config.region.trim().is_empty() {
            return Err(S3Error::Config("s3blob.New: missing region".into()));
        }
        if config.access_key.trim().is_empty() {
            return Err(S3Error::Config("s3blob.New: missing access key".into()));
        }
        if config.secret_key.is_empty() {
            return Err(S3Error::Config("s3blob.New: missing secret key".into()));
        }

        let endpoint = parse_endpoint(&config.endpoint, config.region.trim())?;

        let http = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .build()
            .map_err(|error| S3Error::Config(format!("failed to build HTTP client: {error}")))?;

        Ok(S3Client {
            config,
            endpoint,
            http,
        })
    }

    /// Returns the configuration the client was created with.
    pub fn config(&self) -> &S3Config {
        &self.config
    }

    /// Returns the URL of `key` (mostly useful for diagnostics and tests).
    pub fn url_for(&self, key: &str) -> Result<String, S3Error> {
        let path = self.object_path(key);
        self.build_url(&path, "")
    }

    /// Uploads `data` to `key` with a single `PUT Object` request.
    pub async fn put_object(
        &self,
        key: &str,
        data: &[u8],
        options: &S3PutOptions,
    ) -> Result<(), S3Error> {
        let path = self.object_path(key);
        let mut headers = Vec::new();
        if !options.content_type.is_empty() {
            headers.push(("content-type".to_owned(), options.content_type.clone()));
        }
        for (name, value) in &options.metadata {
            headers.push((format!("{META_PREFIX}{name}"), value.clone()));
        }
        if options.checksum_sha256 {
            let digest = Sha256::digest(data);
            let encoded = base64::engine::general_purpose::STANDARD.encode(digest);
            headers.push(("x-amz-checksum-sha256".to_owned(), encoded));
        }
        if let Some(md5) = &options.content_md5 {
            headers.push(("content-md5".to_owned(), md5.clone()));
        }

        self.execute(Method::PUT, &path, &[], &headers, data.to_vec())
            .await
            .map(|_| ())
    }

    /// Downloads `key`; `Ok(None)` means the object does not exist.
    pub async fn get_object(&self, key: &str) -> Result<Option<S3ObjectData>, S3Error> {
        let path = self.object_path(key);
        let response = match self.execute(Method::GET, &path, &[], &[], Vec::new()).await {
            Ok(response) => response,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };

        let attributes = S3HeadObject {
            content_type: header_string(&response.headers, "content-type"),
            size: response
                .headers
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
                .unwrap_or(response.body.len() as i64),
            modified: parse_http_date(&header_string(&response.headers, "last-modified")),
            etag: response
                .headers
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            metadata: metadata_from_headers(&response.headers),
        };

        Ok(Some(S3ObjectData {
            data: response.body,
            attributes,
        }))
    }

    /// Streams `key` into `writer`, returning the object attributes.
    ///
    /// `Ok(None)` means the object does not exist. Unlike
    /// [`S3Client::get_object`] the body is never buffered: each chunk is
    /// written as it arrives, so arbitrarily large objects can be downloaded
    /// into a file with constant memory. The transfer is aborted with
    /// [`S3Error::TooLarge`] as soon as it would exceed `max_bytes`; the
    /// writer has then received at most `max_bytes` bytes and the caller is
    /// responsible for removing the partial output.
    pub async fn get_object_to_writer<W>(
        &self,
        key: &str,
        mut writer: W,
        max_bytes: u64,
    ) -> Result<Option<S3HeadObject>, S3Error>
    where
        W: std::io::Write + Send + 'static,
    {
        let path = self.object_path(key);
        let mut response = match self
            .send_request(Method::GET, &path, &[], &[], Vec::new())
            .await
        {
            Ok(response) => response,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };

        let status = response.status();
        if status.is_client_error() || status.is_server_error() {
            let body = response
                .bytes()
                .await
                .map_err(|error| S3Error::Transport(error.to_string()))?;
            return Err(S3Error::Response(S3ResponseError::from_body(
                status,
                String::from_utf8_lossy(&body).into_owned(),
            )));
        }

        let mut attributes = S3HeadObject {
            content_type: header_string(response.headers(), "content-type"),
            size: response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
                .unwrap_or(0),
            modified: parse_http_date(&header_string(response.headers(), "last-modified")),
            etag: response
                .headers()
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            metadata: metadata_from_headers(response.headers()),
        };

        let mut total: u64 = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| S3Error::Transport(error.to_string()))?
        {
            total = total.saturating_add(chunk.len() as u64);
            if total > max_bytes {
                return Err(S3Error::TooLarge { max: max_bytes });
            }
            writer.write_all(&chunk).map_err(|error| {
                S3Error::Transport(format!("failed to write the downloaded object: {error}"))
            })?;
        }

        attributes.size = i64::try_from(total).unwrap_or(i64::MAX);
        Ok(Some(attributes))
    }

    /// Returns `key`'s attributes without the body; `Ok(None)` means missing.
    pub async fn head_object(&self, key: &str) -> Result<Option<S3HeadObject>, S3Error> {
        let path = self.object_path(key);
        let response = match self
            .execute(Method::HEAD, &path, &[], &[], Vec::new())
            .await
        {
            Ok(response) => response,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };

        Ok(Some(S3HeadObject {
            content_type: header_string(&response.headers, "content-type"),
            size: response
                .headers
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
                .unwrap_or(0),
            modified: parse_http_date(&header_string(&response.headers, "last-modified")),
            etag: response
                .headers
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            metadata: metadata_from_headers(&response.headers),
        }))
    }

    /// Deletes a single object.
    ///
    /// S3 `DELETE` is idempotent: a missing key normally still answers `204`,
    /// and a provider that answers `404` is treated as success by
    /// [`crate::S3ObjectStore::delete`].
    pub async fn delete_object(&self, key: &str) -> Result<(), S3Error> {
        let path = self.object_path(key);
        self.execute(Method::DELETE, &path, &[], &[], Vec::new())
            .await
            .map(|_| ())
    }

    /// Copies `source_key` to `dest_key` inside the configured bucket.
    ///
    /// Uses a server-side `CopyObject` (`PUT` + `x-amz-copy-source`), which
    /// keeps the content type and user metadata.
    pub async fn copy_object(&self, source_key: &str, dest_key: &str) -> Result<(), S3Error> {
        let path = self.object_path(dest_key);
        let source = format!(
            "{}/{}",
            self.config.bucket,
            source_key.trim_start_matches('/')
        );
        let headers = vec![("x-amz-copy-source".to_owned(), uri_encode(&source))];
        self.execute(Method::PUT, &path, &[], &headers, Vec::new())
            .await
            .map(|_| ())
    }

    /// Lists every object under `prefix` (recursively), following
    /// `NextContinuationToken` until the listing is complete.
    pub async fn list_objects(&self, prefix: &str) -> Result<Vec<S3ObjectInfo>, S3Error> {
        let path = self.object_path("");
        let mut objects = Vec::new();
        let mut continuation: Option<String> = None;

        // Guard against a broken provider endlessly returning the same token.
        for _ in 0..10_000 {
            let mut query = vec![
                ("list-type".to_owned(), "2".to_owned()),
                ("max-keys".to_owned(), LIST_PAGE_SIZE.to_string()),
            ];
            if !prefix.is_empty() {
                query.push(("prefix".to_owned(), prefix.to_owned()));
            }
            if let Some(token) = &continuation {
                query.push(("continuation-token".to_owned(), token.clone()));
            }

            let response = self
                .execute(Method::GET, &path, &query, &[], Vec::new())
                .await?;
            let body = String::from_utf8_lossy(&response.body);
            let page = parse_list_page(&body)?;
            objects.extend(page.objects);

            match page.next_continuation_token {
                Some(token) if page.is_truncated => continuation = Some(token),
                _ => return Ok(objects),
            }
        }

        Err(S3Error::Protocol(
            "S3 listing did not terminate after 10000 pages".into(),
        ))
    }

    /// Lists then deletes every object under `prefix`.
    ///
    /// This mirrors `filesystem.System.DeletePrefix` and is the second half of
    /// PocketBase's settings probe (it proves both bucket list and delete work).
    pub async fn delete_prefix(&self, prefix: &str) -> Result<Vec<String>, S3Error> {
        if prefix.is_empty() {
            return Err(S3Error::Config("prefix mustn't be empty".into()));
        }

        let mut deleted = Vec::new();
        for object in self.list_objects(prefix).await? {
            self.delete_object(&object.key).await?;
            deleted.push(object.key);
        }
        Ok(deleted)
    }

    // -----------------------------------------------------------------
    // Internals
    // -----------------------------------------------------------------

    fn object_path(&self, key: &str) -> String {
        let key = key.trim_start_matches('/');
        if self.config.force_path_style {
            format!("/{}/{}", self.config.bucket, key)
        } else {
            format!("/{key}")
        }
    }

    fn request_authority(&self) -> String {
        if self.config.force_path_style {
            self.endpoint.authority.clone()
        } else {
            format!("{}.{}", self.config.bucket, self.endpoint.authority)
        }
    }

    fn build_url(&self, decoded_path: &str, encoded_query: &str) -> Result<String, S3Error> {
        let mut url = format!(
            "{}://{}{}",
            self.endpoint.scheme,
            self.request_authority(),
            encode_path(decoded_path)
        );
        if !encoded_query.is_empty() {
            url.push('?');
            url.push_str(encoded_query);
        }
        Ok(url)
    }

    async fn execute(
        &self,
        method: Method,
        decoded_path: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<S3Response, S3Error> {
        let response = self
            .send_request(method, decoded_path, query, extra_headers, body)
            .await?;

        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .bytes()
            .await
            .map_err(|error| S3Error::Transport(error.to_string()))?
            .to_vec();

        if status.is_client_error() || status.is_server_error() {
            let raw = String::from_utf8_lossy(&body).into_owned();
            return Err(S3Error::Response(S3ResponseError::from_body(status, raw)));
        }

        Ok(S3Response { headers, body })
    }

    /// Signs and sends one request without consuming the response body.
    async fn send_request(
        &self,
        method: Method,
        decoded_path: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<reqwest::Response, S3Error> {
        let mut ordered_query = query.to_vec();
        ordered_query.sort_by(|a, b| a.0.cmp(&b.0));
        let encoded_query = ordered_query
            .iter()
            .map(|(key, value)| format!("{}={}", uri_encode(key), uri_encode(value)))
            .collect::<Vec<_>>()
            .join("&");

        let url_string = self.build_url(decoded_path, &encoded_query)?;
        let url = Url::parse(&url_string)
            .map_err(|error| S3Error::Config(format!("invalid S3 URL {url_string:?}: {error}")))?;

        let encoded_path = encode_path(decoded_path);
        if url.path() != encoded_path {
            return Err(S3Error::Protocol(format!(
                "S3 URL path {:?} does not match the encoded key {encoded_path:?}",
                url.path()
            )));
        }

        let datetime = Utc::now();
        let datetime_string = datetime.format("%Y%m%dT%H%M%SZ").to_string();
        let mut signed_header_values = BTreeMap::new();
        for (name, value) in extra_headers {
            let name = name.to_ascii_lowercase();
            if name == "content-type" || name.starts_with("x-amz-") {
                signed_header_values.insert(name, value.clone());
            }
        }
        signed_header_values.insert("host".to_owned(), host_header(&url));
        signed_header_values.insert("x-amz-date".to_owned(), datetime_string.clone());
        signed_header_values.insert(
            "x-amz-content-sha256".to_owned(),
            UNSIGNED_PAYLOAD.to_owned(),
        );

        let signed = sign_v4(&SignV4 {
            method: method.as_str(),
            canonical_uri: &encoded_path,
            canonical_query: &encoded_query,
            headers: &signed_header_values,
            payload_hash: UNSIGNED_PAYLOAD,
            datetime,
            region: self.config.region.trim(),
            access_key: self.config.access_key.trim(),
            secret_key: &self.config.secret_key,
        });

        let mut request = self.http.request(method.clone(), url);
        for (name, value) in extra_headers {
            request = request.header(name.as_str(), value.as_str());
        }
        request = request
            .header("accept-encoding", "identity")
            .header("x-amz-date", datetime_string)
            .header("x-amz-content-sha256", UNSIGNED_PAYLOAD)
            .header("authorization", signed.authorization);

        if method == Method::PUT {
            request = request.body(body);
        }

        let response = request
            .send()
            .await
            .map_err(|error| S3Error::Transport(error.to_string()))?;

        Ok(response)
    }
}

/// Raw HTTP response returned by [`S3Client::execute`].
struct S3Response {
    headers: HeaderMap,
    body: Vec<u8>,
}

// ---------------------------------------------------------------------------
// SigV4
// ---------------------------------------------------------------------------

struct SignV4<'a> {
    method: &'a str,
    canonical_uri: &'a str,
    canonical_query: &'a str,
    /// Lowercase header names mapped to values. Only the headers that must be
    /// signed (`host`, `content-type`, `x-amz-*`) have to be present.
    headers: &'a BTreeMap<String, String>,
    payload_hash: &'a str,
    datetime: DateTime<Utc>,
    region: &'a str,
    access_key: &'a str,
    secret_key: &'a str,
}

#[cfg_attr(not(test), allow(dead_code))]
struct SignedV4 {
    canonical_request: String,
    string_to_sign: String,
    signature: String,
    signed_headers: String,
    authorization: String,
}

fn sign_v4(input: &SignV4<'_>) -> SignedV4 {
    let mut names: Vec<&String> = input.headers.keys().collect();
    names.sort();

    let canonical_headers = names
        .iter()
        .map(|name| {
            format!(
                "{}:{}\n",
                name,
                normalize_header_value(&input.headers[*name])
            )
        })
        .collect::<String>();
    let signed_headers = names
        .iter()
        .map(|name| name.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        input.method,
        input.canonical_uri,
        input.canonical_query,
        canonical_headers,
        signed_headers,
        input.payload_hash
    );

    let date = input.datetime.format("%Y%m%d").to_string();
    let datetime = input.datetime.format("%Y%m%dT%H%M%SZ").to_string();
    let scope = format!("{date}/{}/{SERVICE}/{TERMINATOR}", input.region);
    let string_to_sign = format!(
        "{SIGN_ALGORITHM}\n{datetime}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let date_key = hmac_sha256(
        format!("AWS4{}", input.secret_key).as_bytes(),
        date.as_bytes(),
    );
    let region_key = hmac_sha256(&date_key, input.region.as_bytes());
    let service_key = hmac_sha256(&region_key, SERVICE.as_bytes());
    let signing_key = hmac_sha256(&service_key, TERMINATOR.as_bytes());
    let signature = hex_lower(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));

    let authorization = format!(
        "{SIGN_ALGORITHM} Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        input.access_key
    );

    SignedV4 {
        canonical_request,
        string_to_sign,
        signature,
        signed_headers,
        authorization,
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex_lower(&hasher.finalize())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts keys of any size");
    mac.update(data);
    let result = mac.finalize().into_bytes();
    let mut output = [0u8; 32];
    output.copy_from_slice(&result);
    output
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output.to_ascii_lowercase()
}

/// AWS `UriEncode`: unreserved bytes pass through, everything else is `%XX`.
pub fn uri_encode(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            output.push(*byte as char);
        } else {
            output.push('%');
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    output
}

/// Encodes every `/`-separated path segment, keeping the slashes.
fn encode_path(path: &str) -> String {
    path.split('/')
        .map(uri_encode)
        .collect::<Vec<_>>()
        .join("/")
}

/// Reverses [`uri_encode`] (and Go's `url.PathUnescape`, which does not treat
/// `+` specially).
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_value(bytes[index + 1]);
            let low = hex_value(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                output.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn normalize_header_value(value: &str) -> String {
    value
        .trim()
        .split(' ')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn host_header(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

fn header_string(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

fn parse_endpoint(endpoint: &str, region: &str) -> Result<Endpoint, S3Error> {
    let endpoint = endpoint.trim();
    let with_scheme = if endpoint.is_empty() {
        format!("https://s3.{region}.amazonaws.com")
    } else if endpoint.contains("://") {
        endpoint.to_owned()
    } else {
        format!("https://{endpoint}")
    };
    let with_scheme = with_scheme.trim_end_matches('/');

    let url = Url::parse(with_scheme)
        .map_err(|error| S3Error::Config(format!("invalid endpoint {endpoint:?}: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(S3Error::Config(format!(
            "invalid endpoint {endpoint:?}: scheme must be http or https"
        )));
    }
    if !url.path().is_empty() && url.path() != "/" {
        return Err(S3Error::Config(format!(
            "invalid endpoint {endpoint:?}: path prefixes are not supported"
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(S3Error::Config(format!(
            "invalid endpoint {endpoint:?}: query and fragment are not supported"
        )));
    }
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| S3Error::Config(format!("invalid endpoint {endpoint:?}: missing host")))?;
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };

    Ok(Endpoint {
        scheme: url.scheme().to_owned(),
        authority,
    })
}

// ---------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------

fn metadata_from_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut metadata = BTreeMap::new();
    for (name, value) in headers {
        let Some(key) = name.as_str().strip_prefix(META_PREFIX) else {
            continue;
        };
        let Ok(value) = value.to_str() else {
            continue;
        };
        metadata.insert(percent_decode(&hex_unescape(key)), percent_decode(value));
    }
    metadata
}

/// Escapes a user metadata key exactly like Go's `s3blob` driver:
/// `HexEscape(url.PathEscape(key), '@' | ':' | '=')`.
pub(crate) fn escape_metadata_key(key: &str) -> String {
    hex_escape(&path_escape(key))
}

/// Escapes a user metadata value exactly like Go's `s3blob` driver
/// (`url.PathEscape`).
pub(crate) fn escape_metadata_value(value: &str) -> String {
    path_escape(value)
}

/// Go's `url.PathEscape`: unreserved characters plus `$&+:=@` stay literal,
/// everything else is `%XX` (`/ ; , ?` are escaped as well).
fn path_escape(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.' | b'_' | b'~' | b'$' | b'&' | b'+' | b':' | b'=' | b'@'
            )
        {
            output.push(*byte as char);
        } else {
            output.push('%');
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    output
}

fn hex_escape(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for character in input.chars() {
        if matches!(character, '@' | ':' | '=') {
            output.push_str(&format!("__0x{:x}__", character as u32));
        } else {
            output.push(character);
        }
    }
    output
}

fn hex_unescape(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("__0x") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let Some(end) = after.find("__") else {
            output.push_str(rest);
            return output;
        };
        let digits = &after[..end];
        match u32::from_str_radix(digits, 16)
            .ok()
            .and_then(char::from_u32)
        {
            Some(character) => {
                output.push(character);
                rest = &after[end + 2..];
            }
            None => {
                output.push_str(&rest[start..start + 4]);
                rest = after;
            }
        }
    }
    output.push_str(rest);
    output
}

fn parse_error_body(raw: &str) -> (String, String) {
    (
        xml_tag(raw, "Code").unwrap_or_default(),
        xml_tag(raw, "Message").unwrap_or_default(),
    )
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml_unescape(xml[start..end].trim()))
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

fn xml_unescape(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        let after = &rest[index + 1..];
        let Some(semicolon) = after.find(';') else {
            output.push_str(&rest[index..]);
            return output;
        };
        let entity = &after[..semicolon];
        let decoded = match entity {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "amp" => Some('&'),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        match decoded {
            Some(character) => {
                output.push(character);
                rest = &after[semicolon + 1..];
            }
            None => {
                output.push('&');
                rest = after;
            }
        }
    }
    output.push_str(rest);
    output
}

struct ListPage {
    objects: Vec<S3ObjectInfo>,
    is_truncated: bool,
    next_continuation_token: Option<String>,
}

fn parse_list_page(xml: &str) -> Result<ListPage, S3Error> {
    if xml.trim().is_empty() {
        return Err(S3Error::Protocol(
            "S3 list response body is empty".to_owned(),
        ));
    }
    let is_truncated = xml_tag(xml, "IsTruncated")
        .map(|value| value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let next_continuation_token = xml_tag(xml, "NextContinuationToken").filter(|v| !v.is_empty());

    let objects = xml_blocks(xml, "Contents")
        .into_iter()
        .map(|block| S3ObjectInfo {
            key: xml_tag(block, "Key").unwrap_or_default(),
            size: xml_tag(block, "Size")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0),
            modified: xml_tag(block, "LastModified")
                .as_deref()
                .and_then(parse_iso_date),
            etag: xml_tag(block, "ETag").map(|value| value.trim_matches('"').to_owned()),
        })
        .collect();

    Ok(ListPage {
        objects,
        is_truncated,
        next_continuation_token,
    })
}

fn parse_http_date(value: &str) -> Option<SystemTime> {
    if value.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|date| date.with_timezone(&Utc).into())
}

fn parse_iso_date(value: &str) -> Option<SystemTime> {
    if value.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.with_timezone(&Utc).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use crate::object_store::ObjectStore;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const ACCESS_KEY: &str = "AKIDEXAMPLE";
    const SECRET_KEY: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
    const REGION: &str = "us-east-1";

    fn test_config(endpoint: String, force_path_style: bool) -> S3Config {
        S3Config {
            bucket: "test-bucket".to_owned(),
            region: REGION.to_owned(),
            endpoint,
            access_key: ACCESS_KEY.to_owned(),
            secret_key: SECRET_KEY.to_owned(),
            force_path_style,
        }
    }

    #[test]
    fn signer_matches_reference_vector_for_get() {
        let datetime = DateTime::parse_from_rfc3339("2015-08-30T12:36:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let headers = BTreeMap::from([
            ("host".to_owned(), "example.amazonaws.com".to_owned()),
            ("x-amz-date".to_owned(), "20150830T123600Z".to_owned()),
        ]);
        let signed = sign_v4(&SignV4 {
            method: "GET",
            canonical_uri: "/test.txt",
            canonical_query: "",
            headers: &headers,
            payload_hash: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            datetime,
            region: REGION,
            access_key: ACCESS_KEY,
            secret_key: SECRET_KEY,
        });

        // Generated independently with Python's hashlib/hmac implementation of
        // the SigV4 algorithm for service "s3".
        assert_eq!(signed.signed_headers, "host;x-amz-date");
        assert_eq!(
            signed.canonical_request,
            "GET\n/test.txt\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            signed.string_to_sign,
            "AWS4-HMAC-SHA256\n20150830T123600Z\n20150830/us-east-1/s3/aws4_request\n012371755e956cd73165c2249a5b44899a60595419db6b789e1d2eaed622c54f"
        );
        assert_eq!(
            signed.signature,
            "7b25954f8cab8441fc2ff5e6dbcd8cc69ef385d8aa04bee28d55a6a0fd51a141"
        );
    }

    #[test]
    fn signer_matches_go_s3_client_reference() {
        // Captured from PocketBase/Go's own `s3.S3.SignAndSend` for:
        //   GET https://127.0.0.1:9000/test-bucket/test.txt
        //   x-amz-date: 20150830T123600Z (fixed so the test is deterministic)
        // and independently recomputed with Python's hashlib/hmac.
        let datetime = DateTime::parse_from_rfc3339("2015-08-30T12:36:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let headers = BTreeMap::from([
            ("host".to_owned(), "127.0.0.1:9000".to_owned()),
            (
                "x-amz-content-sha256".to_owned(),
                UNSIGNED_PAYLOAD.to_owned(),
            ),
            ("x-amz-date".to_owned(), "20150830T123600Z".to_owned()),
        ]);
        let signed = sign_v4(&SignV4 {
            method: "GET",
            canonical_uri: "/test-bucket/test.txt",
            canonical_query: "",
            headers: &headers,
            payload_hash: UNSIGNED_PAYLOAD,
            datetime,
            region: REGION,
            access_key: ACCESS_KEY,
            secret_key: SECRET_KEY,
        });

        assert_eq!(
            signed.signed_headers,
            "host;x-amz-content-sha256;x-amz-date"
        );
        assert_eq!(
            signed.canonical_request,
            "GET\n/test-bucket/test.txt\n\nhost:127.0.0.1:9000\nx-amz-content-sha256:UNSIGNED-PAYLOAD\nx-amz-date:20150830T123600Z\n\nhost;x-amz-content-sha256;x-amz-date\nUNSIGNED-PAYLOAD"
        );
        assert_eq!(
            signed.signature,
            "53d4369e962afb3b30fecd2e0acdee1e8a983d50886b7d843b1f0f7b4858f293"
        );
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=53d4369e962afb3b30fecd2e0acdee1e8a983d50886b7d843b1f0f7b4858f293"
        );
    }

    #[test]
    fn uriencode_matches_aws_rules() {
        assert_eq!(uri_encode("aZ09-._~"), "aZ09-._~");
        assert_eq!(uri_encode("a b"), "a%20b");
        assert_eq!(uri_encode("a/b"), "a%2Fb");
        assert_eq!(uri_encode("ü"), "%C3%BC");
        assert_eq!(encode_path("/bucket/a b/c.txt"), "/bucket/a%20b/c.txt");
        assert_eq!(encode_path("/bucket/"), "/bucket/");
        assert_eq!(percent_decode("a%20b%2Fc+"), "a b/c+");
    }

    #[test]
    fn metadata_escaping_matches_go_driver() {
        assert_eq!(
            escape_metadata_key("original-filename"),
            "original-filename"
        );
        assert_eq!(escape_metadata_key("a:b@c="), "a__0x3a__b__0x40__c__0x3d__");
        assert_eq!(escape_metadata_key("a/b"), "a%2Fb");
        assert_eq!(escape_metadata_value("a/b?c,d;e"), "a%2Fb%3Fc%2Cd%3Be");
        assert_eq!(
            escape_metadata_value("hello world.txt"),
            "hello%20world.txt"
        );
        assert_eq!(hex_unescape("a__0x3a__b"), "a:b");
        assert_eq!(
            percent_decode(&hex_unescape("hello%20world.txt")),
            "hello world.txt"
        );
    }

    #[test]
    fn client_can_be_constructed_outside_a_tokio_runtime() {
        // `S3ObjectStore::new` is called from synchronous CLI/bootstrap code in
        // the future wiring, so building the reqwest client must not require a
        // runtime context.
        let client = S3Client::new(test_config("http://127.0.0.1:9000".to_owned(), true))
            .expect("client builds in a plain thread");
        assert_eq!(client.config().bucket, "test-bucket");
    }

    #[test]
    fn endpoint_urls_support_both_addressing_styles() {
        let path_style =
            S3Client::new(test_config("http://127.0.0.1:9000".to_owned(), true)).unwrap();
        assert_eq!(
            path_style.url_for("coll/rec/a b.txt").unwrap(),
            "http://127.0.0.1:9000/test-bucket/coll/rec/a%20b.txt"
        );
        assert_eq!(
            path_style.url_for("").unwrap(),
            "http://127.0.0.1:9000/test-bucket/"
        );

        let virtual_style =
            S3Client::new(test_config("https://s3.example.com".to_owned(), false)).unwrap();
        assert_eq!(
            virtual_style.url_for("coll/rec/a.txt").unwrap(),
            "https://test-bucket.s3.example.com/coll/rec/a.txt"
        );
        assert_eq!(
            virtual_style.url_for("").unwrap(),
            "https://test-bucket.s3.example.com/"
        );

        // Endpoints without a scheme default to https; empty endpoints fall
        // back to the AWS regional host.
        let aws = S3Client::new(test_config(String::new(), false)).unwrap();
        assert_eq!(
            aws.url_for("a.txt").unwrap(),
            "https://test-bucket.s3.us-east-1.amazonaws.com/a.txt"
        );
    }

    #[test]
    fn client_rejects_incomplete_configuration() {
        let mut config = test_config("http://127.0.0.1:9000".to_owned(), true);
        config.bucket.clear();
        assert!(
            S3Client::new(config)
                .unwrap_err()
                .to_string()
                .contains("missing bucket")
        );

        let mut config = test_config("http://127.0.0.1:9000".to_owned(), true);
        config.region.clear();
        assert!(
            S3Client::new(config)
                .unwrap_err()
                .to_string()
                .contains("missing region")
        );

        let mut config = test_config("http://127.0.0.1:9000".to_owned(), true);
        config.access_key.clear();
        assert!(
            S3Client::new(config)
                .unwrap_err()
                .to_string()
                .contains("missing access key")
        );

        let mut config = test_config("http://127.0.0.1:9000".to_owned(), true);
        config.secret_key.clear();
        assert!(
            S3Client::new(config)
                .unwrap_err()
                .to_string()
                .contains("missing secret key")
        );

        let mut config = test_config("http://127.0.0.1:9000/prefix".to_owned(), true);
        config.bucket = "bucket".to_owned();
        assert!(
            S3Client::new(config)
                .unwrap_err()
                .to_string()
                .contains("path prefixes")
        );
    }

    // -----------------------------------------------------------------
    // Mock S3 server
    // -----------------------------------------------------------------

    #[derive(Debug, Clone)]
    struct MockRequest {
        method: String,
        target: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    impl MockRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }

        fn path(&self) -> &str {
            self.target.split('?').next().unwrap_or("")
        }

        fn query(&self) -> &str {
            self.target.split_once('?').map(|(_, q)| q).unwrap_or("")
        }
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl MockResponse {
        fn empty(status: u16) -> Self {
            MockResponse {
                status,
                headers: vec![],
                body: vec![],
            }
        }

        fn xml(status: u16, body: String) -> Self {
            MockResponse {
                status,
                headers: vec![("content-type".to_owned(), "application/xml".to_owned())],
                body: body.into_bytes(),
            }
        }

        fn with_header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_owned(), value.to_owned()));
            self
        }
    }

    type Handler = Arc<dyn Fn(&MockRequest) -> MockResponse + Send + Sync>;

    struct MockServer {
        endpoint: String,
        requests: Arc<Mutex<Vec<MockRequest>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn spawn_mock(handler: Handler) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let mut socket = socket;
                    let Ok(request) = read_request(&mut socket).await else {
                        return;
                    };
                    recorded.lock().unwrap().push(request.clone());
                    let response = handler(&request);
                    write_response(socket, response).await;
                });
            }
        });

        MockServer {
            endpoint,
            requests,
            handle,
        }
    }

    async fn read_request(socket: &mut TcpStream) -> std::io::Result<MockRequest> {
        let mut raw = Vec::new();
        let mut buffer = [0u8; 4096];
        let header_end = loop {
            let read = socket.read(&mut buffer).await?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed before headers",
                ));
            }
            raw.extend_from_slice(&buffer[..read]);
            if let Some(position) = find_double_crlf(&raw) {
                break position;
            }
        };

        let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or_default().to_owned();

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
            let read = socket.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&buffer[..read]);
        }
        body.truncate(content_length);

        Ok(MockRequest {
            method,
            target,
            headers,
            body,
        })
    }

    fn find_double_crlf(data: &[u8]) -> Option<usize> {
        data.windows(4).position(|window| window == b"\r\n\r\n")
    }

    async fn write_response(mut socket: TcpStream, response: MockResponse) {
        let reason = match response.status {
            200 => "OK",
            204 => "No Content",
            403 => "Forbidden",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "OK",
        };
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            response.status,
            reason,
            response.body.len()
        );
        for (name, value) in &response.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(&response.body).await;
        let _ = socket.flush().await;
    }

    /// Recomputes the SigV4 signature from the received request and compares
    /// it with the `Authorization` header.
    fn verify_signature(request: &MockRequest, secret: &str, region: &str) -> Result<(), String> {
        let authorization = request
            .header("authorization")
            .ok_or_else(|| "missing Authorization header".to_owned())?;
        let (algorithm, rest) = authorization
            .split_once(' ')
            .ok_or_else(|| "malformed Authorization header".to_owned())?;
        if algorithm != SIGN_ALGORITHM {
            return Err(format!("unexpected algorithm {algorithm:?}"));
        }

        let mut credential = None;
        let mut signed_headers = None;
        let mut signature = None;
        for part in rest.split(", ") {
            let (name, value) = part
                .split_once('=')
                .ok_or_else(|| format!("malformed Authorization part {part:?}"))?;
            match name {
                "Credential" => credential = Some(value.to_owned()),
                "SignedHeaders" => signed_headers = Some(value.to_owned()),
                "Signature" => signature = Some(value.to_owned()),
                _ => {}
            }
        }
        let credential = credential.ok_or_else(|| "missing Credential".to_owned())?;
        let signed_headers = signed_headers.ok_or_else(|| "missing SignedHeaders".to_owned())?;
        let signature = signature.ok_or_else(|| "missing Signature".to_owned())?;

        let (access_key, date, credential_region, service, terminator) = {
            let parts: Vec<&str> = credential.split('/').collect();
            if parts.len() != 5 {
                return Err(format!("unexpected credential scope {credential:?}"));
            }
            (parts[0], parts[1], parts[2], parts[3], parts[4])
        };
        if access_key != ACCESS_KEY {
            return Err(format!("unexpected access key {access_key:?}"));
        }
        if credential_region != region || service != SERVICE || terminator != TERMINATOR {
            return Err(format!("unexpected credential scope {credential:?}"));
        }

        let datetime = request
            .header("x-amz-date")
            .ok_or_else(|| "missing x-amz-date".to_owned())?;
        if !datetime.starts_with(date) {
            return Err("x-amz-date does not match the credential date".to_owned());
        }

        let mut canonical_headers = String::new();
        let mut actual_signed_headers = Vec::new();
        for (name, value) in &request.headers {
            if name == "host" || name == "content-type" || name.starts_with("x-amz-") {
                actual_signed_headers.push(name.clone());
                canonical_headers.push_str(&format!(
                    "{}:{}\n",
                    name,
                    normalize_header_value(value)
                ));
            }
        }
        actual_signed_headers.sort();
        let actual_signed = actual_signed_headers.join(";");
        if actual_signed != signed_headers {
            return Err(format!(
                "signed headers mismatch: {actual_signed:?} != {signed_headers:?}"
            ));
        }

        let canonical_uri = request
            .path()
            .split('/')
            .map(|segment| uri_encode(&percent_decode(segment)))
            .collect::<Vec<_>>()
            .join("/");
        let canonical_query = canonical_query(request.query());
        let payload_hash = request
            .header("x-amz-content-sha256")
            .ok_or_else(|| "missing x-amz-content-sha256".to_owned())?;
        let canonical_request = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            request.method,
            canonical_uri,
            canonical_query,
            canonical_headers,
            actual_signed,
            payload_hash
        );

        let scope = format!("{date}/{credential_region}/{service}/{terminator}");
        let string_to_sign = format!(
            "{SIGN_ALGORITHM}\n{datetime}\n{scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );
        let date_key = hmac_sha256(format!("AWS4{secret}").as_bytes(), date.as_bytes());
        let region_key = hmac_sha256(&date_key, credential_region.as_bytes());
        let service_key = hmac_sha256(&region_key, service.as_bytes());
        let signing_key = hmac_sha256(&service_key, terminator.as_bytes());
        let expected = hex_lower(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
        if expected != signature {
            return Err(format!(
                "signature mismatch: {expected} != {signature}; canonical request:\n{canonical_request}"
            ));
        }

        Ok(())
    }

    fn canonical_query(raw: &str) -> String {
        if raw.is_empty() {
            return String::new();
        }
        let mut pairs = raw
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (
                    uri_encode(&percent_decode(key)),
                    uri_encode(&percent_decode(value)),
                )
            })
            .collect::<Vec<_>>();
        pairs.sort();
        pairs
            .into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("&")
    }

    // -----------------------------------------------------------------
    // Request-level tests
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn put_object_signs_path_headers_and_body() {
        let server = spawn_mock(Arc::new(|_request| MockResponse::empty(200))).await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true)).unwrap();

        let options = S3PutOptions::new("text/plain; charset=utf-8")
            .with_metadata("original-filename", "hello world.txt")
            .with_checksum_sha256();
        client
            .put_object("coll/rec/hello world.txt", b"test", &options)
            .await
            .unwrap();

        let requests = server.requests.lock().unwrap();
        let request = &requests[0];
        assert_eq!(request.method, "PUT");
        assert_eq!(request.path(), "/test-bucket/coll/rec/hello%20world.txt");
        assert_eq!(request.query(), "");
        assert_eq!(request.body, b"test");
        assert_eq!(
            request.header("content-type"),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            request.header("x-amz-meta-original-filename"),
            Some("hello world.txt")
        );
        assert_eq!(request.header("accept-encoding"), Some("identity"));
        assert_eq!(
            request.header("x-amz-content-sha256"),
            Some(UNSIGNED_PAYLOAD)
        );
        let expected_checksum =
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(b"test"));
        assert_eq!(
            request.header("x-amz-checksum-sha256"),
            Some(expected_checksum.as_str())
        );
        verify_signature(request, SECRET_KEY, REGION).unwrap();
        assert!(
            request
                .header("authorization")
                .unwrap()
                .starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/")
        );
    }

    #[tokio::test]
    async fn delete_object_is_signed_and_targets_the_key() {
        let server = spawn_mock(Arc::new(|_request| MockResponse::empty(204))).await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true)).unwrap();

        client
            .delete_object("coll/rec/hello_ab12cd34ef.txt")
            .await
            .unwrap();

        let requests = server.requests.lock().unwrap();
        let request = &requests[0];
        assert_eq!(request.method, "DELETE");
        assert_eq!(request.path(), "/test-bucket/coll/rec/hello_ab12cd34ef.txt");
        assert_eq!(request.body, b"");
        verify_signature(request, SECRET_KEY, REGION).unwrap();
    }

    #[tokio::test]
    async fn head_and_get_map_404_to_none() {
        let server = spawn_mock(Arc::new(|_request| {
            MockResponse::xml(
                404,
                "<Error><Code>NoSuchKey</Code><Message>missing</Message></Error>".to_owned(),
            )
        }))
        .await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true)).unwrap();

        assert!(client.head_object("missing.txt").await.unwrap().is_none());
        assert!(client.get_object("missing.txt").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn get_object_reads_body_and_metadata() {
        let server = spawn_mock(Arc::new(|_request| MockResponse {
            status: 200,
            headers: vec![
                ("content-type".to_owned(), "text/plain".to_owned()),
                (
                    "last-modified".to_owned(),
                    "Wed, 21 Oct 2015 07:28:00 GMT".to_owned(),
                ),
                ("etag".to_owned(), "\"abc\"".to_owned()),
                (
                    "x-amz-meta-original-filename".to_owned(),
                    "hello%20world.txt".to_owned(),
                ),
            ],
            body: b"hello".to_vec(),
        }))
        .await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true)).unwrap();

        let object = client.get_object("a.txt").await.unwrap().unwrap();
        assert_eq!(object.data, b"hello");
        assert_eq!(object.attributes.content_type, "text/plain");
        assert_eq!(object.attributes.size, 5);
        assert_eq!(
            object
                .attributes
                .metadata
                .get("original-filename")
                .map(String::as_str),
            Some("hello world.txt")
        );
        assert!(object.attributes.modified.is_some());
        assert_eq!(object.attributes.etag.as_deref(), Some("\"abc\""));
    }

    #[tokio::test]
    async fn get_object_to_writer_streams_into_a_file_and_enforces_the_budget() {
        let server = spawn_mock(Arc::new(|_request| MockResponse {
            status: 200,
            headers: vec![
                ("content-type".to_owned(), "application/zip".to_owned()),
                (
                    "last-modified".to_owned(),
                    "Wed, 21 Oct 2015 07:28:00 GMT".to_owned(),
                ),
            ],
            body: b"hello world".to_vec(),
        }))
        .await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.zip");

        let attributes = client
            .get_object_to_writer("a.zip", std::fs::File::create(&path).unwrap(), 1024)
            .await
            .unwrap()
            .expect("object exists");
        assert_eq!(attributes.content_type, "application/zip");
        assert_eq!(attributes.size, 11);
        assert!(attributes.modified.is_some());
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");

        // The byte budget aborts the transfer; only a partial file may be left
        // behind and the caller is responsible for removing it.
        let error = client
            .get_object_to_writer("a.zip", std::fs::File::create(&path).unwrap(), 5)
            .await
            .unwrap_err();
        assert!(matches!(error, S3Error::TooLarge { max: 5 }), "{error:?}");
        assert!(std::fs::read(&path).unwrap().len() <= 5);
    }

    #[tokio::test]
    async fn list_objects_follows_pagination_and_sends_expected_query() {
        let calls = Arc::new(Mutex::new(0u32));
        let calls_clone = Arc::clone(&calls);
        let server = spawn_mock(Arc::new(move |request| {
            let mut count = calls_clone.lock().unwrap();
            *count += 1;
            if *count == 1 {
                MockResponse::xml(
                    200,
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>test-bucket</Name>
  <Prefix>pb_settings_test_ab/</Prefix>
  <KeyCount>1</KeyCount>
  <MaxKeys>1000</MaxKeys>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>token-1</NextContinuationToken>
  <Contents>
    <Key>pb_settings_test_ab/a &amp; b.txt</Key>
    <LastModified>2015-10-21T07:28:00.000Z</LastModified>
    <ETag>&quot;etag-1&quot;</ETag>
    <Size>10</Size>
  </Contents>
</ListBucketResult>"#
                        .to_owned(),
                )
            } else {
                assert!(request.query().contains("continuation-token=token-1"));
                MockResponse::xml(
                    200,
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>test-bucket</Name>
  <IsTruncated>false</IsTruncated>
  <Contents>
    <Key>pb_settings_test_ab/b.txt</Key>
    <LastModified>2015-10-21T07:28:01.000Z</LastModified>
    <ETag>"etag-2"</ETag>
    <Size>20</Size>
  </Contents>
</ListBucketResult>"#
                        .to_owned(),
                )
            }
        }))
        .await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true)).unwrap();

        let objects = client.list_objects("pb_settings_test_ab/").await.unwrap();
        assert_eq!(objects.len(), 2);
        assert_eq!(objects[0].key, "pb_settings_test_ab/a & b.txt");
        assert_eq!(objects[0].size, 10);
        assert_eq!(objects[0].etag.as_deref(), Some("etag-1"));
        assert!(objects[0].modified.is_some());
        assert_eq!(objects[1].key, "pb_settings_test_ab/b.txt");
        assert_eq!(objects[1].size, 20);

        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path(), "/test-bucket/");
        let query = percent_decode(requests[0].query());
        assert!(query.contains("list-type=2"), "{query}");
        assert!(query.contains("max-keys=1000"), "{query}");
        assert!(query.contains("prefix=pb_settings_test_ab/"), "{query}");
        verify_signature(&requests[0], SECRET_KEY, REGION).unwrap();
        verify_signature(&requests[1], SECRET_KEY, REGION).unwrap();
    }

    #[tokio::test]
    async fn delete_prefix_lists_then_deletes_every_object() {
        let has_objects = Arc::new(Mutex::new(true));
        let has_objects_clone = Arc::clone(&has_objects);
        let server = spawn_mock(Arc::new(move |request| {
            if request.method == "GET" {
                if *has_objects_clone.lock().unwrap() {
                    MockResponse::xml(
                        200,
                        "<ListBucketResult><IsTruncated>false</IsTruncated>\
                         <Contents><Key>pb_test_ab/test.txt</Key><Size>4</Size></Contents>\
                         </ListBucketResult>"
                            .to_owned(),
                    )
                } else {
                    MockResponse::xml(
                        200,
                        "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>"
                            .to_owned(),
                    )
                }
            } else {
                *has_objects_clone.lock().unwrap() = false;
                MockResponse::empty(204)
            }
        }))
        .await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true)).unwrap();

        let deleted = client.delete_prefix("pb_test_ab").await.unwrap();
        assert_eq!(deleted, vec!["pb_test_ab/test.txt".to_owned()]);

        let requests = server.requests.lock().unwrap();
        let methods: Vec<&str> = requests.iter().map(|r| r.method.as_str()).collect();
        assert_eq!(methods, vec!["GET", "DELETE"]);
        assert_eq!(requests[1].path(), "/test-bucket/pb_test_ab/test.txt");
        verify_signature(&requests[1], SECRET_KEY, REGION).unwrap();
    }

    #[tokio::test]
    async fn response_error_display_matches_go() {
        let server = spawn_mock(Arc::new(|_request| {
            MockResponse::xml(
                403,
                "<Error><Code>AccessDenied</Code><Message>Access Denied</Message>\
                 <RequestId>req-1</RequestId></Error>"
                    .to_owned(),
            )
        }))
        .await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true)).unwrap();

        let error = client.delete_object("a.txt").await.unwrap_err();
        assert!(!error.is_not_found());
        let text = error.to_string();
        assert!(
            text.starts_with("403 AccessDenied: Access Denied\n(RAW: <Error>"),
            "{text}"
        );

        let parsed = S3ResponseError::from_body(
            StatusCode::NOT_FOUND,
            "<Error><Code>NoSuchKey</Code><Message>missing</Message></Error>".to_owned(),
        );
        assert!(S3Error::Response(parsed).is_not_found());
        assert_eq!(
            S3ResponseError::from_body(StatusCode::INTERNAL_SERVER_ERROR, String::new())
                .to_string(),
            "500 S3ResponseError"
        );
    }

    #[tokio::test]
    async fn virtual_hosted_style_signs_the_bucket_subdomain() {
        // `bucket.127.0.0.1` does not resolve, so only inspect the request the
        // client would build (and the signature helper) instead of sending it.
        let client =
            S3Client::new(test_config("https://s3.example.com".to_owned(), false)).unwrap();
        assert_eq!(
            client.url_for("a/b.txt").unwrap(),
            "https://test-bucket.s3.example.com/a/b.txt"
        );
        assert_eq!(hosts_for(&client), "test-bucket.s3.example.com");
    }

    fn hosts_for(client: &S3Client) -> String {
        client.request_authority()
    }

    #[derive(Debug, Clone, Default)]
    struct StoredObject {
        data: Vec<u8>,
        content_type: String,
        metadata: BTreeMap<String, String>,
    }

    /// A tiny in-memory S3 server backed by a `BTreeMap`, enough to exercise
    /// the blocking [`crate::ObjectStore`] wrapper end to end.
    fn in_memory_s3() -> (Handler, Arc<Mutex<BTreeMap<String, StoredObject>>>) {
        let objects: Arc<Mutex<BTreeMap<String, StoredObject>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let state = Arc::clone(&objects);
        let handler: Handler = Arc::new(move |request| {
            let mut objects = state.lock().unwrap();
            let key = request
                .path()
                .strip_prefix("/test-bucket/")
                .unwrap_or_default()
                .to_owned();
            match request.method.as_str() {
                "PUT" => {
                    if let Some(source) = request.header("x-amz-copy-source") {
                        let source = percent_decode(source);
                        let source_key = source
                            .split_once('/')
                            .map(|(_, key)| key.to_owned())
                            .unwrap_or_default();
                        let Some(copied) = objects.get(&source_key).cloned() else {
                            return MockResponse::xml(
                                404,
                                "<Error><Code>NoSuchKey</Code><Message>missing</Message></Error>"
                                    .to_owned(),
                            );
                        };
                        objects.insert(key, copied);
                        return MockResponse::empty(200);
                    }
                    let metadata = request
                        .headers
                        .iter()
                        .filter_map(|(name, value)| {
                            name.strip_prefix("x-amz-meta-")
                                .map(|key| (key.to_owned(), value.clone()))
                        })
                        .collect();
                    objects.insert(
                        key,
                        StoredObject {
                            data: request.body.clone(),
                            content_type: request.header("content-type").unwrap_or("").to_owned(),
                            metadata,
                        },
                    );
                    MockResponse::empty(200)
                }
                "HEAD" => match objects.get(&key) {
                    Some(object) => {
                        let mut response = MockResponse::empty(200)
                            .with_header("content-type", &object.content_type)
                            .with_header("content-length", &object.data.len().to_string());
                        for (name, value) in &object.metadata {
                            response = response.with_header(&format!("x-amz-meta-{name}"), value);
                        }
                        response
                    }
                    None => MockResponse::empty(404),
                },
                "GET" => {
                    if request.query().contains("list-type=2") {
                        let query = percent_decode(request.query());
                        let prefix = query
                            .split('&')
                            .find_map(|pair| pair.strip_prefix("prefix="))
                            .unwrap_or("");
                        let mut xml =
                            String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
                        for (key, object) in objects.iter() {
                            if key.starts_with(prefix) {
                                xml.push_str(&format!(
                                    "<Contents><Key>{}</Key><Size>{}</Size></Contents>",
                                    key.replace('&', "&amp;"),
                                    object.data.len()
                                ));
                            }
                        }
                        xml.push_str("</ListBucketResult>");
                        return MockResponse::xml(200, xml);
                    }
                    match objects.get(&key) {
                        Some(object) => MockResponse {
                            status: 200,
                            headers: vec![("content-type".to_owned(), object.content_type.clone())],
                            body: object.data.clone(),
                        },
                        None => MockResponse::xml(
                            404,
                            "<Error><Code>NoSuchKey</Code><Message>missing</Message></Error>"
                                .to_owned(),
                        ),
                    }
                }
                "DELETE" => {
                    objects.remove(&key);
                    MockResponse::empty(204)
                }
                _ => MockResponse::empty(400),
            }
        });
        (handler, objects)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn object_store_round_trips_through_the_blocking_bridge() {
        let (handler, objects) = in_memory_s3();
        let server = spawn_mock(handler).await;
        let store =
            crate::S3ObjectStore::new(test_config(server.endpoint.clone(), true)).expect("store");

        let options = crate::WriteOptions::new("text/plain")
            .with_metadata(crate::META_ORIGINAL_FILENAME, "hello world.txt");
        store
            .write("coll/rec/hello.txt", b"hello", &options)
            .unwrap();
        assert!(store.exists("coll/rec/hello.txt").unwrap());
        assert_eq!(store.read("coll/rec/hello.txt").unwrap().data, b"hello");

        let attributes = store.attributes("coll/rec/hello.txt").unwrap();
        assert_eq!(attributes.content_type, "text/plain");
        assert_eq!(
            attributes
                .metadata
                .get(crate::META_ORIGINAL_FILENAME)
                .map(String::as_str),
            Some("hello world.txt")
        );

        {
            let objects = objects.lock().unwrap();
            assert_eq!(
                objects["coll/rec/hello.txt"]
                    .metadata
                    .get("original-filename")
                    .map(String::as_str),
                Some("hello%20world.txt"),
                "metadata must be escaped like Go's s3blob driver"
            );
        }

        let listed = store.list("coll/").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "coll/rec/hello.txt");
        assert_eq!(listed[0].size, 5);

        store
            .copy("coll/rec/hello.txt", "coll/rec/copy.txt")
            .unwrap();
        assert_eq!(store.read("coll/rec/copy.txt").unwrap().data, b"hello");

        assert!(!store.exists("coll/rec/missing.txt").unwrap());
        assert!(store.attributes("coll/rec/missing.txt").is_err());

        assert_eq!(store.delete_prefix("coll/rec").unwrap().len(), 2);
        assert!(!store.exists("coll/rec/hello.txt").unwrap());
        assert!(store.delete_prefix("").is_err());
    }

    #[test]
    fn parse_list_page_handles_empty_and_truncated_pages() {
        let page = parse_list_page(
            "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
        )
        .unwrap();
        assert!(page.objects.is_empty());
        assert!(!page.is_truncated);

        assert!(parse_list_page("").is_err());
    }
}
