//! Minimal S3-compatible client with AWS Signature V4 request signing.
//!
//! This is a port of the subset of PocketBase's
//! `tools/filesystem/internal/s3blob` and `tools/filesystem/internal/s3blob/s3`
//! packages that Ferrobase needs:
//!
//! - [`S3Client::put_object`] — `PUT Object` for small payloads and a
//!   `CreateMultipartUpload` / `UploadPart` / `CompleteMultipartUpload` flow
//!   (with `AbortMultipartUpload` on failure) for payloads at or above the
//!   part size — Go's `s3.Uploader` switches at its 6 MiB `MinPartSize`
//!   default and enforces S3's 5 MiB non-final part minimum;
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
//! endpoint surfaces after `"failed to upload a test file: "`. `CopyObject`
//! (and `CompleteMultipartUpload`) answers with HTTP `200` plus an embedded
//! `<Error>` document when the provider fails after accepting the request;
//! such bodies are reported as errors as well (Go's uploader checks the
//! complete body for this).
//!
//! # Retries
//!
//! By default every request is attempted exactly once, matching PocketBase's
//! custom S3 client (which has no retry loop). This is observable: a transient
//! `500`/`503` fails the operation with the same error status/envelope as the
//! Go oracle instead of silently succeeding on a second attempt.
//!
//! Retries are an explicit opt-in: [`S3Client::with_retry_policy`] or the
//! `FERROBASE_S3_MAX_ATTEMPTS` environment variable. When enabled, only
//! idempotent requests (`GET`, `HEAD`, `PUT Object`, `PUT Object Part`,
//! `CopyObject`, `DELETE`) are retried for a network/transport failure, `408`,
//! `429`, or a retryable `5xx` (`500`/`502`/`503`/`504`) as well as S3's
//! `InternalError` / `SlowDown` / `ServiceUnavailable` / `RequestTimeout`
//! codes; `4xx` responses are never retried. The two non-idempotent multipart
//! calls (`CreateMultipartUpload` and `CompleteMultipartUpload`) are always
//! attempted once: retrying them could orphan an upload or turn a lost success
//! into a spurious failure; the surrounding upload aborts the multipart upload
//! on any permanent (or exhausted) part failure so no orphaned parts remain.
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

/// S3's minimum size for every multipart part except the last one.
pub const S3_MIN_PART_SIZE: usize = 5 * 1024 * 1024;
/// Go's `s3.defaultMinPartSize` (~6 MiB).
///
/// It is both the minimum payload size that triggers a multipart upload and
/// the size of every part except the (possibly smaller) last one, matching
/// `s3.Uploader`:
///
/// ```go
/// if len(initPart) < u.MinPartSize {
///     return u.singleUpload(...)
/// }
/// ```
pub const DEFAULT_MULTIPART_PART_SIZE: usize = 6 << 20;
/// S3's hard limit on the number of parts in one multipart upload.
const MAX_MULTIPART_PARTS: usize = 10_000;
/// Maximum number of `UploadPart` requests in flight, matching Go's
/// `s3.defaultMaxConcurrency` (one part worker plus the first part).
const MULTIPART_CONCURRENCY: usize = 5;
/// Size of one chunk pushed into a streamed object body.
const STREAM_CHUNK_SIZE: usize = 64 * 1024;
/// Number of streamed chunks buffered ahead of the consumer. Bounds the
/// per-download memory at `STREAM_CHUNK_SIZE * OBJECT_STREAM_BUFFER`.
pub(crate) const OBJECT_STREAM_BUFFER: usize = 8;

/// Sender half of a streamed object body (chunks plus a terminal error).
pub(crate) type ObjectStreamSender =
    tokio::sync::mpsc::Sender<std::result::Result<Vec<u8>, S3Error>>;

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Bounds and delays for automatic retries of transient failures.
///
/// PocketBase's S3 client issues every request exactly once: its custom
/// SigV4 sender has no retry loop, so a transient `500`/`503` fails the
/// operation immediately. The default policy therefore does **not** retry,
/// which keeps the failure/observability contract identical to Go.
///
/// Retries remain available as an explicit opt-in through
/// [`S3Client::with_retry_policy`] or the [`S3_RETRY_MAX_ATTEMPTS_ENV`]
/// environment variable (for example `FERROBASE_S3_MAX_ATTEMPTS=4`). When
/// enabled, only idempotent requests are retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3RetryPolicy {
    /// Total number of attempts, including the first one (at least 1).
    pub max_attempts: u32,
    /// Delay before the second attempt. Doubles after each failure.
    pub base_delay: Duration,
    /// Upper bound for the exponential backoff delay.
    pub max_delay: Duration,
}

/// Environment variable that opts into transient-failure retries.
///
/// Unset (the default) means "one attempt", matching PocketBase. A value of
/// `N` means at most `N` total attempts (values below 1 are clamped to 1).
pub const S3_RETRY_MAX_ATTEMPTS_ENV: &str = "FERROBASE_S3_MAX_ATTEMPTS";

impl Default for S3RetryPolicy {
    fn default() -> Self {
        S3RetryPolicy::none()
    }
}

impl S3RetryPolicy {
    /// Creates a policy that never retries, matching PocketBase's S3 client.
    pub fn none() -> Self {
        S3RetryPolicy {
            max_attempts: 1,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(2),
        }
    }

    /// Creates a retrying policy with the given total attempt count.
    pub fn with_max_attempts(max_attempts: u32) -> Self {
        S3RetryPolicy {
            max_attempts: max_attempts.max(1),
            ..S3RetryPolicy::none()
        }
    }

    /// Builds the policy from [`S3_RETRY_MAX_ATTEMPTS_ENV`].
    ///
    /// The default (no environment variable) is [`S3RetryPolicy::none`].
    fn from_env() -> Self {
        match std::env::var(S3_RETRY_MAX_ATTEMPTS_ENV) {
            Ok(value) => match value.trim().parse::<u32>() {
                Ok(attempts) => S3RetryPolicy::with_max_attempts(attempts),
                Err(_) => S3RetryPolicy::none(),
            },
            Err(_) => S3RetryPolicy::none(),
        }
    }

    /// Returns the backoff delay after the `failed_attempt`-th failed attempt
    /// (1-based): `base_delay * 2^(n-1)`, clamped to `max_delay`.
    fn delay_after(&self, failed_attempt: u32) -> Duration {
        let exponent = failed_attempt.saturating_sub(1).min(20);
        let factor = 1u32 << exponent;
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }
}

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
    /// An operation on one object failed; wrapped with Go's
    /// `[key: <object>]` prefix (`tools/filesystem/blob/bucket.go`'s
    /// `wrapError`).
    #[error("[key: {key}] {source}")]
    Key {
        /// The object key the failed operation targeted.
        key: String,
        /// The underlying driver error.
        #[source]
        source: Box<S3Error>,
    },
}

impl S3Error {
    /// Returns `true` when the error describes a missing object or bucket.
    ///
    /// PocketBase's driver treats `404`, `NoSuchBucket`, `NoSuchKey` and
    /// `NotFound` as `blob.ErrNotFound`.
    pub fn is_not_found(&self) -> bool {
        match self {
            S3Error::Key { source, .. } => source.is_not_found(),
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

    /// Returns `true` when retrying the same request may succeed.
    ///
    /// Transient failures are network/transport errors, throttling (`429`),
    /// request timeouts (`408`) and the retryable server errors S3 documents
    /// (`500`, `502`, `503`, `504`, plus the `InternalError` / `SlowDown` /
    /// `ServiceUnavailable` / `RequestTimeout` codes some providers only
    /// convey in the XML body). Client errors (`4xx`) are permanent and never
    /// retried.
    pub fn is_transient(&self) -> bool {
        match self {
            S3Error::Key { source, .. } => source.is_transient(),
            S3Error::Transport(_) => true,
            S3Error::TooLarge { .. } => false,
            S3Error::Response(error) => {
                // A successful status with an embedded `<Error>` body (see
                // `S3Response::embedded_error`) already reached the provider;
                // it is not retried and must not be classified as transient.
                if error.status < 400 {
                    return false;
                }
                matches!(error.status, 408 | 429 | 500 | 502 | 503 | 504)
                    || matches!(
                        error.code.as_str(),
                        "InternalError" | "SlowDown" | "ServiceUnavailable" | "RequestTimeout"
                    )
            }
            S3Error::Config(_) | S3Error::Protocol(_) | S3Error::Internal(_) => false,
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
    retry: S3RetryPolicy,
    multipart_part_size: usize,
}

impl fmt::Debug for S3Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Client")
            .field("bucket", &self.config.bucket)
            .field("region", &self.config.region)
            .field("endpoint", &self.config.endpoint)
            .field("force_path_style", &self.config.force_path_style)
            .field("multipart_part_size", &self.multipart_part_size)
            .field("retry", &self.retry)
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
            retry: S3RetryPolicy::from_env(),
            multipart_part_size: DEFAULT_MULTIPART_PART_SIZE,
        })
    }

    /// Returns the configuration the client was created with.
    pub fn config(&self) -> &S3Config {
        &self.config
    }

    /// Replaces the retry policy used for transient failures.
    ///
    /// Use `S3RetryPolicy::none()` (or `max_attempts: 1`) to disable retries.
    pub fn with_retry_policy(mut self, retry: S3RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Overrides the multipart part size (defaults to Go's 6 MiB).
    ///
    /// The value is raised to S3's 5 MiB minimum because every part except
    /// the last one must be at least that large. The part size is also the
    /// payload size at which [`S3Client::put_object`] switches from a single
    /// `PUT Object` to a multipart upload, matching Go's `s3.Uploader`.
    pub fn with_multipart_part_size(mut self, part_size: usize) -> Self {
        self.multipart_part_size = part_size.max(S3_MIN_PART_SIZE);
        self
    }

    /// Returns the multipart part size currently configured.
    pub fn multipart_part_size(&self) -> usize {
        self.multipart_part_size
    }

    /// Returns the URL of `key` (mostly useful for diagnostics and tests).
    pub fn url_for(&self, key: &str) -> Result<String, S3Error> {
        let path = self.object_path(key);
        self.build_url(&path, "")
    }

    /// Uploads `data` to `key`, switching to a multipart upload for payloads
    /// at or above the multipart part size (6 MiB by default, like Go's
    /// `s3.Uploader`).
    ///
    /// Small payloads are a single retried `PUT Object`. Larger payloads use
    /// `CreateMultipartUpload` + `UploadPart` + `CompleteMultipartUpload`;
    /// if any step fails the upload is aborted (`AbortMultipartUpload`) so no
    /// orphaned parts are left in the bucket. `Content-Type` and
    /// `x-amz-meta-*` headers are applied to the multipart init request, which
    /// is where S3 reads them for the final object.
    ///
    /// `checksum_sha256` / `content_md5` are only meaningful for a single
    /// `PUT Object`; S3 rejects them on `CreateMultipartUpload`, so the
    /// multipart path omits those headers (Go's uploader does the same).
    pub async fn put_object(
        &self,
        key: &str,
        data: &[u8],
        options: &S3PutOptions,
    ) -> Result<(), S3Error> {
        if data.len() >= self.multipart_part_size {
            return self.put_object_multipart(key, data, options).await;
        }

        let path = self.object_path(key);
        let mut headers = self.object_headers(options);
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

    /// `Content-Type` plus `x-amz-meta-*` headers for an object write.
    fn object_headers(&self, options: &S3PutOptions) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if !options.content_type.is_empty() {
            headers.push(("content-type".to_owned(), options.content_type.clone()));
        }
        for (name, value) in &options.metadata {
            headers.push((format!("{META_PREFIX}{name}"), value.clone()));
        }
        headers
    }

    /// Performs a chunked upload mirroring Go's `s3.Uploader`.
    async fn put_object_multipart(
        &self,
        key: &str,
        data: &[u8],
        options: &S3PutOptions,
    ) -> Result<(), S3Error> {
        let part_size = self.multipart_part_size.max(S3_MIN_PART_SIZE);
        let part_count = data.len().div_ceil(part_size);
        if part_count > MAX_MULTIPART_PARTS {
            return Err(S3Error::Config(format!(
                "object is too large for a multipart upload: {part_count} parts (max {MAX_MULTIPART_PARTS})"
            )));
        }

        let path = self.object_path(key);
        let upload_id = self
            .create_multipart_upload(&path, &self.object_headers(options))
            .await?;

        // Go's `s3blob` writer passes the object headers as `reqOptions`, which
        // its uploader applies to *every* multipart request. Only the
        // `Content-Type` is observable on the wire (metadata is set exclusively
        // on the init request and the other header options are empty for
        // record files), so parts/complete repeat it too.
        let content_type = if options.content_type.is_empty() {
            Vec::new()
        } else {
            vec![("content-type".to_owned(), options.content_type.clone())]
        };

        let outcome = async {
            let parts = self
                .upload_multipart_parts(&path, &upload_id, data, part_size, &content_type)
                .await?;
            self.complete_multipart_upload(&path, &upload_id, &parts, &content_type)
                .await
        }
        .await;

        match outcome {
            Ok(()) => Ok(()),
            Err(error) => {
                // Best effort: the original error is the one the caller cares
                // about, but the abort must still happen so the bucket does
                // not keep the uploaded parts forever.
                let _ = self.abort_multipart_upload(&path, &upload_id).await;
                Err(error)
            }
        }
    }

    /// `CreateMultipartUpload`: `POST /key?uploads`.
    ///
    /// Not retried because a retry after a lost response would create a
    /// second upload id and orphan the first one.
    async fn create_multipart_upload(
        &self,
        path: &str,
        headers: &[(String, String)],
    ) -> Result<String, S3Error> {
        let query = vec![("uploads".to_owned(), String::new())];
        let response = self
            .execute_no_retry(Method::POST, path, &query, headers, Vec::new())
            .await?;
        let body = String::from_utf8_lossy(&response.body);
        let upload_id = xml_tag(&body, "UploadId").unwrap_or_default();
        if upload_id.is_empty() {
            return Err(S3Error::Protocol(
                "S3 CreateMultipartUpload response is missing UploadId".to_owned(),
            ));
        }
        Ok(upload_id)
    }

    /// Uploads the parts and returns them for the complete request.
    ///
    /// Parts are sent concurrently with at most [`MULTIPART_CONCURRENCY`]
    /// requests in flight, mirroring Go's `s3.Uploader`: one goroutine uploads
    /// the pre-read first part and `MaxConcurrency - 1` workers pull the
    /// remaining chunks through a shared reader (the default is 5). Two
    /// consequences of that shape are observable and intentionally preserved:
    ///
    /// - the wire order of the `UploadPart` requests is not the part order
    ///   (the `CompleteMultipartUpload` body sorts them ascending, like Go's
    ///   `slices.SortFunc`);
    /// - a failed part does not cancel its siblings: the failing worker stops,
    ///   the others keep draining the payload and the in-flight requests are
    ///   awaited before the abort, so the failure-path request count matches
    ///   Go's (at most `MaxConcurrency` failed part attempts, not one attempt
    ///   per queued part).
    ///
    /// Each in-flight part owns a copy of its chunk, so the extra memory is
    /// bounded by `MULTIPART_CONCURRENCY * part_size` (the same bound as Go's
    /// one `make([]byte, MinPartSize)` buffer per worker); downloads never use
    /// this path.
    async fn upload_multipart_parts(
        &self,
        path: &str,
        upload_id: &str,
        data: &[u8],
        part_size: usize,
        headers: &[(String, String)],
    ) -> Result<Vec<MultipartPart>, S3Error> {
        use futures_util::StreamExt as _;

        let part_count = data.len().div_ceil(part_size);
        // Go's `s3.Uploader` starts one goroutine for the pre-read first part
        // and `MaxConcurrency - 1` workers that pull the remaining parts
        // through a shared (mutex-guarded) reader. A worker that fails stops,
        // but its siblings are not cancelled and keep draining the payload;
        // `errgroup.Wait` still waits for the requests that are in flight.
        //
        // Reproducing that worker shape (instead of one future per part with
        // `buffer_unordered`) keeps the failure-path request count identical:
        // at most `MULTIPART_CONCURRENCY` `UploadPart` attempts, while an
        // all-parts-failing upload would otherwise keep launching every queued
        // part after the first worker had already failed.
        let next = std::sync::atomic::AtomicUsize::new(1);
        let next = &next;
        let mut uploads = futures_util::stream::FuturesUnordered::new();
        for worker in 0..MULTIPART_CONCURRENCY {
            uploads.push(async move {
                let mut assigned = Vec::new();
                if worker == 0 {
                    // The dedicated first-part goroutine: it uploads the
                    // pre-read chunk and exits.
                    assigned.push(
                        self.upload_multipart_part(path, upload_id, data, part_size, headers, 0)
                            .await?,
                    );
                } else {
                    // A worker draining the remaining chunks in ascending
                    // order; it stops at its own first error.
                    loop {
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if index >= part_count {
                            break;
                        }
                        assigned.push(
                            self.upload_multipart_part(
                                path, upload_id, data, part_size, headers, index,
                            )
                            .await?,
                        );
                    }
                }
                Ok::<Vec<MultipartPart>, S3Error>(assigned)
            });
        }

        let mut parts = Vec::with_capacity(part_count);
        let mut first_error: Option<S3Error> = None;
        while let Some(result) = uploads.next().await {
            match result {
                Ok(assigned) => parts.extend(assigned),
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        // The list of parts must be sorted in ascending order.
        parts.sort_by_key(|part| part.part_number);
        Ok(parts)
    }

    /// Uploads one chunk (`UploadPart`), returning its ETag.
    ///
    /// `index` is zero-based; the wire part number is `index + 1`.
    async fn upload_multipart_part(
        &self,
        path: &str,
        upload_id: &str,
        data: &[u8],
        part_size: usize,
        headers: &[(String, String)],
        index: usize,
    ) -> Result<MultipartPart, S3Error> {
        let part_number = index + 1;
        let start = index * part_size;
        let end = (start + part_size).min(data.len());
        let query = vec![
            ("partNumber".to_owned(), part_number.to_string()),
            ("uploadId".to_owned(), upload_id.to_owned()),
        ];
        let response = self
            .execute(
                Method::PUT,
                path,
                &query,
                headers,
                data[start..end].to_vec(),
            )
            .await?;
        let etag = header_string(&response.headers, "etag");
        if etag.is_empty() {
            return Err(S3Error::Protocol(format!(
                "S3 UploadPart {part_number} response is missing the ETag header"
            )));
        }
        Ok(MultipartPart { part_number, etag })
    }

    /// `CompleteMultipartUpload`: `POST /key?uploadId=...` with the XML part
    /// list.
    ///
    /// Not retried (a second complete would answer `NoSuchUpload` if the lost
    /// first request actually succeeded). A `200` response with an embedded
    /// `<Error>` body is reported as an error, like Go's uploader.
    async fn complete_multipart_upload(
        &self,
        path: &str,
        upload_id: &str,
        parts: &[MultipartPart],
        headers: &[(String, String)],
    ) -> Result<(), S3Error> {
        let query = vec![("uploadId".to_owned(), upload_id.to_owned())];
        let body = complete_multipart_body(parts);
        let response = self
            .execute_no_retry(Method::POST, path, &query, headers, body.into_bytes())
            .await?;
        match response.embedded_error() {
            Some(error) => Err(S3Error::Response(error)),
            None => Ok(()),
        }
    }

    /// `AbortMultipartUpload`: `DELETE /key?uploadId=...`.
    ///
    /// Best effort. The request is idempotent so transient failures are
    /// retried by [`S3Client::execute`].
    async fn abort_multipart_upload(&self, path: &str, upload_id: &str) -> Result<(), S3Error> {
        let query = vec![("uploadId".to_owned(), upload_id.to_owned())];
        self.execute(Method::DELETE, path, &query, &[], Vec::new())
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

    /// Starts a streamed `GET Object` at `offset` and returns its headers.
    ///
    /// The body is not buffered: a background task on the current Tokio
    /// runtime pushes bounded chunks into `sender` as they arrive from the
    /// socket, and stops as soon as the receiver is dropped (client
    /// disconnect). `offset > 0` is sent as a single `Range: bytes=<offset>-`
    /// request, which is what makes a remote `Range` download transfer only
    /// the requested tail; providers that ignore the header are handled by
    /// discarding the leading `offset` bytes client-side.
    ///
    /// `Ok(None)` means the object does not exist. Any other failure is
    /// returned before the first chunk (nothing is sent to `sender` in that
    /// case), so an error is always observable as an `Err` from this call.
    pub(crate) async fn stream_object(
        &self,
        key: &str,
        offset: u64,
        sender: &ObjectStreamSender,
    ) -> Result<Option<S3HeadObject>, S3Error> {
        let path = self.object_path(key);
        let headers = if offset > 0 {
            vec![("range".to_owned(), format!("bytes={offset}-"))]
        } else {
            Vec::new()
        };
        let response = match self
            .send_request(Method::GET, &path, &[], &headers, Vec::new())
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

        let content_length = response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        // A `206` carries the total object size in `Content-Range`; a `200`
        // answer to a ranged request means the provider ignored the header
        // and the body starts at zero (the pump skips the prefix).
        let content_range = header_string(response.headers(), "content-range");
        let (skip, size) = match parse_content_range(&content_range) {
            Some((start, total)) => (offset.saturating_sub(start), total),
            None if status == StatusCode::PARTIAL_CONTENT => {
                (0, offset.saturating_add(content_length))
            }
            None => (offset, content_length),
        };

        let attributes = S3HeadObject {
            content_type: header_string(response.headers(), "content-type"),
            size: i64::try_from(size).unwrap_or(i64::MAX),
            modified: parse_http_date(&header_string(response.headers(), "last-modified")),
            etag: response
                .headers()
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            metadata: metadata_from_headers(response.headers()),
        };

        let sender = sender.clone();
        tokio::spawn(async move {
            stream_response_body(response, skip, sender).await;
        });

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
    ///
    /// Some S3-compatible providers answer `CopyObject` with HTTP `200` and an
    /// `<Error>` XML body when the copy fails asynchronously. Such a response
    /// is treated as a failure (the Go driver's caller relies on `200` meaning
    /// a completed copy).
    pub async fn copy_object(&self, source_key: &str, dest_key: &str) -> Result<(), S3Error> {
        let path = self.object_path(dest_key);
        let source = format!(
            "{}/{}",
            self.config.bucket,
            source_key.trim_start_matches('/')
        );
        let headers = vec![("x-amz-copy-source".to_owned(), uri_encode(&source))];
        let response = self
            .execute(Method::PUT, &path, &[], &headers, Vec::new())
            .await?;
        match response.embedded_error() {
            Some(error) => Err(S3Error::Response(error)),
            None => Ok(()),
        }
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
    ///
    /// Like Go, it also issues a `DELETE` for the prefix directory itself (when
    /// the prefix ends with `/`) and for every parent directory of a deleted
    /// object, deepest first. S3 has no real directories, so these are
    /// best-effort deletes of directory-marker keys; skipping them would make
    /// the request sequence diverge from PocketBase.
    pub async fn delete_prefix(&self, prefix: &str) -> Result<Vec<String>, S3Error> {
        if prefix.is_empty() {
            return Err(S3Error::Config("prefix mustn't be empty".into()));
        }

        let is_prefix_dir = prefix.ends_with('/');
        let mut dirs = std::collections::BTreeSet::new();
        if is_prefix_dir {
            dirs.insert(prefix.trim_end_matches('/').to_owned());
        }

        let mut deleted = Vec::new();
        for object in self.list_objects(prefix).await? {
            // Go's `filesystem.System.DeletePrefix` deletes each object through
            // `blob.Bucket.Delete`, which wraps a failure with the object key;
            // the settings S3 probe surfaces that text verbatim.
            self.delete_object(&object.key)
                .await
                .map_err(|source| S3Error::Key {
                    key: object.key.clone(),
                    source: Box::new(source),
                })?;
            if is_prefix_dir && let Some(index) = object.key.rfind('/') {
                dirs.insert(object.key[..index].to_owned());
            }
            deleted.push(object.key);
        }

        // Deepest child first, exactly like Go's stable length sort.
        let mut dirs: Vec<String> = dirs.into_iter().filter(|dir| !dir.is_empty()).collect();
        dirs.sort_by_key(|dir| std::cmp::Reverse(dir.matches('/').count()));
        for dir in dirs {
            let _ = self.delete_object(&dir).await;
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

    /// Sends an idempotent request, retrying transient failures.
    async fn execute(
        &self,
        method: Method,
        decoded_path: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<S3Response, S3Error> {
        self.execute_with_retry(method, decoded_path, query, extra_headers, body, true)
            .await
    }

    /// Sends a request that must not be retried (the multipart init/complete
    /// calls, whose retry semantics are not idempotent).
    async fn execute_no_retry(
        &self,
        method: Method,
        decoded_path: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<S3Response, S3Error> {
        self.execute_with_retry(method, decoded_path, query, extra_headers, body, false)
            .await
    }

    async fn execute_with_retry(
        &self,
        method: Method,
        decoded_path: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        body: Vec<u8>,
        retry_transient: bool,
    ) -> Result<S3Response, S3Error> {
        let max_attempts = if retry_transient {
            self.retry.max_attempts.max(1)
        } else {
            1
        };
        let mut attempt: u32 = 0;
        let mut body = body;
        loop {
            attempt += 1;
            // The body is moved into the request; a retry needs its own copy.
            // The default policy (`max_attempts == 1`, matching PocketBase)
            // therefore never copies the payload.
            let attempt_body = if attempt < max_attempts {
                body.clone()
            } else {
                std::mem::take(&mut body)
            };
            match self
                .execute_once(
                    method.clone(),
                    decoded_path,
                    query,
                    extra_headers,
                    attempt_body,
                )
                .await
            {
                Ok(response) => return Ok(response),
                Err(error) => {
                    if attempt >= max_attempts || !error.is_transient() {
                        return Err(error);
                    }
                    tokio::time::sleep(self.retry.delay_after(attempt)).await;
                }
            }
        }
    }

    async fn execute_once(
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

        Ok(S3Response {
            status,
            headers,
            body,
        })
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
        // SigV4 canonicalizes every pair as `name=value` (so `?uploads` and
        // `?uploads=` sign identically), but Go's client sends a bare
        // `?uploads` on the wire. Keep that shape so captured/signed requests
        // match PocketBase byte-for-byte.
        let canonical_query = ordered_query
            .iter()
            .map(|(key, value)| format!("{}={}", uri_encode(key), uri_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let wire_query = ordered_query
            .iter()
            .map(|(key, value)| {
                if value.is_empty() {
                    uri_encode(key)
                } else {
                    format!("{}={}", uri_encode(key), uri_encode(value))
                }
            })
            .collect::<Vec<_>>()
            .join("&");

        let url_string = self.build_url(decoded_path, &wire_query)?;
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
            canonical_query: &canonical_query,
            headers: &signed_header_values,
            payload_hash: UNSIGNED_PAYLOAD,
            datetime,
            region: self.config.region.trim(),
            access_key: self.config.access_key.trim(),
            secret_key: &self.config.secret_key,
        });

        let mut request = self.http.request(method.clone(), url.clone());
        for (name, value) in extra_headers {
            request = request.header(name.as_str(), value.as_str());
        }
        request = request
            .header("accept-encoding", "identity")
            .header("x-amz-date", datetime_string)
            .header("x-amz-content-sha256", UNSIGNED_PAYLOAD)
            .header("authorization", signed.authorization);

        if method == Method::PUT || method == Method::POST {
            request = request.body(body);
        }

        let response = request
            .send()
            .await
            .map_err(|error| transport_error(&method, &url, &error))?;

        Ok(response)
    }
}

/// Formats a transport failure the way Go's `net/http` client does.
///
/// Go's `http.Client.Do` wraps the underlying network error in
/// `Method "url": <net error>`, e.g.
/// `Put "http://127.0.0.1:1/bucket/key": dial tcp 127.0.0.1:1: connect:
/// connection refused`. Exposing reqwest's own wording (`error sending request
/// for url (...)`) leaked into `/api/settings/test/s3`; this maps the common
/// dial failures back to the orchestrator-compatible text.
fn transport_error(method: &Method, url: &Url, error: &reqwest::Error) -> S3Error {
    let Some(reason) = dial_error_reason(url, error) else {
        return S3Error::Transport(error.to_string());
    };

    let verb = match *method {
        Method::GET => "Get",
        Method::POST => "Post",
        Method::PUT => "Put",
        Method::DELETE => "Delete",
        Method::HEAD => "Head",
        Method::PATCH => "Patch",
        _ => return S3Error::Transport(error.to_string()),
    };

    S3Error::Transport(format!("{verb} \"{url}\": {reason}"))
}

/// Returns Go's wording for the dial/connect failure behind `error`, if the
/// error is one of the recognized network failures.
fn dial_error_reason(url: &Url, error: &reqwest::Error) -> Option<String> {
    let host = url.host_str().unwrap_or_default();
    let address = match url.port_or_known_default() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };

    // Collect the source chain: reqwest hides the hyper/io error behind
    // several layers and the io kind is the most reliable discriminator.
    let mut io_kind = None;
    let mut messages = Vec::new();
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    while let Some(cause) = source {
        if io_kind.is_none() {
            io_kind = cause
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind);
        }
        messages.push(cause.to_string());
        source = std::error::Error::source(cause);
    }
    let haystack = format!("{error} {}", messages.join(" ")).to_ascii_lowercase();

    if error.is_timeout()
        || io_kind == Some(std::io::ErrorKind::TimedOut)
        || haystack.contains("timed out")
    {
        return Some(format!("dial tcp {address}: i/o timeout"));
    }

    if haystack.contains("dns")
        || haystack.contains("failed to lookup")
        || haystack.contains("nodename nor servname")
        || haystack.contains("name or service not known")
        || haystack.contains("no such host")
    {
        // Go omits the port for DNS failures.
        return Some(format!("dial tcp: lookup {host}: no such host"));
    }

    match io_kind {
        Some(std::io::ErrorKind::ConnectionRefused) => {
            return Some(format!("dial tcp {address}: connect: connection refused"));
        }
        Some(std::io::ErrorKind::NetworkUnreachable) => {
            return Some(format!(
                "dial tcp {address}: connect: network is unreachable"
            ));
        }
        Some(std::io::ErrorKind::HostUnreachable) => {
            return Some(format!("dial tcp {address}: connect: no route to host"));
        }
        _ => {}
    }

    if haystack.contains("connection refused") {
        return Some(format!("dial tcp {address}: connect: connection refused"));
    }

    None
}

/// A multipart part that has been uploaded successfully.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MultipartPart {
    part_number: usize,
    etag: String,
}

/// Builds the `CompleteMultipartUpload` request body, mirroring Go's
/// `s3.Uploader.multipartComplete` document.
fn complete_multipart_body(parts: &[MultipartPart]) -> String {
    let mut xml =
        String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><CompleteMultipartUpload>");
    for part in parts {
        xml.push_str("<Part><PartNumber>");
        xml.push_str(&part.part_number.to_string());
        xml.push_str("</PartNumber><ETag>");
        xml.push_str(&xml_escape(&part.etag));
        xml.push_str("</ETag></Part>");
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}

/// Escapes the five XML predefined entities in text content.
fn xml_escape(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            _ => output.push(character),
        }
    }
    output
}

/// Raw HTTP response returned by [`S3Client::execute`].
struct S3Response {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl S3Response {
    /// Returns the `<Error>` document embedded in an otherwise successful
    /// (`2xx`) response, if any.
    ///
    /// `CopyObject` and `CompleteMultipartUpload` are documented to answer
    /// `200` with an `<Error>` body on some failures — notably when S3 has to
    /// process the object asynchronously or when the provider proxies the
    /// request. Go's uploader explicitly inspects the complete response body
    /// for this ("we don't need the body but because S3 chunks processing can
    /// fail with 200 we need to check for an error response").
    fn embedded_error(&self) -> Option<S3ResponseError> {
        if !self.status.is_success() {
            return None;
        }
        let text = String::from_utf8_lossy(&self.body);
        if !is_error_document(&text) {
            return None;
        }
        Some(S3ResponseError::from_body(self.status, text.into_owned()))
    }
}

/// Returns `true` when `xml` is an S3 `<Error>` document (optionally preceded
/// by an XML declaration and/or whitespace).
fn is_error_document(xml: &str) -> bool {
    let trimmed = xml.trim_start();
    let after_declaration = match trimmed.strip_prefix("<?xml") {
        Some(rest) => match rest.find("?>") {
            Some(end) => rest[end + 2..].trim_start(),
            None => return false,
        },
        None => trimmed,
    };
    match after_declaration.strip_prefix("<Error") {
        Some(rest) => rest
            .chars()
            .next()
            .is_some_and(|next| next == '>' || next.is_whitespace()),
        None => false,
    }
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

/// Parses `Content-Range: bytes <start>-<end>/<total>` (and the `bytes */<total>`
/// form) into the returned range start and the total object size.
fn parse_content_range(value: &str) -> Option<(u64, u64)> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let total: u64 = total.trim().parse().ok()?;
    let range = range.trim();
    if range == "*" {
        return Some((0, total));
    }
    let (start, _end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    Some((start, total))
}

/// Pushes the body of `response` into `sender` in bounded chunks.
///
/// The first `skip` bytes are discarded (a provider that ignored a ranged
/// request answers `200` with the full object). Returning early after a send
/// failure drops the response, which closes the connection.
async fn stream_response_body(
    mut response: reqwest::Response,
    mut skip: u64,
    sender: ObjectStreamSender,
) {
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let mut start = 0usize;
                if skip > 0 {
                    let discarded = usize::try_from(skip).unwrap_or(usize::MAX).min(chunk.len());
                    skip -= discarded as u64;
                    start = discarded;
                    if start == chunk.len() {
                        continue;
                    }
                }
                for piece in chunk[start..].chunks(STREAM_CHUNK_SIZE) {
                    if sender.send(Ok(piece.to_vec())).await.is_err() {
                        return;
                    }
                }
            }
            Ok(None) => return,
            Err(error) => {
                let _ = sender
                    .send(Err(S3Error::Transport(error.to_string())))
                    .await;
                return;
            }
        }
    }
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

        // The per-object key wrapper is transparent for classification and
        // renders exactly like Go's `[key: <object>]` prefix.
        let keyed = S3Error::Key {
            key: "a.txt".to_owned(),
            source: Box::new(S3Error::Transport("connection reset".to_owned())),
        };
        assert!(keyed.is_transient());
        assert_eq!(keyed.to_string(), "[key: a.txt] connection reset");
        let keyed_missing = S3Error::Key {
            key: "a.txt".to_owned(),
            source: Box::new(S3Error::Response(S3ResponseError::from_body(
                StatusCode::NOT_FOUND,
                String::new(),
            ))),
        };
        assert!(keyed_missing.is_not_found());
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
    async fn object_store_wraps_per_object_errors_with_the_key() {
        let server = spawn_mock(Arc::new(|request| {
            if request.method == "GET" && request.query().contains("list-type=2") {
                MockResponse::xml(
                    200,
                    "<ListBucketResult><IsTruncated>false</IsTruncated>\
                     <Contents><Key>coll/rec/a.txt</Key><Size>1</Size></Contents>\
                     </ListBucketResult>"
                        .to_owned(),
                )
            } else {
                MockResponse::xml(
                    500,
                    "<Error><Code>InternalError</Code><Message>boom</Message></Error>".to_owned(),
                )
            }
        }))
        .await;
        let store =
            crate::S3ObjectStore::new(test_config(server.endpoint.clone(), true)).expect("store");

        let errors = [
            store.read("coll/rec/a.txt").unwrap_err(),
            store.open("coll/rec/a.txt").unwrap_err(),
            store.open_range("coll/rec/a.txt", 1).unwrap_err(),
            store
                .read_to_writer("coll/rec/a.txt", std::io::sink(), 0)
                .unwrap_err(),
            store.attributes("coll/rec/a.txt").unwrap_err(),
            store.exists("coll/rec/a.txt").unwrap_err(),
            store.delete("coll/rec/a.txt").unwrap_err(),
            store.delete_prefix("coll/rec").unwrap_err(),
        ];
        for error in errors {
            let text = error.to_string();
            assert!(
                text.contains("[key: coll/rec/a.txt]"),
                "missing Go key prefix: {text}"
            );
        }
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

    // -----------------------------------------------------------------
    // Multipart / retry / embedded-error tests
    // -----------------------------------------------------------------

    /// One in-flight multipart upload held by the mock server.
    #[derive(Debug, Default)]
    struct UploadBuffer {
        content_type: String,
        metadata: BTreeMap<String, String>,
        parts: BTreeMap<u32, Vec<u8>>,
    }

    /// State of the mock server: uploaded parts, completed objects, faults to
    /// inject and every event the assertions look at.
    #[derive(Debug, Default)]
    struct MultipartState {
        next_upload_id: u32,
        uploads: BTreeMap<String, UploadBuffer>,
        object: Option<StoredObject>,
        create_request: Option<MockRequest>,
        complete_request: Option<MockRequest>,
        complete_part_numbers: Vec<u32>,
        completed_upload_ids: Vec<String>,
        aborted_upload_ids: Vec<String>,
        part_attempts: BTreeMap<u32, u32>,
        part_sizes: BTreeMap<u32, usize>,
        single_put_sizes: Vec<usize>,
        /// `(part number, status, error code)` answered for every attempt of
        /// that part (a permanent failure).
        fail_part: Option<(u32, u16, String)>,
        /// Answer every `UploadPart` with a permanent `503`.
        fail_all_parts: bool,
        /// Number of transient `503` failures to answer per part before
        /// accepting it.
        transient_part_failures: BTreeMap<u32, u32>,
        /// Answer `CompleteMultipartUpload` with HTTP 200 + `<Error>`.
        fail_complete_with_200_error: bool,
    }

    fn query_param<'a>(query: &'a str, name: &str) -> Option<&'a str> {
        query
            .split('&')
            .find_map(|pair| match pair.split_once('=') {
                Some((key, value)) if key == name => Some(value),
                _ => None,
            })
    }

    /// Mime for the multipart mock: answers `CreateMultipartUpload`,
    /// `UploadPart`, `CompleteMultipartUpload` and `AbortMultipartUpload`,
    /// plus plain single `PUT Object`s. Keeps everything in memory so the
    /// tests never need a real AWS account.
    fn multipart_s3() -> (Handler, Arc<Mutex<MultipartState>>) {
        let state: Arc<Mutex<MultipartState>> = Arc::new(Mutex::new(MultipartState::default()));
        let handler_state = Arc::clone(&state);
        let handler: Handler = Arc::new(move |request| {
            let mut state = handler_state.lock().unwrap();
            let method = request.method.as_str();
            let query = percent_decode(request.query());

            if method == "POST" && (query == "uploads" || query == "uploads=") {
                state.next_upload_id += 1;
                let upload_id = format!("upload-{}", state.next_upload_id);
                let metadata = request
                    .headers
                    .iter()
                    .filter_map(|(name, value)| {
                        name.strip_prefix("x-amz-meta-")
                            .map(|key| (key.to_owned(), value.clone()))
                    })
                    .collect();
                state.uploads.insert(
                    upload_id.clone(),
                    UploadBuffer {
                        content_type: request.header("content-type").unwrap_or("").to_owned(),
                        metadata,
                        parts: BTreeMap::new(),
                    },
                );
                state.create_request = Some(request.clone());
                return MockResponse::xml(
                    200,
                    format!(
                        "<InitiateMultipartUploadResult><Bucket>test-bucket</Bucket>\
                         <Key>big.bin</Key><UploadId>{upload_id}</UploadId>\
                         </InitiateMultipartUploadResult>"
                    ),
                );
            }

            if method == "POST" && query_param(&query, "uploadId").is_some() {
                let upload_id = query_param(&query, "uploadId")
                    .unwrap_or_default()
                    .to_owned();
                if state.fail_complete_with_200_error {
                    return MockResponse::xml(
                        200,
                        "<Error><Code>InternalError</Code>\
                         <Message>complete failed</Message></Error>"
                            .to_owned(),
                    );
                }
                let raw = String::from_utf8_lossy(&request.body).into_owned();
                let parts: Vec<(u32, String)> = xml_blocks(&raw, "Part")
                    .into_iter()
                    .map(|block| {
                        (
                            xml_tag(block, "PartNumber")
                                .and_then(|value| value.parse().ok())
                                .unwrap_or(0),
                            xml_tag(block, "ETag").unwrap_or_default(),
                        )
                    })
                    .collect();
                let Some(buffer) = state.uploads.remove(&upload_id) else {
                    return MockResponse::xml(
                        404,
                        "<Error><Code>NoSuchUpload</Code>\
                         <Message>unknown upload</Message></Error>"
                            .to_owned(),
                    );
                };
                let mut data = Vec::new();
                for (part_number, _) in &parts {
                    let Some(part) = buffer.parts.get(part_number) else {
                        return MockResponse::xml(
                            400,
                            "<Error><Code>InvalidPart</Code>\
                             <Message>missing part</Message></Error>"
                                .to_owned(),
                        );
                    };
                    data.extend_from_slice(part);
                }
                state.complete_part_numbers = parts.iter().map(|(number, _)| *number).collect();
                state.complete_request = Some(request.clone());
                state.object = Some(StoredObject {
                    data,
                    content_type: buffer.content_type,
                    metadata: buffer.metadata,
                });
                state.completed_upload_ids.push(upload_id);
                return MockResponse::xml(
                    200,
                    "<CompleteMultipartUploadResult><ETag>\"done\"</ETag>\
                     </CompleteMultipartUploadResult>"
                        .to_owned(),
                );
            }

            if method == "PUT" {
                if let (Some(number), Some(upload_id)) = (
                    query_param(&query, "partNumber").and_then(|value| value.parse::<u32>().ok()),
                    query_param(&query, "uploadId").map(str::to_owned),
                ) {
                    let attempt = state.part_attempts.entry(number).or_insert(0);
                    *attempt += 1;
                    if state.fail_all_parts {
                        return MockResponse::xml(
                            503,
                            "<Error><Code>ServiceUnavailable</Code>\
                             <Message>try again</Message></Error>"
                                .to_owned(),
                        );
                    }
                    if let Some((fail_number, status, code)) = &state.fail_part
                        && *fail_number == number
                    {
                        return MockResponse::xml(
                            *status,
                            format!(
                                "<Error><Code>{code}</Code><Message>part failed</Message></Error>"
                            ),
                        );
                    }
                    if let Some(remaining) = state.transient_part_failures.get_mut(&number)
                        && *remaining > 0
                    {
                        *remaining -= 1;
                        return MockResponse::xml(
                            503,
                            "<Error><Code>ServiceUnavailable</Code>\
                             <Message>try again</Message></Error>"
                                .to_owned(),
                        );
                    }
                    let Some(buffer) = state.uploads.get_mut(&upload_id) else {
                        return MockResponse::xml(
                            404,
                            "<Error><Code>NoSuchUpload</Code>\
                             <Message>unknown upload</Message></Error>"
                                .to_owned(),
                        );
                    };
                    buffer.parts.insert(number, request.body.clone());
                    state.part_sizes.insert(number, request.body.len());
                    let etag = format!("\"etag-{number}\"");
                    return MockResponse::empty(200).with_header("etag", &etag);
                }

                // Plain single PUT Object.
                let metadata = request
                    .headers
                    .iter()
                    .filter_map(|(name, value)| {
                        name.strip_prefix("x-amz-meta-")
                            .map(|key| (key.to_owned(), value.clone()))
                    })
                    .collect();
                state.single_put_sizes.push(request.body.len());
                state.object = Some(StoredObject {
                    data: request.body.clone(),
                    content_type: request.header("content-type").unwrap_or("").to_owned(),
                    metadata,
                });
                return MockResponse::empty(200);
            }

            if method == "DELETE"
                && let Some(upload_id) = query_param(&query, "uploadId").map(str::to_owned)
            {
                state.uploads.remove(&upload_id);
                state.aborted_upload_ids.push(upload_id);
                return MockResponse::empty(204);
            }

            MockResponse::empty(400)
        });

        (handler, state)
    }

    fn fast_retry_client(endpoint: String) -> S3Client {
        S3Client::new(test_config(endpoint, true))
            .unwrap()
            .with_retry_policy(S3RetryPolicy {
                max_attempts: 4,
                base_delay: Duration::from_millis(5),
                max_delay: Duration::from_millis(20),
            })
    }

    #[tokio::test]
    async fn connection_refused_uses_go_dial_wording() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let client = S3Client::new(test_config(format!("http://127.0.0.1:{port}"), true))
            .unwrap()
            .with_retry_policy(S3RetryPolicy::none());

        let error = client
            .put_object(
                "coll/rec/file.txt",
                b"test",
                &S3PutOptions::new("text/plain"),
            )
            .await
            .expect_err("connect must fail");

        // Exact text produced by Go's `net/http` client and surfaced by
        // `/api/settings/test/s3` as `Raw error: \nfailed to upload a test
        // file: [key: ...] Put "...": dial tcp ...: connect: connection
        // refused`.
        assert_eq!(
            error.to_string(),
            format!(
                "Put \"http://127.0.0.1:{port}/test-bucket/coll/rec/file.txt\": \
                 dial tcp 127.0.0.1:{port}: connect: connection refused"
            )
        );
    }

    #[test]
    fn retry_policy_backs_off_exponentially_and_is_capped() {
        let policy = S3RetryPolicy {
            max_attempts: 5,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(25),
        };
        assert_eq!(policy.delay_after(1), Duration::from_millis(10));
        assert_eq!(policy.delay_after(2), Duration::from_millis(20));
        assert_eq!(policy.delay_after(3), Duration::from_millis(25));
        assert_eq!(policy.delay_after(30), Duration::from_millis(25));
        assert_eq!(S3RetryPolicy::none().max_attempts, 1);
        // PocketBase's S3 client never retries, so the default must too.
        assert_eq!(S3RetryPolicy::default(), S3RetryPolicy::none());
        assert_eq!(S3RetryPolicy::default().max_attempts, 1);
        assert_eq!(S3RetryPolicy::with_max_attempts(0).max_attempts, 1);
        assert_eq!(S3RetryPolicy::with_max_attempts(4).max_attempts, 4);
    }

    /// A client built with the default policy must issue a single request for
    /// a transient `503`, matching Go's one-attempt S3 client.
    #[tokio::test]
    async fn default_client_does_not_retry_transient_failures() {
        let calls = Arc::new(Mutex::new(0u32));
        let calls_clone = Arc::clone(&calls);
        let server = spawn_mock(Arc::new(move |_request| {
            *calls_clone.lock().unwrap() += 1;
            MockResponse::xml(
                503,
                "<Error><Code>ServiceUnavailable</Code>\
                 <Message>try again</Message></Error>"
                    .to_owned(),
            )
        }))
        .await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true))
            .unwrap()
            .with_retry_policy(S3RetryPolicy::default());

        let error = client
            .put_object("a.txt", b"hello", &S3PutOptions::default())
            .await
            .unwrap_err();
        assert!(error.is_transient(), "{error}");
        assert!(
            error.to_string().starts_with("503 ServiceUnavailable"),
            "{error}"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "the default policy is one attempt"
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    /// A transient failure during a multipart part must abort on the first
    /// failed attempt instead of retrying, mirroring oracle probe A10.
    #[tokio::test]
    async fn default_client_aborts_on_first_transient_part_failure() {
        let (handler, state) = multipart_s3();
        state.lock().unwrap().transient_part_failures.insert(2, 1);
        let server = spawn_mock(handler).await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true))
            .unwrap()
            .with_retry_policy(S3RetryPolicy::default());

        let data = vec![0x55_u8; DEFAULT_MULTIPART_PART_SIZE + 1024 * 1024];
        let error = client
            .put_object("coll/rec/big.bin", &data, &S3PutOptions::default())
            .await
            .unwrap_err();
        assert!(
            error.to_string().starts_with("503 ServiceUnavailable"),
            "{error}"
        );

        let requests = server.requests.lock().unwrap();
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(
            methods,
            vec!["POST", "PUT", "PUT", "DELETE"],
            "one part attempt, then abort"
        );
        assert_eq!(requests[3].query(), "uploadId=upload-1");

        let state = state.lock().unwrap();
        assert_eq!(state.part_attempts.get(&2), Some(&1));
        assert_eq!(state.part_attempts.get(&1), Some(&1));
        assert_eq!(state.aborted_upload_ids, vec!["upload-1".to_owned()]);
        assert!(state.uploads.is_empty(), "no orphaned multipart state");
        assert!(state.object.is_none());
    }

    #[test]
    fn transient_errors_are_classified_and_client_errors_are_not() {
        let response = |status: u16, code: &str| {
            S3Error::Response(S3ResponseError {
                status,
                code: code.to_owned(),
                message: String::new(),
                raw: String::new(),
            })
        };
        for status in [408, 429, 500, 502, 503, 504] {
            assert!(
                response(status, "").is_transient(),
                "status {status} must be transient"
            );
        }
        for status in [400, 401, 403, 404, 409, 412] {
            assert!(
                !response(status, "").is_transient(),
                "status {status} must not be transient"
            );
        }
        assert!(response(400, "SlowDown").is_transient());
        assert!(response(400, "InternalError").is_transient());
        assert!(!response(400, "AccessDenied").is_transient());
        assert!(S3Error::Transport("connection reset".to_owned()).is_transient());
        assert!(!S3Error::Protocol("bad xml".to_owned()).is_transient());
        assert!(!S3Error::Config("missing bucket".to_owned()).is_transient());
    }

    #[test]
    fn embedded_error_documents_are_recognized() {
        assert!(is_error_document("<Error><Code>X</Code></Error>"));
        assert!(is_error_document(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>X</Code></Error>"
        ));
        assert!(is_error_document("  <Error xmlns=\"http://s3\"/>"));
        assert!(!is_error_document(""));
        assert!(!is_error_document("<CompleteMultipartUploadResult/>"));
        assert!(!is_error_document("<Errors/>"));
        assert!(!is_error_document("<Errorish/>"));
    }

    #[tokio::test]
    async fn multipart_upload_round_trips_above_the_part_size() {
        let (handler, state) = multipart_s3();
        let server = spawn_mock(handler).await;
        let client = fast_retry_client(server.endpoint.clone());

        // Twice the 5 MiB minimum, above Go's 6 MiB multipart threshold.
        let data = vec![0x5a_u8; DEFAULT_MULTIPART_PART_SIZE + 1024 * 1024];
        assert_eq!(data.len(), 7 * 1024 * 1024);

        let options = S3PutOptions::new("application/octet-stream")
            .with_metadata("original-filename", "big%20file.bin");
        client
            .put_object("coll/rec/big.bin", &data, &options)
            .await
            .unwrap();

        {
            let state = state.lock().unwrap();
            let object = state.object.as_ref().expect("completed object");
            assert_eq!(object.data.len(), data.len());
            assert_eq!(object.data, data);
            assert_eq!(object.content_type, "application/octet-stream");
            assert_eq!(
                object.metadata.get("original-filename").map(String::as_str),
                Some("big%20file.bin")
            );

            assert_eq!(
                state.part_sizes,
                BTreeMap::from([(1, DEFAULT_MULTIPART_PART_SIZE), (2, 1024 * 1024)]),
                "parts must use Go's 6 MiB size with a smaller final part"
            );
            assert_eq!(state.complete_part_numbers, vec![1, 2]);
            assert_eq!(state.completed_upload_ids, vec!["upload-1".to_owned()]);
            assert!(
                state.aborted_upload_ids.is_empty(),
                "a successful upload must not abort"
            );
            assert_eq!(state.part_attempts.get(&1), Some(&1));
            assert_eq!(state.part_attempts.get(&2), Some(&1));

            let create = state.create_request.as_ref().expect("create request");
            assert_eq!(create.method, "POST");
            assert_eq!(create.query(), "uploads");
            assert_eq!(create.body, b"");
            assert_eq!(
                create.header("content-type"),
                Some("application/octet-stream")
            );
            assert_eq!(
                create.header("x-amz-meta-original-filename"),
                Some("big%20file.bin")
            );

            let complete = state.complete_request.as_ref().expect("complete request");
            // ETag quotes may be XML-escaped (`&quot;`) like Go's
            // `encoding/xml` does; unescape before asserting.
            let body = xml_unescape(&String::from_utf8_lossy(&complete.body));
            assert!(body.contains("<PartNumber>1</PartNumber>"), "{body}");
            assert!(body.contains("<ETag>\"etag-1\"</ETag>"), "{body}");
            assert!(body.contains("<PartNumber>2</PartNumber>"), "{body}");
            assert!(body.contains("<ETag>\"etag-2\"</ETag>"), "{body}");
        }

        let requests = server.requests.lock().unwrap();
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(methods, vec!["POST", "PUT", "PUT", "POST"]);
        assert!(requests[0].query() == "uploads");
        // Parts are uploaded concurrently (like Go's uploader), so the wire
        // order of the two UploadPart requests is not the part order.
        let part_queries: Vec<String> = requests[1..3]
            .iter()
            .map(|request| request.query().to_owned())
            .collect();
        assert!(
            part_queries
                .iter()
                .any(|query| query.contains("partNumber=1"))
        );
        assert!(
            part_queries
                .iter()
                .any(|query| query.contains("partNumber=2"))
        );
        assert!(requests[3].query().contains("uploadId=upload-1"));
        // Go's s3blob passes the object Content-Type to every multipart request
        // (`reqOptions`), not only to CreateMultipartUpload.
        for request in &requests[1..] {
            assert_eq!(
                request.header("content-type"),
                Some("application/octet-stream"),
                "{} {} must repeat the object content type",
                request.method,
                request.path()
            );
        }
        for request in requests.iter() {
            verify_signature(request, SECRET_KEY, REGION).unwrap();
        }
    }

    #[tokio::test]
    async fn multipart_boundary_matches_go_threshold() {
        let (handler, state) = multipart_s3();
        let server = spawn_mock(handler).await;
        let client =
            fast_retry_client(server.endpoint.clone()).with_multipart_part_size(S3_MIN_PART_SIZE);
        assert_eq!(client.multipart_part_size(), S3_MIN_PART_SIZE);

        // One byte below the part size: a single PUT Object.
        let small = vec![0x11_u8; S3_MIN_PART_SIZE - 1];
        client
            .put_object("small.bin", &small, &S3PutOptions::default())
            .await
            .unwrap();
        {
            let state = state.lock().unwrap();
            assert_eq!(state.single_put_sizes, vec![S3_MIN_PART_SIZE - 1]);
            assert!(state.uploads.is_empty());
        }

        // Exactly the part size: Go's `< MinPartSize` check makes this a
        // one-part multipart upload instead of a single PUT.
        let exact = vec![0x22_u8; S3_MIN_PART_SIZE];
        client
            .put_object("exact.bin", &exact, &S3PutOptions::default())
            .await
            .unwrap();
        {
            let state = state.lock().unwrap();
            assert_eq!(state.single_put_sizes, vec![S3_MIN_PART_SIZE - 1]);
            assert_eq!(state.part_sizes, BTreeMap::from([(1, S3_MIN_PART_SIZE)]));
            assert_eq!(state.object.as_ref().unwrap().data, exact);
        }
    }

    #[tokio::test]
    async fn default_multipart_threshold_is_go_six_mebibytes() {
        let (handler, state) = multipart_s3();
        let server = spawn_mock(handler).await;
        let client = fast_retry_client(server.endpoint.clone());
        assert_eq!(client.multipart_part_size(), DEFAULT_MULTIPART_PART_SIZE);

        // Just above S3's 5 MiB part minimum but below Go's 6 MiB threshold:
        // a single PUT Object, exactly like `s3.Uploader` (`len < MinPartSize`
        // -> singleUpload).
        let just_over_five = vec![0x66_u8; S3_MIN_PART_SIZE + 1];
        client
            .put_object("five.bin", &just_over_five, &S3PutOptions::default())
            .await
            .unwrap();
        {
            let state = state.lock().unwrap();
            assert_eq!(state.single_put_sizes, vec![S3_MIN_PART_SIZE + 1]);
            assert!(state.uploads.is_empty());
        }

        // Exactly 6 MiB is the first multipart payload (`len >= MinPartSize`),
        // as a single 6 MiB part.
        let threshold = vec![0x77_u8; DEFAULT_MULTIPART_PART_SIZE];
        client
            .put_object("six.bin", &threshold, &S3PutOptions::default())
            .await
            .unwrap();
        {
            let state = state.lock().unwrap();
            assert_eq!(state.single_put_sizes, vec![S3_MIN_PART_SIZE + 1]);
            assert_eq!(
                state.part_sizes,
                BTreeMap::from([(1, DEFAULT_MULTIPART_PART_SIZE)])
            );
            assert_eq!(state.object.as_ref().unwrap().data, threshold);
        }
    }

    #[tokio::test]
    async fn multipart_part_failure_aborts_the_upload() {
        let (handler, state) = multipart_s3();
        state.lock().unwrap().fail_part = Some((2, 400, "AccessDenied".to_owned()));
        let server = spawn_mock(handler).await;
        let client = fast_retry_client(server.endpoint.clone());

        let data = vec![0x33_u8; DEFAULT_MULTIPART_PART_SIZE + 1024 * 1024];
        let error = client
            .put_object("coll/rec/big.bin", &data, &S3PutOptions::default())
            .await
            .unwrap_err();
        assert!(error.to_string().starts_with("400 AccessDenied"), "{error}");
        assert!(!error.is_transient(), "a 4xx must not be retried");

        let requests = server.requests.lock().unwrap();
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        // Create, part 1, one part 2 attempt (no retry), abort.
        assert_eq!(methods, vec!["POST", "PUT", "PUT", "DELETE"]);
        let abort = &requests[3];
        assert_eq!(abort.query(), "uploadId=upload-1");
        verify_signature(abort, SECRET_KEY, REGION).unwrap();

        let state = state.lock().unwrap();
        assert_eq!(state.part_attempts.get(&2), Some(&1));
        assert_eq!(state.aborted_upload_ids, vec!["upload-1".to_owned()]);
        assert!(state.completed_upload_ids.is_empty());
        assert!(state.complete_request.is_none());
        assert!(state.uploads.is_empty(), "abort must forget the upload");
        assert!(state.object.is_none(), "no object must be completed");
    }

    /// Go's uploader starts `MaxConcurrency` workers; when every part fails a
    /// worker stops at its first failure, so a six-part upload produces exactly
    /// `MaxConcurrency` `UploadPart` attempts and then one abort — not one
    /// attempt per queued part. This is the failure-path counterpart of the
    /// successful multipart request count.
    #[tokio::test]
    async fn multipart_total_failure_stops_after_max_concurrency_attempts() {
        let (handler, state) = multipart_s3();
        state.lock().unwrap().fail_all_parts = true;
        let server = spawn_mock(handler).await;
        let client = S3Client::new(test_config(server.endpoint.clone(), true))
            .unwrap()
            .with_retry_policy(S3RetryPolicy::none());

        // Six full parts at Go's 6 MiB part size.
        let data = vec![0x77_u8; DEFAULT_MULTIPART_PART_SIZE * 6];
        let error = client
            .put_object("coll/rec/big.bin", &data, &S3PutOptions::default())
            .await
            .unwrap_err();
        assert!(
            error.to_string().starts_with("503 ServiceUnavailable"),
            "{error}"
        );

        let requests = server.requests.lock().unwrap();
        let part_requests = requests
            .iter()
            .filter(|request| request.query().contains("partNumber="))
            .count();
        assert_eq!(
            part_requests, MULTIPART_CONCURRENCY,
            "a total part failure must stop after MaxConcurrency attempts: {requests:?}"
        );
        let abort = requests.last().expect("abort request");
        assert_eq!(abort.method, "DELETE");
        assert_eq!(abort.query(), "uploadId=upload-1");

        let state = state.lock().unwrap();
        assert_eq!(state.aborted_upload_ids, vec!["upload-1".to_owned()]);
        assert!(state.uploads.is_empty(), "no orphaned multipart state");
        assert!(state.complete_request.is_none());
        assert!(state.object.is_none());
    }

    #[tokio::test]
    async fn multipart_complete_failure_aborts_the_upload() {
        let (handler, state) = multipart_s3();
        state.lock().unwrap().fail_complete_with_200_error = true;
        let server = spawn_mock(handler).await;
        let client = fast_retry_client(server.endpoint.clone());

        let data = vec![0x44_u8; DEFAULT_MULTIPART_PART_SIZE + 1024 * 1024];
        let error = client
            .put_object("coll/rec/big.bin", &data, &S3PutOptions::default())
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("200 InternalError: complete failed"),
            "200-with-<Error> must be a failure: {error}"
        );

        let requests = server.requests.lock().unwrap();
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(methods, vec!["POST", "PUT", "PUT", "POST", "DELETE"]);
        assert_eq!(requests[4].query(), "uploadId=upload-1");

        let state = state.lock().unwrap();
        assert_eq!(state.aborted_upload_ids, vec!["upload-1".to_owned()]);
        assert!(state.object.is_none());
    }

    #[tokio::test]
    async fn transient_part_failure_is_retried_then_succeeds() {
        let (handler, state) = multipart_s3();
        state.lock().unwrap().transient_part_failures.insert(2, 1);
        let server = spawn_mock(handler).await;
        let client = fast_retry_client(server.endpoint.clone());

        let data = vec![0x55_u8; DEFAULT_MULTIPART_PART_SIZE + 1024 * 1024];
        client
            .put_object("coll/rec/big.bin", &data, &S3PutOptions::default())
            .await
            .unwrap();

        let requests = server.requests.lock().unwrap();
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(
            methods,
            vec!["POST", "PUT", "PUT", "PUT", "POST"],
            "the failed part must be retried once before completing"
        );
        // The retry is for part 2; part 1 is uploaded concurrently.
        let part_two_attempts = requests
            .iter()
            .filter(|request| request.query().contains("partNumber=2"))
            .count();
        assert_eq!(part_two_attempts, 2, "part 2 must be attempted twice");

        let state = state.lock().unwrap();
        assert_eq!(state.part_attempts.get(&2), Some(&2));
        assert_eq!(state.object.as_ref().unwrap().data, data);
        assert!(state.aborted_upload_ids.is_empty());
    }

    #[tokio::test]
    async fn transient_put_failure_is_retried_then_succeeds() {
        let calls = Arc::new(Mutex::new(0u32));
        let calls_clone = Arc::clone(&calls);
        let server = spawn_mock(Arc::new(move |_request| {
            let mut count = calls_clone.lock().unwrap();
            *count += 1;
            if *count == 1 {
                MockResponse::xml(
                    503,
                    "<Error><Code>ServiceUnavailable</Code>\
                     <Message>try again</Message></Error>"
                        .to_owned(),
                )
            } else {
                MockResponse::empty(200)
            }
        }))
        .await;
        let client = fast_retry_client(server.endpoint.clone());

        client
            .put_object("a.txt", b"hello", &S3PutOptions::default())
            .await
            .unwrap();

        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn client_errors_are_not_retried() {
        let calls = Arc::new(Mutex::new(0u32));
        let calls_clone = Arc::clone(&calls);
        let server = spawn_mock(Arc::new(move |_request| {
            *calls_clone.lock().unwrap() += 1;
            MockResponse::xml(
                400,
                "<Error><Code>InvalidRequest</Code>\
                 <Message>bad request</Message></Error>"
                    .to_owned(),
            )
        }))
        .await;
        let client = fast_retry_client(server.endpoint.clone());

        let error = client
            .put_object("a.txt", b"hello", &S3PutOptions::default())
            .await
            .unwrap_err();
        assert!(
            error.to_string().starts_with("400 InvalidRequest"),
            "{error}"
        );
        assert_eq!(*calls.lock().unwrap(), 1, "4xx responses are permanent");
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn copy_object_treats_a_200_error_body_as_failure() {
        let server = spawn_mock(Arc::new(|request| {
            assert_eq!(request.method, "PUT");
            assert!(request.header("x-amz-copy-source").is_some());
            MockResponse::xml(
                200,
                "<Error><Code>InternalError</Code>\
                 <Message>copy failed</Message></Error>"
                    .to_owned(),
            )
        }))
        .await;
        let client = fast_retry_client(server.endpoint.clone());

        let error = client
            .copy_object("coll/rec/a.txt", "coll/rec/b.txt")
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("200 InternalError: copy failed"),
            "{error}"
        );
        assert!(
            !error.is_transient(),
            "a 200 response is not retried even when its body is an error"
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn copy_object_accepts_a_normal_200_response() {
        let server = spawn_mock(Arc::new(|_request| {
            MockResponse::xml(
                200,
                "<CopyObjectResult><ETag>\"abc\"</ETag></CopyObjectResult>".to_owned(),
            )
        }))
        .await;
        let client = fast_retry_client(server.endpoint.clone());

        client
            .copy_object("coll/rec/a.txt", "coll/rec/b.txt")
            .await
            .unwrap();
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}
