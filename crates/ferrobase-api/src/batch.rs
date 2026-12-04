//! `POST /api/batch` — PocketBase's transactional batch endpoint.
//!
//! Mirrors `apis/batch.go` (PocketBase v0.42.3):
//!
//! - the route itself has **no** auth middleware, so guests may call it; the
//!   individual record handlers enforce the collection rules against the base
//!   request auth state;
//! - only record CRUD actions are accepted
//!   (`POST`/`PUT` `.../records`, `PATCH`/`DELETE` `.../records/{id}`);
//! - the items run sequentially inside one database transaction; the first
//!   failure rolls the whole batch back and is reported under
//!   `data.requests.<index>.response`;
//! - a successful batch returns `200` with an array of
//!   `{"status": <code>, "body": <json>}` objects.
//!
//! Request encodings mirror `router.BindBody`:
//!
//! - `application/json` — the body is the batch form;
//! - `multipart/form-data` — the regular batch data is serialized json under
//!   the `@jsonPayload` field and file uploads use the
//!   `requests.N.field` / `requests[N].field` key patterns
//!   (`extractPrefixedFiles`), then each item is re-encoded as an internal
//!   multipart request like `multipartDataFromInternalRequest`;
//! - `application/x-www-form-urlencoded` — like Go's `BindBody`, the form is
//!   parsed by `Request.ParseForm` and bound by `UnmarshalRequestData`. Go's
//!   struct binder cannot fill a slice of structs from `requests.N.*` keys,
//!   so the batch data has to travel as the serialized json `@jsonPayload`
//!   value; a query-string `@jsonPayload` is merged after the body values
//!   (Go's `ParseForm` order) and therefore wins. Files are not possible in
//!   this encoding.

use std::collections::BTreeMap;
use std::error::Error as _;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ferrobase_core::{App, BatchItem, BatchRequestEvent, UploadDescriptor};
use ferrobase_db::{LOCK_RETRY_MAX_ATTEMPTS, lock_retry_delay};
use ferrobase_files::Upload;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::auth::AuthContext;
use crate::collections::{finish_response_chain, trigger_response_chain};
use crate::error::ApiError;
use crate::record_hooks::{default_skipped_response, short_circuit};
use crate::records;

/// Fallback batch body limit (~128MB), matching `BatchConfig.MaxBodySize`.
const DEFAULT_MAX_BODY_SIZE: usize = 128 << 20;
/// Fallback transaction timeout, matching `apis/batch.go`.
const DEFAULT_TIMEOUT_SECS: u64 = 3;
/// Maximum accepted `url` length (`InternalRequest.Validate`).
const MAX_URL_LENGTH: usize = 2000;
/// Same message/status as `ErrRequestEntityTooLarge` after `Sentenize`.
const ENTITY_TOO_LARGE_MESSAGE: &str = "Request entity too large.";
const READ_BODY_ERROR_MESSAGE: &str = "Failed to read the submitted batch data.";
/// `router.JSONPayloadKey`: the serialized json field of multipart bodies.
const JSON_PAYLOAD_KEY: &str = "@jsonPayload";
const INVALID_BATCH_MESSAGE: &str = "Invalid batch request data.";
const BATCH_FAILED_MESSAGE: &str = "Batch transaction failed.";
const BATCH_ITEM_FAILED_CODE: &str = "batch_request_failed";
const BATCH_ITEM_FAILED_MESSAGE: &str = "Batch request failed.";
/// PocketBase's default `400`/`500` envelope message (the batch items reuse
/// the record/request-hook text).
const GENERIC_ERROR_MESSAGE: &str = crate::hook_errors::GENERIC_HOOK_MESSAGE;

#[cfg(test)]
tokio::task_local! {
    /// Test-only countdown: when it reaches zero the current item reports
    /// SQLite lock contention, so a test can prove that the batch owner rolls
    /// the whole transaction back and retries it instead of applying the
    /// already executed items twice.
    static INJECT_LOCK_BEFORE_ITEM: Arc<AtomicUsize>;
}

/// Dispatches `POST /api/batch` and PocketBase's 404 for other verbs.
pub(crate) async fn dispatch(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::POST => batch(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        // PocketBase's router reports a missing GET route as a missing file.
        Method::GET | Method::HEAD => ApiError::file_not_found().into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BatchForm {
    requests: Option<Vec<BatchRequest>>,
}

/// One `core.InternalRequest` item.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BatchRequest {
    method: Option<String>,
    url: Option<String>,
    body: Option<Map<String, Value>>,
    headers: Option<BTreeMap<String, String>>,
    /// Multipart uploads attached through `requests.N.field` keys.
    ///
    /// PocketBase keeps them in `InternalRequest.Body` as `[]*filesystem.File`
    /// values and converts them back to multipart parts when the internal
    /// request is built, so they are kept out of the JSON body here.
    #[serde(skip)]
    uploads: Vec<BatchUpload>,
}

/// A file part of the outer multipart batch body.
#[derive(Debug)]
struct BatchUpload {
    field: String,
    upload: Upload,
}

/// The concrete record action selected for an item.
#[derive(Debug)]
enum Target {
    Create {
        collection: String,
        query: String,
    },
    Update {
        collection: String,
        id: String,
        query: String,
    },
    Delete {
        collection: String,
        id: String,
        query: String,
    },
}

impl Target {
    fn uri(&self) -> String {
        match self {
            Self::Create { collection, query } => {
                format!("/api/collections/{collection}/records{query}")
            }
            Self::Update {
                collection,
                id,
                query,
            }
            | Self::Delete {
                collection,
                id,
                query,
            } => format!("/api/collections/{collection}/records/{id}{query}"),
        }
    }

    /// The synthetic internal request path (no query string).
    fn path(&self) -> String {
        match self {
            Self::Create { collection, .. } => {
                format!("/api/collections/{collection}/records")
            }
            Self::Update { collection, id, .. } | Self::Delete { collection, id, .. } => {
                format!("/api/collections/{collection}/records/{id}")
            }
        }
    }

    /// The resolved collection name.
    fn collection(&self) -> &str {
        match self {
            Self::Create { collection, .. }
            | Self::Update { collection, .. }
            | Self::Delete { collection, .. } => collection,
        }
    }

    /// PocketBase's CRUD action tag (`create`, `update`, `delete`).
    fn action(&self) -> &'static str {
        match self {
            Self::Create { .. } => "create",
            Self::Update { .. } => "update",
            Self::Delete { .. } => "delete",
        }
    }

    /// The normalized internal request method.
    fn method(&self) -> &'static str {
        match self {
            Self::Create { .. } => "POST",
            Self::Update { .. } => "PATCH",
            Self::Delete { .. } => "DELETE",
        }
    }
}

async fn batch(State(app): State<Arc<App>>, request: Request) -> Response {
    let settings = app.settings();
    let config = &settings.batch;
    if !config.enabled || config.max_requests == 0 {
        return ApiError::forbidden("Batch requests are not allowed.").into_response();
    }

    let max_requests = config.max_requests as usize;
    let max_body_size = if config.max_body_size <= 0 {
        DEFAULT_MAX_BODY_SIZE
    } else {
        usize::try_from(config.max_body_size).unwrap_or(DEFAULT_MAX_BODY_SIZE)
    };
    let timeout_secs = if config.timeout <= 0 {
        DEFAULT_TIMEOUT_SECS
    } else {
        config.timeout as u64
    };

    // The inline collection checks use the base request's real IP (Go copies
    // `RemoteAddr` onto every synthetic internal request); capture it before
    // the request is split.
    let client_ip = crate::request_log::client_ip(&app, &request).unwrap_or_default();

    // `OnBatchRequest` fires after the form was validated and before the first
    // sub-request; the metadata is only materialized when a handler is bound.
    let hook_bound = !app.hooks().on_batch_request.is_empty();
    let request_info = hook_bound
        .then(|| records::RequestInfo::from_http(&request, records::REQUEST_CONTEXT_DEFAULT));

    let (parts, body) = request.into_parts();

    // `applyBodyLimit` optimistically rejects on the declared content length and
    // otherwise enforces the limit while reading.
    if let Some(length) = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        && length > max_body_size as u64
    {
        return entity_too_large();
    }

    let bytes = match to_bytes(body, max_body_size).await {
        Ok(bytes) => bytes,
        Err(error) => {
            if error
                .source()
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
            {
                return entity_too_large();
            }
            return read_body_error();
        }
    };

    // The hook payload's `e.Request` snapshot: the batch body is already in
    // memory, so the request context can carry it (PocketBase's handler could
    // bind the same bytes).
    let hook_body = hook_bound.then(|| bytes.to_vec());

    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();

    let form: BatchForm = if bytes.is_empty() {
        // `BindBody` returns early for `ContentLength == 0`; the empty form is
        // then rejected by the `Required` validation below.
        BatchForm::default()
    } else if content_type.starts_with("multipart/form-data") {
        match read_multipart_batch(&parts.headers, parts.uri.query(), bytes).await {
            Ok(form) => form,
            Err(error) => return error,
        }
    } else if content_type.starts_with("application/x-www-form-urlencoded") {
        // `ParseForm` only reads the body when its media type is exactly
        // `application/x-www-form-urlencoded`; parameters are allowed but a
        // different media type (e.g. `...urlencodedfoo`) still parses the URL
        // query into the form.
        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let parse_body = media_type == "application/x-www-form-urlencoded";
        match read_urlencoded_batch(parts.uri.query(), &bytes, parse_body) {
            Ok(form) => form,
            Err(error) => return error,
        }
    } else if content_type.starts_with("application/json") {
        match serde_json::from_slice(&bytes) {
            Ok(form) => form,
            Err(_) => return read_body_error(),
        }
    } else {
        // XML and unknown encodings fail like Go's `ErrUnsupportedContentType`.
        return read_body_error();
    };
    let requests = match validate_requests(form, max_requests) {
        Ok(requests) => requests,
        Err(error) => return error.into_response(),
    };

    let auth = parts.extensions.get::<AuthContext>().cloned();
    // The rate-limit middleware exposes its shared store so the per-item
    // collection checks can run like Go's inline `checkCollectionRateLimit`.
    let rate_limit = parts
        .extensions
        .get::<crate::rate_limit::RateLimitState>()
        .cloned();
    let base_headers = parts.headers.clone();

    if !hook_bound {
        return execute_batch(
            &app,
            auth,
            base_headers,
            requests,
            rate_limit,
            &client_ip,
            timeout_secs,
        )
        .await;
    }

    // `OnBatchRequest` runs once per HTTP request: it is deliberately outside
    // the retry loop inside `execute_batch`, so a replayed transaction does not
    // fire it again. The transaction/sub-request run is the chain's terminal
    // handler, so a handler that never calls `next()` runs no sub-request and
    // answers PocketBase's empty `200 OK`.
    let items = batch_items(&requests);
    // PocketBase's `OnBatchRequest` event exposes the parsed `RequestInfo` with
    // its staged uploads; Ferrobase puts the flattened descriptors on the
    // request context (and keeps them on each item as before).
    let hook_request = hook_bound.then(|| {
        let uploads = items
            .iter()
            .flat_map(|item| item.uploads.iter().cloned())
            .collect();
        Arc::new(
            crate::request_context::from_parts(&parts, hook_body.as_deref()).with_uploads(uploads),
        )
    });
    let mut event = BatchRequestEvent::new(
        items,
        crate::record_hooks::actor_from_auth(auth.as_ref()),
        crate::record_hooks::request_context(auth.as_ref(), request_info.as_ref()),
    )
    .with_request(hook_request);
    event.app = app.handle();

    let state = Arc::new(std::sync::Mutex::new(Some((
        requests,
        auth,
        base_headers,
        rate_limit,
    ))));
    let app_handle = Arc::clone(&app);
    let client_ip_handle = client_ip.clone();
    let result = trigger_response_chain(&app.hooks().on_batch_request, &mut event, move |event| {
        let app = Arc::clone(&app_handle);
        let state = Arc::clone(&state);
        let client_ip = client_ip_handle.clone();
        Box::pin(async move {
            if let Some(response) = short_circuit(&mut event.outcome()) {
                return response;
            }
            let Some((requests, auth, headers, rate_limit)) = state.lock().unwrap().take() else {
                return default_skipped_response();
            };
            // Read `event.items` at `next()` time: a handler that rewrote the
            // batch before calling `next()` changes what executes.
            let requests = apply_batch_items(requests, std::mem::take(&mut event.items));
            execute_batch(
                &app,
                auth,
                headers,
                requests,
                rate_limit,
                &client_ip,
                timeout_secs,
            )
            .await
        })
    })
    .await;
    let response = finish_response_chain(&mut event, result, "batch");
    // A handler that staged replacement bytes but aborted or short-circuited the
    // batch never let `apply_batch_items` read (and delete) its temp files.
    discard_replacement_files(&event.items);
    response
}

/// The default work of `POST /api/batch` (PocketBase's `batchTransaction`
/// `e.Next()` callback): run every item in one transaction and serialize the
/// per-item results.
async fn execute_batch(
    app: &Arc<App>,
    auth: Option<AuthContext>,
    base_headers: HeaderMap,
    requests: Vec<BatchRequest>,
    rate_limit: Option<crate::rate_limit::RateLimitState>,
    client_ip: &str,
    timeout_secs: u64,
) -> Response {
    // PocketBase retries SQLite busy/locked failures with a bounded schedule
    // (`execLockRetry`: 12 retries, 100 ms -> 1 s). The batch is a single
    // multi-statement unit, so the batch owner — not the individual item
    // handlers — owns the retry: a lock failure rolls the whole transaction
    // back and the complete request (open scope -> every item -> commit) is
    // replayed. A fresh realtime effect queue per attempt guarantees that a
    // discarded attempt cannot emit an after-success event twice.
    let mut attempt = 0u32;
    loop {
        let transaction = match app.db().begin_transaction_scope().await {
            Ok(transaction) => transaction,
            Err(error) => {
                if error.is_lock_error() && retry_locked_batch(&mut attempt).await {
                    continue;
                }
                tracing::warn!(%error, "failed to start batch transaction");
                return ApiError::bad_request(BATCH_FAILED_MESSAGE).into_response();
            }
        };

        // PocketBase defers the `OnModelAfter*Success` hooks (realtime broadcasts
        // and client-auth updates) to transaction completion, so a rolled-back
        // batch emits no events and does not detach live clients.
        let effects = records::RealtimeEffectQueue::new();
        let lock_contention = Arc::new(AtomicBool::new(false));
        let processed = records::track_lock_contention(
            Arc::clone(&lock_contention),
            transaction.run(process(
                app,
                auth.clone(),
                &base_headers,
                &requests,
                rate_limit.as_ref(),
                client_ip,
            )),
        );
        let processed = effects.scope(processed);
        let outcome = tokio::time::timeout(Duration::from_secs(timeout_secs), processed).await;

        match outcome {
            Ok(Ok(results)) => match transaction.commit() {
                Ok(()) => {
                    effects.flush(app).await;
                    return Json(Value::Array(results)).into_response();
                }
                Err(error) => {
                    effects.discard();
                    if error.is_lock_error() && retry_locked_batch(&mut attempt).await {
                        continue;
                    }
                    tracing::warn!(%error, "failed to commit batch transaction");
                    return ApiError::bad_request(BATCH_FAILED_MESSAGE).into_response();
                }
            },
            Ok(Err(failure)) => {
                effects.discard();
                if let Err(error) = transaction.rollback() {
                    tracing::warn!(%error, "failed to roll back batch transaction");
                }
                // An item handler that hit busy/locked reports an ordinary Go
                // envelope; the flag tells the batch owner to replay the whole
                // transaction instead of returning that partial failure.
                if lock_contention.load(Ordering::SeqCst) && retry_locked_batch(&mut attempt).await
                {
                    continue;
                }
                return failure.into_response();
            }
            Err(_elapsed) => {
                effects.discard();
                if let Err(error) = transaction.rollback() {
                    tracing::warn!(%error, "failed to roll back timed out batch transaction");
                }
                return ApiError::bad_request(BATCH_FAILED_MESSAGE).into_response();
            }
        }
    }
}

/// Waits for the next PocketBase busy/locked retry slot.
///
/// Returns `false` once [`LOCK_RETRY_MAX_ATTEMPTS`] retries have been used, so
/// the batch executes at most `1 + LOCK_RETRY_MAX_ATTEMPTS` times. `attempt` is
/// the 1-based retry counter used for the shared backoff (`100 ms -> 1 s`).
async fn retry_locked_batch(attempt: &mut u32) -> bool {
    if *attempt >= LOCK_RETRY_MAX_ATTEMPTS {
        return false;
    }
    *attempt += 1;
    tokio::time::sleep(lock_retry_delay(*attempt)).await;
    true
}

/// Test-only: consumes one countdown step and reports whether the current item
/// must simulate a SQLite busy/locked failure.
#[cfg(test)]
fn take_injected_lock() -> bool {
    INJECT_LOCK_BEFORE_ITEM
        .try_with(|countdown| {
            countdown
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    (remaining > 0).then(|| remaining - 1)
                })
                .is_ok_and(|previous| previous == 1)
        })
        .unwrap_or(false)
}

fn entity_too_large() -> Response {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        ENTITY_TOO_LARGE_MESSAGE,
        json!({}),
    )
    .into_response()
}

fn read_body_error() -> Response {
    ApiError::bad_request(READ_BODY_ERROR_MESSAGE).into_response()
}

/// Binds a `multipart/form-data` batch body the way `apis/batch.go` does:
///
/// 1. plain fields are bound like Go's `UnmarshalRequestData`, so only the
///    serialized json `@jsonPayload` value populates the form (Go's struct
///    binder does not populate a slice of structs from `requests.N.*` keys);
/// 2. file parts matching `requests.N.field` or `requests[N].field` are
///    attached to the item body (Go's `extractPrefixedFiles`);
/// 3. as a convenience beyond Go's binder, the plain `requests.N.method`,
///    `.url`, `.headers` and `.body` values overlay the corresponding item
///    when the payload already declared it (the documented PocketBase format
///    is to put all regular fields in `@jsonPayload`).
///
/// `Request.ParseMultipartForm` first parses the URL query into the form and
/// then appends the multipart values, so a query-string `@jsonPayload` is
/// applied before the body payloads and loses to them.
async fn read_multipart_batch(
    headers: &HeaderMap,
    query: Option<&str>,
    bytes: Bytes,
) -> Result<BatchForm, Response> {
    let mut request = Request::new(Body::from(bytes));
    if let Some(content_type) = headers.get(header::CONTENT_TYPE) {
        request
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type.clone());
    }

    let mut multipart = Multipart::from_request(request, &())
        .await
        .map_err(|_| read_body_error())?;

    let mut payload: Option<BatchForm> = None;
    for (key, value) in
        parse_urlencoded(query.unwrap_or_default()).map_err(|()| read_body_error())?
    {
        if key == JSON_PAYLOAD_KEY {
            payload = Some(serde_json::from_str(&value).map_err(|_| read_body_error())?);
        }
    }
    let mut uploads: BTreeMap<usize, Vec<BatchUpload>> = BTreeMap::new();
    let mut scalars: Vec<(usize, String, String)> = Vec::new();

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|_| read_body_error())?
    {
        let Some(name) = field.name().map(str::to_owned) else {
            continue;
        };

        if let Some(filename) = field.file_name() {
            // `mime/multipart.Part.FileName()` applies `filepath.Base` before
            // the outer form is normalized (`NewFileFromMultipart`).
            let filename = ferrobase_files::name::filepath_base(filename).to_owned();
            let content_type = field.content_type().map(str::to_owned);
            // Read the part straight into the buffer `Upload` owns (one copy
            // instead of `Field::bytes` + `to_vec`).
            let data = crate::request_body::read_multipart_field_bytes(&mut field)
                .await
                .map_err(|_| read_body_error())?;
            if let Some((index, key)) = request_part_suffix(&name) {
                // Go's `filesystem.NewFileFromMultipart` normalizes the name as
                // soon as the outer form is parsed, so by the time the record
                // handler stores it the generated suffix appears twice. Keep
                // the same stored-name shape.
                let filename =
                    ferrobase_files::name::normalize_filename_with_content(&filename, &data);
                let upload = Upload::new(data, filename);
                let upload = if let Some(content_type) = content_type {
                    upload.with_content_type(content_type)
                } else {
                    upload
                };
                uploads.entry(index).or_default().push(BatchUpload {
                    field: key.to_owned(),
                    upload,
                });
            }
            continue;
        }

        let text = field.text().await.map_err(|_| read_body_error())?;
        if name == JSON_PAYLOAD_KEY {
            // Multiple payload values would each be unmarshaled into the Go
            // form, so the last one wins for the fields it provides.
            payload = Some(serde_json::from_str(&text).map_err(|_| read_body_error())?);
            continue;
        }
        if let Some((index, key)) = request_part_suffix(&name)
            && matches!(key, "method" | "url" | "headers" | "body")
        {
            scalars.push((index, key.to_owned(), text));
        }
    }

    let mut form = payload.unwrap_or_default();
    if let Some(requests) = form.requests.as_mut() {
        for (index, key, text) in scalars {
            if let Some(item) = requests.get_mut(index) {
                apply_scalar_field(item, &key, &text);
            }
        }
        // Go only walks the declared requests when extracting files, so file
        // parts for out-of-range indexes are ignored.
        for (index, files) in uploads {
            if let Some(item) = requests.get_mut(index) {
                item.uploads = files;
            }
        }
    }

    Ok(form)
}

/// Binds an `application/x-www-form-urlencoded` batch body like Go's
/// `router.BindBody`:
///
/// - `Request.ParseForm` reads the body values first and then appends the URL
///   query values, so a query-string `@jsonPayload` is applied last and wins;
/// - `UnmarshalRequestData` cannot populate the `[]*core.InternalRequest`
///   slice from `requests.N.*` fields, so the only usable batch submission is
///   the serialized json `@jsonPayload` value;
/// - malformed percent escapes or a `;` separator fail `url.ParseQuery` and
///   therefore the whole binding.
fn read_urlencoded_batch(
    query: Option<&str>,
    bytes: &[u8],
    parse_body: bool,
) -> Result<BatchForm, Response> {
    let mut form = BatchForm::default();

    if parse_body {
        let body = std::str::from_utf8(bytes).map_err(|_| read_body_error())?;
        for (key, value) in parse_urlencoded(body).map_err(|()| read_body_error())? {
            if key == JSON_PAYLOAD_KEY {
                // Each payload value is unmarshaled into the whole Go form, so
                // the last one wins for the fields it provides.
                form = serde_json::from_str(&value).map_err(|_| read_body_error())?;
            }
        }
    }

    for (key, value) in
        parse_urlencoded(query.unwrap_or_default()).map_err(|()| read_body_error())?
    {
        if key == JSON_PAYLOAD_KEY {
            form = serde_json::from_str(&value).map_err(|_| read_body_error())?;
        }
    }

    Ok(form)
}

/// `net/url.ParseQuery`: splits on `&`, rejects `;` separators and malformed
/// percent escapes, and decodes `+` to a space in both keys and values.
fn parse_urlencoded(raw: &str) -> Result<Vec<(String, String)>, ()> {
    // Go 1.27 caps the number of parameters (`urlmaxqueryparams`).
    if raw.split('&').count() > 10_000 {
        return Err(());
    }

    let mut values = Vec::new();
    for piece in raw.split('&') {
        if piece.is_empty() {
            continue;
        }
        if piece.contains(';') {
            return Err(());
        }
        let (key, value) = piece.split_once('=').unwrap_or((piece, ""));
        values.push((
            decode_query_component(key).ok_or(())?,
            decode_query_component(value).ok_or(())?,
        ));
    }
    Ok(values)
}

/// `net/url.QueryUnescape`: percent-decodes the bytes and maps `+` to a space.
fn decode_query_component(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = hex_value(*bytes.get(index + 1)?)?;
                let low = hex_value(*bytes.get(index + 2)?)?;
                decoded.push(high << 4 | low);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    Some(String::from_utf8_lossy(&decoded).into_owned())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Splits Go's batch part prefixes: `requests.N.field` and `requests[N].field`.
///
/// `N` must be the canonical decimal representation because PocketBase builds
/// the literal prefixes with `strconv.Itoa`.
fn request_part_suffix(name: &str) -> Option<(usize, &str)> {
    let (index, field) = if let Some(rest) = name.strip_prefix("requests.") {
        rest.split_once('.')?
    } else {
        let rest = name.strip_prefix("requests[")?;
        let (index, rest) = rest.split_once(']')?;
        (index, rest.strip_prefix('.')?)
    };

    if field.is_empty() {
        return None;
    }
    let number = index.parse::<usize>().ok()?;
    if number.to_string() != index {
        return None;
    }

    Some((number, field))
}

/// Applies a plain `requests.N.*` field; malformed values are ignored exactly
/// like Go's binder ignores all of these keys.
fn apply_scalar_field(item: &mut BatchRequest, key: &str, text: &str) {
    match key {
        "method" => item.method = Some(text.to_owned()),
        "url" => item.url = Some(text.to_owned()),
        "headers" => {
            if let Ok(headers) = serde_json::from_str::<BTreeMap<String, String>>(text) {
                item.headers = Some(headers);
            }
        }
        "body" => {
            if let Ok(body) = serde_json::from_str::<Map<String, Value>>(text) {
                item.body = Some(body);
            }
        }
        _ => {}
    }
}

fn required_item() -> Value {
    json!({"code": "validation_required", "message": "Cannot be blank."})
}

/// Reproduces `batchRequestsForm.validate()`: the slice is `Required` and its
/// length is capped, then every element is validated through its own
/// `Validate()` method (error paths keyed by index).
fn validate_requests(form: BatchForm, max_requests: usize) -> Result<Vec<BatchRequest>, ApiError> {
    let Some(requests) = form.requests else {
        return Err(invalid_batch(json!({
            "requests": required_item(),
        })));
    };
    if requests.is_empty() {
        return Err(invalid_batch(json!({
            "requests": required_item(),
        })));
    }
    if requests.len() > max_requests {
        return Err(invalid_batch(json!({
            "requests": {
                "code": "validation_length_too_long",
                "message": format!("The length must be no more than {max_requests}."),
                "params": {"max": max_requests, "min": 0},
            },
        })));
    }

    let mut item_errors = Map::new();
    for (index, item) in requests.iter().enumerate() {
        let mut field_errors = Map::new();

        let method = item.method.as_deref().unwrap_or_default();
        if method.is_empty() {
            field_errors.insert("method".to_owned(), required_item());
        } else if !matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
            field_errors.insert(
                "method".to_owned(),
                json!({"code": "validation_in_invalid", "message": "Must be a valid value."}),
            );
        }

        let url = item.url.as_deref().unwrap_or_default();
        if url.is_empty() {
            field_errors.insert("url".to_owned(), required_item());
        } else if url.len() > MAX_URL_LENGTH {
            field_errors.insert(
                "url".to_owned(),
                json!({
                    "code": "validation_length_too_long",
                    "message": "The length must be no more than 2000.",
                    "params": {"max": 2000, "min": 0},
                }),
            );
        }

        if !field_errors.is_empty() {
            item_errors.insert(index.to_string(), Value::Object(field_errors));
        }
    }

    if item_errors.is_empty() {
        return Ok(requests);
    }
    Err(invalid_batch(json!({ "requests": item_errors })))
}

fn invalid_batch(data: Value) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, INVALID_BATCH_MESSAGE, data)
}

/// Builds the mutable snapshot `OnBatchRequest` exposes for the validated
/// items (PocketBase's `BatchRequestEvent.Batch`).
///
/// The chain's default closure reads `event.items` at `next()` time, so a
/// handler that rewrites a method/url/body/upload descriptor before calling
/// `next()` changes what the transaction executes.
fn batch_items(requests: &[BatchRequest]) -> Vec<BatchItem> {
    requests
        .iter()
        .map(|item| BatchItem {
            method: item.method.clone().unwrap_or_default(),
            url: item.url.clone().unwrap_or_default(),
            body: item.body.clone(),
            headers: item.headers.clone().unwrap_or_default(),
            uploads: item.uploads.iter().map(upload_descriptor).collect(),
        })
        .collect()
}

/// Describes one staged part for [`BatchItem::uploads`].
///
/// `name` is the already-normalized filename the internal request submits (Go's
/// `filesystem.File.Name`), `field` is the multipart key the part was attached
/// under (the suffix of `requests.N.<field>`; PocketBase's
/// `e.FindUploadedFiles(field)` key and the body value the internal request
/// replaces), `mime` is the client-declared part type when there is one and the
/// bytes-detected type otherwise (the value storage would record), and
/// `temp_path` is `None` because the batch parser stages the bytes in memory
/// instead of Go's multipart temporary files. A handler that replaces the bytes
/// (`UploadDescriptor::set_bytes`) stages its own temporary file and the API
/// reads it back in [`apply_batch_items`].
///
/// # Field key (PocketBase parity)
///
/// The field is the **inner** form key (`files`), not the outer submission key
/// (`requests.0.files`). PocketBase strips the prefix when it stages the parts
/// (`apis/batch.go:131` → `extractPrefixedFiles` stores
/// `strings.TrimPrefix(key, "requests.N.")` in `InternalRequest.Body`), then
/// re-submits each staged part under that inner key
/// (`apis/batch.go:408-432`, `mw.CreateFormFile(key, ...)`). The internal
/// record request therefore answers `e.FindUploadedFiles("files")`
/// (`apis/record_crud.go:744-756`), so the replay key — which is what this
/// descriptor feeds through [`apply_descriptor_field`] — is the inner one.
fn upload_descriptor(upload: &BatchUpload) -> UploadDescriptor {
    let staged = &upload.upload;
    UploadDescriptor {
        name: staged.original_name.clone(),
        field: Some(upload.field.clone()),
        size: staged.bytes.len() as u64,
        mime: staged
            .content_type
            .clone()
            .unwrap_or_else(|| ferrobase_files::mime::detect_content_type(&staged.bytes)),
        temp_path: None,
    }
}

/// Rebuilds the validated items from the (possibly rewritten) hook output.
///
/// Every item keeps the files whose [`UploadDescriptor`] is still listed in
/// [`BatchItem::uploads`], in exactly that order, so a handler can delete a
/// staged file, change the submission order or replace its bytes. An untouched
/// descriptor is matched back to its staged bytes by name and size, which is the
/// only identity it carries: an entry the handler invented or renamed has
/// nothing to submit and is dropped, and items the handler added never have
/// uploads. A descriptor whose bytes were replaced through
/// [`UploadDescriptor::set_bytes`] carries a temporary file instead, so it is
/// matched by name only and the staged part's bytes are overwritten with the new
/// content and size. Staged files whose item was dropped are dropped with it.
///
/// The multipart field travels with the matched staged part, so a rewritten
/// upload still lands in the same form field; see [`rebuild_uploads`].
fn apply_batch_items(original: Vec<BatchRequest>, items: Vec<BatchItem>) -> Vec<BatchRequest> {
    // One pool across all items: matching by name/size lets the files follow
    // their descriptors even when the handler reorders or removes whole items.
    let mut staged: Vec<Option<BatchUpload>> = original
        .into_iter()
        .flat_map(|request| request.uploads)
        .map(Some)
        .collect();

    items
        .into_iter()
        .map(|item| BatchRequest {
            method: Some(item.method),
            url: Some(item.url),
            body: item.body,
            headers: Some(item.headers),
            uploads: rebuild_uploads(&mut staged, &item.uploads),
        })
        .collect()
}

/// Picks the staged parts still referenced by `descriptors`, in descriptor order.
///
/// An untouched descriptor matches a staged part by name and size. A descriptor
/// whose bytes were replaced carries a temporary file instead, so it matches by
/// name only and the staged part's bytes are overwritten with the replacement.
/// Each staged part is picked at most once, so a duplicated descriptor does not
/// submit the same bytes twice.
///
/// The multipart field is carried over from the matched staged part, so a
/// rewritten upload still submits under its original field. A descriptor that
/// names a different field re-keys the part; one whose field is unknown (`None`)
/// keeps the staged part's field.
fn rebuild_uploads(
    staged: &mut [Option<BatchUpload>],
    descriptors: &[UploadDescriptor],
) -> Vec<BatchUpload> {
    let mut uploads = Vec::with_capacity(descriptors.len());
    for descriptor in descriptors {
        if let Some(path) = descriptor.temp_path.as_deref() {
            // The replacement file is event-scoped: read it before removing it,
            // so the hook cannot make the API submit the same bytes twice.
            let replacement = std::fs::read(path);
            let _ = std::fs::remove_file(path);
            let Ok(bytes) = replacement else {
                // The staged file vanished (or was forged): nothing to submit.
                continue;
            };
            let position = staged.iter().position(|candidate| {
                candidate
                    .as_ref()
                    .is_some_and(|candidate| candidate.upload.original_name == descriptor.name)
            });
            if let Some(position) = position
                && let Some(mut upload) = staged[position].take()
            {
                upload.upload.bytes = bytes;
                apply_descriptor_field(&mut upload, descriptor);
                uploads.push(upload);
            }
            continue;
        }
        let position = staged.iter().position(|candidate| {
            candidate.as_ref().is_some_and(|candidate| {
                candidate.upload.original_name == descriptor.name
                    && candidate.upload.bytes.len() as u64 == descriptor.size
            })
        });
        let Some(position) = position else {
            // No staged bytes behind this descriptor (added or renamed by the
            // handler): there is nothing to submit, so it is dropped.
            continue;
        };
        if let Some(mut upload) = staged[position].take() {
            apply_descriptor_field(&mut upload, descriptor);
            uploads.push(upload);
        }
    }
    uploads
}

/// Carries the descriptor's multipart field onto the staged part it matched.
///
/// A `None` field means the handler does not know (or does not care about) the
/// field, so the staged part keeps the field it was submitted under.
fn apply_descriptor_field(upload: &mut BatchUpload, descriptor: &UploadDescriptor) {
    if let Some(field) = &descriptor.field {
        upload.field.clone_from(field);
    }
}

/// Deletes the temporary files [`UploadDescriptor::set_bytes`] staged for a
/// batch.
///
/// [`apply_batch_items`] reads and removes them on the normal path. When the hook
/// aborts or short-circuits, the descriptors never reach it, so the files still
/// referenced by the event are swept here.
fn discard_replacement_files(items: &[BatchItem]) {
    for upload in items.iter().flat_map(|item| &item.uploads) {
        if let Some(path) = upload.temp_path.as_deref() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Reports the first failing item, matching `BatchResponseError`.
struct Failure {
    index: usize,
    response: Value,
}

impl Failure {
    fn unknown_action(index: usize) -> Self {
        Self {
            index,
            response: json!({
                "status": StatusCode::BAD_REQUEST.as_u16(),
                "message": GENERIC_ERROR_MESSAGE,
                "data": {},
            }),
        }
    }

    fn missing_collection(index: usize) -> Self {
        Self {
            index,
            response: json!({
                "status": StatusCode::NOT_FOUND.as_u16(),
                "message": "Missing collection context.",
                "data": {},
            }),
        }
    }

    /// Go's `TooManyRequestsError("")` surfaced for an item whose inline
    /// collection-scoped rate-limit check failed.
    fn rate_limited(index: usize) -> Self {
        Self {
            index,
            response: json!({
                "status": StatusCode::TOO_MANY_REQUESTS.as_u16(),
                "message": "Too Many Requests.",
                "data": {},
            }),
        }
    }

    fn from_response(index: usize, status: StatusCode, body: Value) -> Self {
        let response = match &body {
            Value::Object(object)
                if object.contains_key("status") && object.contains_key("message") =>
            {
                body
            }
            _ => json!({
                "status": status.as_u16(),
                "message": GENERIC_ERROR_MESSAGE,
                "data": {},
            }),
        };
        Self { index, response }
    }

    fn body(&self) -> Value {
        let mut requests = Map::new();
        requests.insert(
            self.index.to_string(),
            json!({
                "code": BATCH_ITEM_FAILED_CODE,
                "message": BATCH_ITEM_FAILED_MESSAGE,
                "response": self.response,
            }),
        );
        json!({
            "status": StatusCode::BAD_REQUEST.as_u16(),
            "message": BATCH_FAILED_MESSAGE,
            "data": { "requests": Value::Object(requests) },
        })
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, Json(self.body())).into_response()
    }
}

async fn process(
    app: &Arc<App>,
    auth: Option<AuthContext>,
    base_headers: &HeaderMap,
    requests: &[BatchRequest],
    rate_limit: Option<&crate::rate_limit::RateLimitState>,
    client_ip: &str,
) -> Result<Vec<Value>, Failure> {
    let mut results = Vec::with_capacity(requests.len());

    // Go's `skipRateLimit` never counts superuser requests; regular auth
    // records use the `@auth` audience instead.
    let skip_rate_limit = auth.as_ref().is_some_and(|auth| auth.record.is_superuser());
    let has_auth = auth.is_some() && !skip_rate_limit;

    for (index, item) in requests.iter().enumerate() {
        #[cfg(test)]
        if take_injected_lock() {
            // Emulate a record handler that observed SQLite lock contention:
            // it reports the ordinary PB envelope (as the real handlers do)
            // while flagging the batch owner to retry the whole transaction.
            records::note_lock_contention();
            return Err(Failure::from_response(
                index,
                StatusCode::BAD_REQUEST,
                json!({"status": 400, "message": "Database is locked.", "data": {}}),
            ));
        }

        let target = match resolve_target(app, item).await {
            Ok(target) => target,
            Err(ResolveFailure::UnknownAction) => return Err(Failure::unknown_action(index)),
            Err(ResolveFailure::MissingCollection) => {
                return Err(Failure::missing_collection(index));
            }
        };

        // The batch actions call the record handlers directly (bypassing the
        // route middleware) and those handlers run Go's inline
        // `checkCollectionRateLimit`. View collections are rejected by the
        // handler with a 400 *before* that inline check, so they never consume
        // a token here either.
        if !skip_rate_limit
            && let Some(state) = rate_limit
            && let Some(collection) = app.collection(target.collection())
            && !collection.is_view()
            && !state.check_batch_item(
                &collection,
                target.action(),
                target.method(),
                &target.path(),
                has_auth,
                client_ip,
            )
        {
            return Err(Failure::rate_limited(index));
        }

        let body = internal_body(item);
        let mut headers = item_headers(base_headers, item);
        // Go applies the per-item headers first and then overwrites the
        // Content-Type with the internal request encoding.
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&body.content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/json")),
        );

        let mut parts = Request::new(()).into_parts().0;
        // PocketBase normalizes the upsert item to PATCH/POST before invoking
        // the record handler.
        parts.method = match target {
            Target::Create { .. } => Method::POST,
            Target::Update { .. } => Method::PATCH,
            Target::Delete { .. } => Method::DELETE,
        };
        parts.uri = match target.uri().parse::<Uri>() {
            Ok(uri) => uri,
            Err(_) => return Err(Failure::unknown_action(index)),
        };
        parts.headers = headers;
        if let Some(auth) = auth.clone() {
            parts.extensions.insert(auth);
        }
        // Go's batch processor stores `RequestInfoContextBatch` on every
        // internal request event (`processInternalRequest`), so rules see
        // `@request.context = "batch"` while `@request.method` and
        // `@request.body` keep the internal item values.
        parts.extensions.insert(records::RequestContextOverride(
            records::REQUEST_CONTEXT_BATCH.to_owned(),
        ));
        let request = Request::from_parts(parts, Body::from(body.bytes));

        let response = match target {
            Target::Create { collection, .. } => {
                records::root(State(Arc::clone(app)), Path(collection), request).await
            }
            Target::Update { collection, id, .. } | Target::Delete { collection, id, .. } => {
                records::item(State(Arc::clone(app)), Path((collection, id)), request).await
            }
        };

        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };

        if status.is_client_error() || status.is_server_error() {
            return Err(Failure::from_response(index, status, body));
        }

        let mut result = Map::new();
        result.insert("body".to_owned(), body);
        result.insert("status".to_owned(), json!(status.as_u16()));
        results.push(Value::Object(result));
    }

    Ok(results)
}

/// Why an item could not be mapped to a record action.
enum ResolveFailure {
    /// No supported action matches the method/url pair.
    UnknownAction,
    /// The action shape is valid but the collection does not exist.
    ///
    /// PocketBase's batch handlers resolve the collection themselves and
    /// report `Missing collection context.` (unlike the REST routes, whose
    /// body-limit middleware reports `Missing or invalid collection context.`).
    MissingCollection,
}

enum ActionShape {
    Create,
    Upsert,
    Update { id: String },
    Delete { id: String },
}

/// Selects the item action; `PUT .../records` upserts after probing the
/// submitted `body.id` (PocketBase `FindRecordById`).
async fn resolve_target(app: &App, item: &BatchRequest) -> Result<Target, ResolveFailure> {
    let method = item.method.as_deref().unwrap_or_default();
    let url = item.url.as_deref().unwrap_or_default();

    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path, format!("?{query}")),
        None => (url, String::new()),
    };
    let rest = path
        .strip_prefix("/api/collections/")
        .ok_or(ResolveFailure::UnknownAction)?;
    let (collection, tail) = rest.split_once('/').ok_or(ResolveFailure::UnknownAction)?;
    if collection.is_empty() || collection.contains('?') {
        return Err(ResolveFailure::UnknownAction);
    }

    let shape = match method {
        "POST" if tail == "records" => ActionShape::Create,
        "PUT" if tail == "records" => ActionShape::Upsert,
        "PATCH" | "DELETE" => {
            let id = tail
                .strip_prefix("records/")
                .ok_or(ResolveFailure::UnknownAction)?;
            if id.is_empty() || id.contains('/') || id.contains('?') {
                return Err(ResolveFailure::UnknownAction);
            }
            if method == "PATCH" {
                ActionShape::Update { id: id.to_owned() }
            } else {
                ActionShape::Delete { id: id.to_owned() }
            }
        }
        _ => return Err(ResolveFailure::UnknownAction),
    };

    let Some(schema) = app.collection(collection) else {
        return Err(ResolveFailure::MissingCollection);
    };

    match shape {
        ActionShape::Create => Ok(Target::Create {
            collection: collection.to_owned(),
            query,
        }),
        ActionShape::Update { id } => Ok(Target::Update {
            collection: collection.to_owned(),
            id,
            query,
        }),
        ActionShape::Delete { id } => Ok(Target::Delete {
            collection: collection.to_owned(),
            id,
            query,
        }),
        ActionShape::Upsert => {
            let id = item
                .body
                .as_ref()
                .and_then(|body| body.get("id"))
                .map(value_to_string)
                .unwrap_or_default();

            if !id.is_empty() && records::record_exists(app, &schema, &id).await {
                return Ok(Target::Update {
                    collection: collection.to_owned(),
                    id,
                    query,
                });
            }

            Ok(Target::Create {
                collection: collection.to_owned(),
                query,
            })
        }
    }
}

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        // `spf13/cast.ToString` formats floats without a trailing `.0`.
        Value::Number(value) => value
            .as_i64()
            .map(|value| value.to_string())
            .or_else(|| value.as_f64().map(|value| value.to_string()))
            .unwrap_or_default(),
        Value::Bool(value) => value.to_string(),
        _ => String::new(),
    }
}

/// Clones the base headers and applies the item headers (authorization is
/// ignored: auth state always comes from the base request).
fn item_headers(base: &HeaderMap, item: &BatchRequest) -> HeaderMap {
    let mut headers = base.clone();
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::TRANSFER_ENCODING);
    headers.remove(header::CONTENT_TYPE);

    if let Some(overrides) = &item.headers {
        for (name, value) in overrides {
            if name.eq_ignore_ascii_case("authorization") {
                continue;
            }
            let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) else {
                continue;
            };
            headers.insert(name, value);
        }
    }

    headers
}

/// The bytes and content type of one internal record request.
struct InternalBody {
    bytes: Vec<u8>,
    content_type: String,
}

static NEXT_BOUNDARY: AtomicU64 = AtomicU64::new(0);

/// Re-encodes an item like Go's `multipartDataFromInternalRequest`: regular
/// body fields travel as the serialized `@jsonPayload` and uploads become
/// multipart file parts, so the record handler runs the exact same binding as
/// a direct `multipart/form-data` record create/update.
fn internal_body(item: &BatchRequest) -> InternalBody {
    if item.uploads.is_empty() {
        let empty = Map::new();
        let payload = item.body.as_ref().unwrap_or(&empty);
        return InternalBody {
            bytes: serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec()),
            content_type: "application/json".to_owned(),
        };
    }

    let boundary = format!(
        "ferrobasebatch{}{:x}",
        std::process::id(),
        NEXT_BOUNDARY.fetch_add(1, Ordering::Relaxed)
    );
    let mut body = item.body.clone().unwrap_or_default();
    for upload in &item.uploads {
        // Go replaces the body value with the `[]*filesystem.File` files.
        body.remove(&upload.field);
    }
    let payload = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());

    let mut bytes = Vec::new();
    bytes.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{JSON_PAYLOAD_KEY}\"\r\n\r\n"
        )
        .as_bytes(),
    );
    bytes.extend_from_slice(&payload);
    bytes.extend_from_slice(b"\r\n");

    for upload in &item.uploads {
        bytes.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\n",
                escape_part(&upload.field),
                escape_part(&upload.upload.original_name),
            )
            .as_bytes(),
        );
        if let Some(content_type) = &upload.upload.content_type {
            bytes.extend_from_slice(
                format!("Content-Type: {}\r\n", escape_part(content_type)).as_bytes(),
            );
        }
        bytes.extend_from_slice(b"\r\n");
        bytes.extend_from_slice(&upload.upload.bytes);
        bytes.extend_from_slice(b"\r\n");
    }
    bytes.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    InternalBody {
        bytes,
        content_type: format!("multipart/form-data; boundary={boundary}"),
    }
}

/// Escapes a multipart header parameter (Go's `mime/multipart` quote escaping).
fn escape_part(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}
#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use ferrobase_auth::jwt;
    use ferrobase_schema::{Collection, Field};
    use http_body_util::BodyExt;
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;
    use std::sync::atomic::AtomicUsize;

    use rusqlite::Connection;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    #[derive(Clone)]
    struct TestServer {
        app: Arc<App>,
        router: axum::Router,
        /// The `data.db` file backing `app`, for external-writer contention.
        db_path: std::path::PathBuf,
    }

    fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let id = next_id();
        std::env::temp_dir().join(format!(
            "ferrobase-api-batch-{name}-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    async fn create_collection(app: &App, name: &str, public: bool) {
        let mut collection = Collection::new_base(name);
        collection.add_field(Field::text("title").with_required(true));
        if public {
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.create_rule = Some(String::new());
            collection.update_rule = Some(String::new());
            collection.delete_rule = Some(String::new());
        }
        app.save_collection(&mut collection, None)
            .await
            .expect("save collection");
    }

    async fn create_file_collection(app: &App, name: &str, public: bool) {
        let mut collection = Collection::new_base(name);
        collection.add_field(Field::text("title").with_required(true));
        collection.add_field(Field::file("files", 0).with_option("maxSelect", json!(3)));
        if public {
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.create_rule = Some(String::new());
            collection.update_rule = Some(String::new());
            collection.delete_rule = Some(String::new());
        }
        app.save_collection(&mut collection, None)
            .await
            .expect("save file collection");
    }

    /// A collection with a Go-style single-column unique index.
    ///
    /// `partial` adds a `WHERE title != 'skip'` predicate to exercise SQLite's
    /// predicate-scoped uniqueness instead of a full-table constraint.
    async fn create_unique_collection(app: &App, name: &str, partial: bool) {
        let mut collection = Collection::new_base(name);
        collection.add_field(Field::text("title").with_required(true));
        collection.add_field(Field::text("slug"));
        let index = if partial {
            format!(
                "CREATE UNIQUE INDEX `idx_{name}_slug` ON `{name}` (`slug`) WHERE `title` != 'skip'"
            )
        } else {
            format!("CREATE UNIQUE INDEX `idx_{name}_slug` ON `{name}` (`slug`)")
        };
        collection.indexes.push(index);
        app.save_collection(&mut collection, None)
            .await
            .expect("save unique collection");
    }

    /// A collection with a non-empty `createRule` (batch items go through the
    /// regular record create handler, so the rule is enforced there).
    async fn create_gated_collection(app: &App, name: &str) {
        let mut collection = Collection::new_base(name);
        collection.add_field(Field::text("title").with_required(true));
        collection.list_rule = Some(String::new());
        collection.view_rule = Some(String::new());
        collection.create_rule = Some("title = 'ok'".to_owned());
        app.save_collection(&mut collection, None)
            .await
            .expect("save gated collection");
    }

    /// A collection whose create/update rules assert Go's batch semantics:
    /// `@request.context = "batch"`, the internal item method, and the item
    /// payload as `@request.body`.
    async fn create_context_collection(app: &App, name: &str) {
        let mut collection = Collection::new_base(name);
        collection.add_field(Field::text("title").with_required(true));
        collection.list_rule = Some(String::new());
        collection.view_rule = Some(String::new());
        collection.create_rule = Some(
            "@request.context = 'batch' && @request.method = 'POST' \
             && @request.body.title = 'ctx'"
                .to_owned(),
        );
        collection.update_rule = Some(
            "@request.context = 'batch' && @request.method = 'PATCH' \
             && @request.body.title = 'changed'"
                .to_owned(),
        );
        app.save_collection(&mut collection, None)
            .await
            .expect("save context collection");
    }

    async fn test_server() -> TestServer {
        build_test_server(None).await
    }

    /// A test server whose SQLite connections use a short lock wait, so an
    /// external `BEGIN IMMEDIATE` reaches the application-level retry loop
    /// instead of being absorbed by SQLite's own `busy_timeout`.
    async fn test_server_with_busy_timeout(busy_timeout: Duration) -> TestServer {
        build_test_server(Some(busy_timeout)).await
    }

    async fn build_test_server(busy_timeout: Option<Duration>) -> TestServer {
        let dir = temp_dir("server");
        let mut config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        if let Some(busy_timeout) = busy_timeout {
            config = config.with_db_busy_timeout(busy_timeout);
        }
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");

        create_collection(&app, "batch_public", true).await;
        create_collection(&app, "batch_private", false).await;
        create_file_collection(&app, "batch_files", true).await;
        create_gated_collection(&app, "batch_gated").await;
        create_context_collection(&app, "batch_context").await;
        create_unique_collection(&app, "batch_unique", false).await;
        create_unique_collection(&app, "batch_unique_partial", true).await;

        let mut settings = (*app.settings()).clone();
        settings.batch.enabled = true;
        settings.batch.max_requests = 50;
        app.save_settings(settings).await.expect("enable batch");

        let app = Arc::new(app);
        let router = crate::router::router(Arc::clone(&app));
        TestServer {
            app,
            router,
            db_path: dir.join("data.db"),
        }
    }

    async fn set_batch_settings(
        server: &TestServer,
        f: impl FnOnce(&mut ferrobase_core::settings::BatchConfig),
    ) {
        let mut settings = (*server.app.settings()).clone();
        f(&mut settings.batch);
        server
            .app
            .save_settings(settings)
            .await
            .expect("save batch settings");
    }

    async fn superuser_token(app: &App) -> String {
        const TOKEN_KEY: &str = "batchtokenkey";
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_batch', '', ?1, 'su_batch@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [TOKEN_KEY],
                )?;
                Ok(())
            })
            .await
            .expect("seed superuser");

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_batch", collection.id.clone());
        jwt::sign_for(
            claims,
            &format!("{TOKEN_KEY}{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign superuser token")
    }

    async fn seed_record(app: &App, collection: &str, id: &str, title: &str) {
        let sql = format!("INSERT INTO {collection} (`id`, `title`) VALUES (?1, ?2)");
        let id = id.to_owned();
        let title = title.to_owned();
        app.db()
            .with_write(move |conn| conn.execute(&sql, [id, title]))
            .await
            .expect("seed record");
    }

    async fn count_records(app: &App, collection: &str, title: Option<&str>) -> i64 {
        let sql = match title {
            Some(_) => format!("SELECT COUNT(*) FROM {collection} WHERE title = ?1"),
            None => format!("SELECT COUNT(*) FROM {collection}"),
        };
        let title = title.map(str::to_owned);
        app.db()
            .with_conn(move |conn| match title {
                Some(title) => conn.query_row(&sql, [title], |row| row.get(0)),
                None => conn.query_row(&sql, [], |row| row.get(0)),
            })
            .await
            .expect("count records")
    }

    async fn post_batch(
        server: &TestServer,
        body: Value,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        send_batch(server, Method::POST, body.to_string(), token).await
    }

    async fn send_batch(
        server: &TestServer,
        method: Method,
        body: String,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder()
            .method(method)
            .uri("/api/batch")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
        let response = server
            .router
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .expect("batch request");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    /// Sends a batch request with a real client IP (the inline collection rate
    /// limits are keyed by it, like Go's `e.RealIP()`).
    async fn send_batch_from(
        server: &TestServer,
        body: Value,
        token: Option<&str>,
        address: std::net::SocketAddr,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/batch")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
        let mut request = builder.body(Body::from(body.to_string())).unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(address));

        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("batch request");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    async fn set_rate_limit_rules(
        server: &TestServer,
        rules: Vec<ferrobase_core::settings::RateLimitRule>,
    ) {
        let mut settings = (*server.app.settings()).clone();
        settings.rate_limits.enabled = true;
        settings.rate_limits.rules = rules;
        settings.rate_limits.excluded_ips = Vec::new();
        server
            .app
            .save_settings(settings)
            .await
            .expect("save rate limit settings");
    }

    fn limit_rule(label: &str, max_requests: i64) -> ferrobase_core::settings::RateLimitRule {
        ferrobase_core::settings::RateLimitRule {
            label: label.to_owned(),
            audience: String::new(),
            duration: 60,
            max_requests,
        }
    }

    fn multipart_body(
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

    async fn post_multipart_batch(
        server: &TestServer,
        boundary: &str,
        fields: &[(&str, &str)],
        files: &[(&str, &str, &[u8])],
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let body = multipart_body(boundary, fields, files);
        let mut builder = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/batch")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            );
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
        let response = server
            .router
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .expect("batch multipart request");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    /// Sends a raw batch body with an explicit content type and URI.
    async fn send_raw_batch(
        server: &TestServer,
        uri: &str,
        content_type: &str,
        body: String,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, content_type);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
        let response = server
            .router
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .expect("raw batch request");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    /// Percent-encodes `pairs` as `application/x-www-form-urlencoded`.
    fn urlencoded_body(pairs: &[(&str, &str)]) -> String {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in pairs {
            serializer.append_pair(key, value);
        }
        serializer.finish()
    }

    async fn post_urlencoded_batch(
        server: &TestServer,
        uri: &str,
        pairs: &[(&str, &str)],
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        send_raw_batch(
            server,
            uri,
            "application/x-www-form-urlencoded",
            urlencoded_body(pairs),
            token,
        )
        .await
    }

    /// Direct record create (outside `/api/batch`) for parity assertions.
    async fn post_record(
        server: &TestServer,
        collection: &str,
        body: Value,
        token: &str,
    ) -> (StatusCode, Value) {
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri(format!("/api/collections/{collection}/records"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, token)
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("record");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    fn create_request(collection: &str, title: &str) -> Value {
        json!({
            "method": "POST",
            "url": format!("/api/collections/{collection}/records"),
            "body": {"title": title},
        })
    }

    #[tokio::test]
    async fn create_rule_is_enforced_for_batch_items() {
        let server = test_server().await;

        // Denied by the collection create rule: the item reports the regular
        // record error and nothing is inserted.
        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_gated", "nope")]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let inner = &body["data"]["requests"]["0"]["response"];
        assert_eq!(inner["status"], 400);
        assert_eq!(inner["message"], "Failed to create record.");
        assert_eq!(inner["data"], json!({}));
        assert_eq!(count_records(&server.app, "batch_gated", None).await, 0);

        // A matching item succeeds.
        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_gated", "ok")]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["body"]["title"], "ok");
        assert_eq!(
            count_records(&server.app, "batch_gated", Some("ok")).await,
            1
        );

        // Superusers bypass the rule for batch items too.
        let token = superuser_token(&server.app).await;
        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_gated", "nope")]}),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["status"], 200);
        assert_eq!(body[0]["body"]["title"], "nope");
    }

    /// Sends a regular (non-batch) record request through the same router.
    async fn send_record(
        server: &TestServer,
        method: &str,
        uri: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let response = server
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .expect("record request");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    #[tokio::test]
    async fn rules_see_batch_context_item_method_and_body() {
        let server = test_server().await;

        // Batch creates run under `@request.context = "batch"`, the internal
        // POST method and the item payload as `@request.body`.
        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_context", "ctx")]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let record_id = body[0]["body"]["id"]
            .as_str()
            .expect("created record id")
            .to_owned();
        assert_eq!(body[0]["body"]["title"], "ctx");

        // A different body fails the create rule inside the batch item.
        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_context", "other")]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["requests"]["0"]["response"]["message"],
            "Failed to create record."
        );
        assert_eq!(
            count_records(&server.app, "batch_context", Some("other")).await,
            0
        );

        // The same rule rejects a direct REST create: REST keeps the default
        // `@request.context`, so only the batch path may create.
        let (status, body) = send_record(
            &server,
            "POST",
            "/api/collections/batch_context/records",
            json!({"title": "ctx"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Failed to create record.");
        assert_eq!(
            count_records(&server.app, "batch_context", Some("ctx")).await,
            1
        );

        // Batch updates also see the batch context; the internal method is
        // PATCH and the item payload is `@request.body`.
        let update_uri = format!("/api/collections/batch_context/records/{record_id}");
        let (status, body) = post_batch(
            &server,
            json!({"requests": [{
                "method": "PATCH",
                "url": update_uri,
                "body": {"title": "changed"},
            }]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["body"]["title"], "changed");

        // A non-matching update body is denied with Go's update-rule 404.
        let (status, body) = post_batch(
            &server,
            json!({"requests": [{
                "method": "PATCH",
                "url": update_uri,
                "body": {"title": "other"},
            }]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["data"]["requests"]["0"]["response"]["status"], 404);

        // Direct REST updates keep the default context and are denied by the
        // same rule, proving the batch override does not leak into the REST
        // handlers.
        let (status, _) =
            send_record(&server, "PATCH", &update_uri, json!({"title": "changed"})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn disabled_returns_forbidden() {
        let server = test_server().await;
        set_batch_settings(&server, |batch| batch.enabled = false).await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_public", "x")]}),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body,
            json!({"status": 403, "message": "Batch requests are not allowed.", "data": {}})
        );
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn items_consume_collection_scoped_rate_limit_rules() {
        let server = test_server().await;
        set_rate_limit_rules(&server, vec![limit_rule("batch_public:create", 1)]).await;
        let address = std::net::SocketAddr::from(([203, 0, 113, 21], 40000));

        // Go's batch actions call `recordCreate` directly, and the handler runs
        // the inline `checkCollectionRateLimit(...)`. The first item consumes
        // the single token, the second is rejected with 429 and the transaction
        // rolls back.
        let (status, body) = send_batch_from(
            &server,
            json!({"requests": [
                create_request("batch_public", "one"),
                create_request("batch_public", "two"),
            ]}),
            None,
            address,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["requests"]["1"]["response"],
            json!({"status": 429, "message": "Too Many Requests.", "data": {}})
        );
        assert_eq!(
            body["data"]["requests"]["1"]["code"],
            "batch_request_failed"
        );
        assert_eq!(body["message"], "Batch transaction failed.");
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn items_consume_generic_internal_path_rate_limit_rules() {
        let server = test_server().await;
        // Go's `checkCollectionRateLimit` appends the internal request's
        // `METHOD path` / `path` labels after the collection tags, so a rule on
        // the synthetic path applies to batch items too.
        set_rate_limit_rules(
            &server,
            vec![limit_rule("POST /api/collections/batch_public/records", 1)],
        )
        .await;
        let address = std::net::SocketAddr::from(([203, 0, 113, 22], 40001));

        let (status, body) = send_batch_from(
            &server,
            json!({"requests": [
                create_request("batch_public", "one"),
                create_request("batch_public", "two"),
            ]}),
            None,
            address,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["data"]["requests"]["1"]["response"]["status"], 429);
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn superuser_batch_items_skip_the_inline_collection_checks() {
        let server = test_server().await;
        set_rate_limit_rules(&server, vec![limit_rule("batch_public:create", 1)]).await;
        let token = superuser_token(&server.app).await;
        let address = std::net::SocketAddr::from(([203, 0, 113, 23], 40002));

        // Go's `skipRateLimit` short-circuits for superusers (same as the REST
        // CRUD handlers), so both items succeed.
        let (status, body) = send_batch_from(
            &server,
            json!({"requests": [
                create_request("batch_public", "one"),
                create_request("batch_public", "two"),
            ]}),
            Some(&token),
            address,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().map(Vec::len), Some(2));
        assert_eq!(count_records(&server.app, "batch_public", None).await, 2);
    }

    #[tokio::test]
    async fn concurrent_batches_share_one_inline_collection_bucket() {
        let server = test_server().await;
        set_rate_limit_rules(&server, vec![limit_rule("batch_public:create", 1)]).await;
        let address = std::net::SocketAddr::from(([203, 0, 113, 24], 40003));
        let body = json!({"requests": [create_request("batch_public", "once")]});

        let (first, second) = tokio::join!(
            send_batch_from(&server, body.clone(), None, address),
            send_batch_from(&server, body.clone(), None, address),
        );

        // The shared fixed-window counter admits exactly one item across
        // concurrent batch transactions.
        let statuses = [first.0, second.0];
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == StatusCode::OK)
                .count(),
            1,
            "{statuses:?}"
        );
        let failure = if first.0 == StatusCode::BAD_REQUEST {
            first.1
        } else {
            second.1
        };
        assert_eq!(failure["data"]["requests"]["0"]["response"]["status"], 429);
        assert_eq!(count_records(&server.app, "batch_public", None).await, 1);
    }

    #[tokio::test]
    async fn max_requests_exceeded() {
        let server = test_server().await;
        set_batch_settings(&server, |batch| batch.max_requests = 2).await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    create_request("batch_public", "a"),
                    create_request("batch_public", "b"),
                    create_request("batch_public", "c"),
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        assert_eq!(
            body["data"]["requests"]["code"],
            "validation_length_too_long"
        );
        assert_eq!(
            body["data"]["requests"]["message"],
            "The length must be no more than 2."
        );
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn empty_requests_is_validation_error() {
        let server = test_server().await;

        let (status, body) = post_batch(&server, json!({"requests": []}), None).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        assert_eq!(body["data"]["requests"]["code"], "validation_required");
        assert_eq!(body["data"]["requests"]["message"], "Cannot be blank.");
    }

    #[tokio::test]
    async fn invalid_items_report_indexed_field_errors() {
        let server = test_server().await;
        let long_url = format!("/api/collections/batch_public/records/{}", "a".repeat(2001));

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    {},
                    {"method": "GET", "url": "/valid"},
                    {"method": "invalid", "url": "/valid"},
                    {"method": "POST", "url": long_url},
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        let requests = &body["data"]["requests"];
        assert_eq!(requests["0"]["method"]["code"], "validation_required");
        assert_eq!(requests["0"]["url"]["code"], "validation_required");
        assert!(requests.get("1").is_none());
        assert_eq!(requests["2"]["method"]["code"], "validation_in_invalid");
        assert_eq!(requests["3"]["url"]["code"], "validation_length_too_long");
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn successful_multi_item_batch() {
        let server = test_server().await;
        seed_record(&server.app, "batch_public", "seedupdate00001", "before").await;
        seed_record(&server.app, "batch_public", "seeddelete00001", "delete-me").await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    create_request("batch_public", "batch1"),
                    create_request("batch_public", "batch2"),
                    {
                        "method": "PATCH",
                        "url": "/api/collections/batch_public/records/seedupdate00001",
                        "body": {"title": "batch3"}
                    },
                    {
                        "method": "DELETE",
                        "url": "/api/collections/batch_public/records/seeddelete00001"
                    }
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body.as_array().expect("array");
        assert_eq!(results.len(), 4);
        assert_eq!(results[0]["status"], 200);
        assert_eq!(results[0]["body"]["title"], "batch1");
        assert_eq!(results[1]["status"], 200);
        assert_eq!(results[1]["body"]["title"], "batch2");
        assert_eq!(results[2]["status"], 200);
        assert_eq!(results[2]["body"]["title"], "batch3");
        assert_eq!(results[3]["status"], 204);
        assert_eq!(results[3]["body"], Value::Null);

        assert_eq!(
            count_records(&server.app, "batch_public", Some("batch1")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("batch2")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("batch3")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("before")).await,
            0
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("delete-me")).await,
            0
        );
    }

    #[tokio::test]
    async fn failing_item_rolls_back_whole_batch() {
        let server = test_server().await;
        seed_record(&server.app, "batch_public", "rollback0000001", "keep-me").await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    create_request("batch_public", "should_rollback"),
                    {
                        "method": "DELETE",
                        "url": "/api/collections/batch_public/records/rollback0000001"
                    },
                    create_request("batch_public", ""),
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Batch transaction failed.");
        assert!(body["data"]["requests"].get("0").is_none());
        assert!(body["data"]["requests"].get("1").is_none());
        assert_eq!(
            body["data"]["requests"]["2"]["code"],
            "batch_request_failed"
        );
        assert_eq!(
            body["data"]["requests"]["2"]["message"],
            "Batch request failed."
        );
        let inner = &body["data"]["requests"]["2"]["response"];
        assert_eq!(inner["status"], 400);
        assert_eq!(inner["message"], "Failed to create record.");
        assert_eq!(inner["data"]["title"]["code"], "validation_required");

        assert_eq!(
            count_records(&server.app, "batch_public", Some("should_rollback")).await,
            0
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("keep-me")).await,
            1
        );
    }

    #[tokio::test]
    async fn unknown_action_is_a_failed_item() {
        let server = test_server().await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    {"method": "GET", "url": "/api/health"},
                    {"method": "POST", "url": "/api/batch"},
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Batch transaction failed.");
        assert_eq!(
            body["data"]["requests"]["0"]["response"]["message"],
            "Something went wrong while processing your request."
        );
        assert_eq!(body["data"]["requests"]["0"]["response"]["data"], json!({}));
        assert!(body["data"]["requests"].get("1").is_none());
    }

    #[tokio::test]
    async fn guest_is_forbidden_on_private_collection() {
        let server = test_server().await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_private", "guest")]}),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"]["requests"]["0"]["response"]["status"], 403);
        assert_eq!(
            body["data"]["requests"]["0"]["response"]["message"],
            "Only superusers can perform this action."
        );
        assert_eq!(count_records(&server.app, "batch_private", None).await, 0);
    }

    #[tokio::test]
    async fn item_authorization_header_is_ignored() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;

        let mut request = create_request("batch_private", "guest-with-item-token");
        request["headers"] = json!({"Authorization": token});

        let (status, body) = post_batch(&server, json!({"requests": [request]}), None).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"]["requests"]["0"]["response"]["status"], 403);
        assert_eq!(count_records(&server.app, "batch_private", None).await, 0);
    }

    #[tokio::test]
    async fn superuser_can_write_private_collection() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_private", "superuser")]}),
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["status"], 200);
        assert_eq!(body[0]["body"]["title"], "superuser");
        assert_eq!(
            count_records(&server.app, "batch_private", Some("superuser")).await,
            1
        );
    }

    #[tokio::test]
    async fn put_upserts_create_then_update() {
        let server = test_server().await;
        seed_record(&server.app, "batch_public", "upsertseed00001", "before").await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    {
                        "method": "PUT",
                        "url": "/api/collections/batch_public/records",
                        "body": {"id": "upsertseed00001", "title": "after"}
                    },
                    {
                        "method": "PUT",
                        "url": "/api/collections/batch_public/records?fields=*",
                        "body": {"title": "created-via-upsert"}
                    }
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["body"]["id"], "upsertseed00001");
        assert_eq!(body[0]["body"]["title"], "after");
        assert_eq!(body[1]["status"], 200);
        assert_eq!(body[1]["body"]["title"], "created-via-upsert");
        assert_eq!(
            count_records(&server.app, "batch_public", Some("after")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("created-via-upsert")).await,
            1
        );
    }

    #[tokio::test]
    async fn body_size_limit_returns_413() {
        let server = test_server().await;
        set_batch_settings(&server, |batch| batch.max_body_size = 10).await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_public", "too-big")]}),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            body,
            json!({"status": 413, "message": "Request entity too large.", "data": {}})
        );
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn non_post_method_is_404() {
        let server = test_server().await;

        let (status, body) = send_batch(&server, Method::GET, String::new(), None).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "File not found.");
    }

    #[tokio::test]
    async fn unknown_collection_reports_missing_collection_context() {
        let server = test_server().await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("does_not_exist", "x")]}),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let inner = &body["data"]["requests"]["0"]["response"];
        assert_eq!(inner["status"], 404);
        assert_eq!(inner["message"], "Missing collection context.");
        assert_eq!(inner["data"], json!({}));
    }

    #[tokio::test]
    async fn multipart_batch_creates_records_with_file_uploads() {
        let server = test_server().await;
        let payload = json!({
            "requests": [
                {"method": "POST", "url": "/api/collections/batch_files/records", "body": {"title": "batch1"}},
                {"method": "POST", "url": "/api/collections/batch_files/records", "body": {"title": "batch2"}},
                {"method": "POST", "url": "/api/collections/batch_files/records", "body": {"title": "batch3"}},
            ]
        })
        .to_string();

        let (status, body) = post_multipart_batch(
            &server,
            "batch-boundary-1",
            &[("@jsonPayload", &payload)],
            &[
                ("requests.0.files", "first.txt", b"first file\n"),
                ("requests.0.files", "second.txt", b"second file\n"),
                ("requests[2].files", "third.txt", b"third file\n"),
            ],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body.as_array().expect("array");
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["status"], 200);
        assert_eq!(results[0]["body"]["title"], "batch1");
        let first_files = results[0]["body"]["files"].as_array().expect("files array");
        assert_eq!(first_files.len(), 2);
        assert_eq!(results[1]["body"]["title"], "batch2");
        assert_eq!(results[1]["body"]["files"], json!([]));
        assert_eq!(results[2]["body"]["title"], "batch3");
        let third_files = results[2]["body"]["files"].as_array().expect("files array");
        assert_eq!(third_files.len(), 1);

        // The uploads are stored under the generated record and served through
        // `/api/files/...` exactly like a direct multipart record create.
        let record_id = results[0]["body"]["id"].as_str().expect("record id");
        let file_name = first_files[0].as_str().expect("file name");
        assert!(file_name.starts_with("first_"));
        assert!(file_name.ends_with(".txt"));
        let response = server
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!("/api/files/batch_files/{record_id}/{file_name}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("file request");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"first file\n");
    }

    #[tokio::test]
    async fn multipart_batch_basenames_path_like_file_fields() {
        let server = test_server().await;
        let payload = json!({
            "requests": [{
                "method": "POST",
                "url": "/api/collections/batch_files/records",
                "body": {"title": "traversal"}
            }]
        })
        .to_string();

        let (status, body) = post_multipart_batch(
            &server,
            "batch-boundary-evil",
            &[("@jsonPayload", &payload)],
            &[("requests.0.files", "../../evil.txt", b"evil file\n")],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let name = body[0]["body"]["files"][0].as_str().expect("file name");
        assert!(!name.contains('/') && !name.contains(".."), "{name}");
        // Go applies `filepath.Base` while parsing the outer multipart form,
        // then normalizes the generated name a second time when the internal
        // request is bound, hence the two random suffixes.
        let stem = name.strip_suffix(".txt").expect("txt extension");
        let rest = stem.strip_prefix("evil_").expect("basenamed stem");
        let parts: Vec<&str> = rest.split('_').collect();
        assert_eq!(parts.len(), 2, "{name}");
        assert!(
            parts.iter().all(|part| part.len() == 10
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())),
            "{name}"
        );
    }

    #[tokio::test]
    async fn multipart_batch_updates_records_with_file_uploads() {
        let server = test_server().await;
        seed_record(&server.app, "batch_files", "batchupdate0001", "before").await;
        let payload = json!({
            "requests": [{
                "method": "PATCH",
                "url": "/api/collections/batch_files/records/batchupdate0001",
                "body": {"title": "after"}
            }]
        })
        .to_string();

        let (status, body) = post_multipart_batch(
            &server,
            "batch-boundary-update",
            &[("@jsonPayload", &payload)],
            &[("requests.0.files", "patched.txt", b"patched file\n")],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["status"], 200);
        assert_eq!(body[0]["body"]["id"], "batchupdate0001");
        assert_eq!(body[0]["body"]["title"], "after");
        let files = body[0]["body"]["files"].as_array().expect("files array");
        assert_eq!(files.len(), 1);
        let file_name = files[0].as_str().expect("file name");
        assert!(file_name.starts_with("patched_"));

        let response = server
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/files/batch_files/batchupdate0001/{file_name}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("file request");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"patched file\n");
    }

    #[tokio::test]
    async fn multipart_invalid_json_payload_is_a_bad_request() {
        let server = test_server().await;

        let (status, body) = post_multipart_batch(
            &server,
            "batch-boundary-2",
            &[("@jsonPayload", "{\"requests\": [}")],
            &[],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({"status": 400, "message": "Failed to read the submitted batch data.", "data": {}})
        );
        assert_eq!(count_records(&server.app, "batch_files", None).await, 0);
    }

    #[tokio::test]
    async fn multipart_invalid_items_report_indexed_field_errors() {
        let server = test_server().await;
        let payload = json!({
            "requests": [
                {},
                {"method": "GET", "url": "/valid"},
            ]
        })
        .to_string();

        let (status, body) = post_multipart_batch(
            &server,
            "batch-boundary-3",
            &[("@jsonPayload", &payload)],
            &[],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        let requests = &body["data"]["requests"];
        assert_eq!(requests["0"]["method"]["code"], "validation_required");
        assert_eq!(requests["0"]["url"]["code"], "validation_required");
        assert!(requests.get("1").is_none());
    }

    #[tokio::test]
    async fn multipart_max_requests_exceeded() {
        let server = test_server().await;
        set_batch_settings(&server, |batch| batch.max_requests = 2).await;
        let payload = json!({
            "requests": [
                {"method": "POST", "url": "/api/collections/batch_public/records", "body": {"title": "a"}},
                {"method": "POST", "url": "/api/collections/batch_public/records", "body": {"title": "b"}},
                {"method": "POST", "url": "/api/collections/batch_public/records", "body": {"title": "c"}},
            ]
        })
        .to_string();

        let (status, body) = post_multipart_batch(
            &server,
            "batch-boundary-4",
            &[("@jsonPayload", &payload)],
            &[],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        assert_eq!(
            body["data"]["requests"]["code"],
            "validation_length_too_long"
        );
        assert_eq!(
            body["data"]["requests"]["message"],
            "The length must be no more than 2."
        );
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn multipart_body_size_limit_returns_413() {
        let server = test_server().await;
        set_batch_settings(&server, |batch| batch.max_body_size = 10).await;
        let payload = json!({
            "requests": [
                {"method": "POST", "url": "/api/collections/batch_public/records", "body": {"title": "too-big"}},
            ]
        })
        .to_string();

        let (status, body) = post_multipart_batch(
            &server,
            "batch-boundary-5",
            &[("@jsonPayload", &payload)],
            &[],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            body,
            json!({"status": 413, "message": "Request entity too large.", "data": {}})
        );
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn multipart_batch_applies_item_headers_and_base_auth() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;
        let payload = json!({
            "requests": [
                {
                    "method": "POST",
                    "url": "/api/collections/batch_private/records",
                    "body": {"title": "mixed-headers"},
                    // Item Authorization is ignored and the item Content-Type is
                    // overwritten by the internal request encoding.
                    "headers": {
                        "Authorization": "Bearer item-token-is-ignored",
                        "Content-Type": "text/plain",
                        "X-Batch-Test": "1"
                    }
                }
            ]
        })
        .to_string();

        let (status, body) = post_multipart_batch(
            &server,
            "batch-boundary-6",
            &[("@jsonPayload", &payload)],
            &[],
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["body"]["title"], "mixed-headers");
        assert_eq!(
            count_records(&server.app, "batch_private", Some("mixed-headers")).await,
            1
        );
    }

    #[tokio::test]
    async fn multipart_scalar_item_fields_overlay_the_payload() {
        let server = test_server().await;
        let payload = json!({
            "requests": [
                {},
                {
                    "method": "POST",
                    "url": "/api/collections/batch_public/records",
                    "body": {"title": "payload-two"}
                }
            ]
        })
        .to_string();

        let (status, body) = post_multipart_batch(
            &server,
            "batch-boundary-7",
            &[
                ("@jsonPayload", &payload),
                ("requests.0.method", "POST"),
                ("requests[0].url", "/api/collections/batch_public/records"),
                ("requests.0.body", r#"{"title":"scalar-one"}"#),
                ("requests.1.body", r#"{"title":"scalar-two"}"#),
            ],
            &[],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["body"]["title"], "scalar-one");
        assert_eq!(body[1]["body"]["title"], "scalar-two");
        assert_eq!(
            count_records(&server.app, "batch_public", Some("scalar-one")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("scalar-two")).await,
            1
        );
    }

    fn register_realtime_client(
        app: &App,
        subscriptions: &[&str],
    ) -> (
        Arc<ferrobase_realtime::Client>,
        tokio::sync::mpsc::UnboundedReceiver<ferrobase_realtime::Message>,
    ) {
        let client = ferrobase_realtime::Client::new().shared();
        client.subscribe(subscriptions.iter().copied());
        let receiver = client.take_receiver().expect("client receiver");
        app.realtime_broker().register(Arc::clone(&client));
        (client, receiver)
    }

    fn drain_events(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<ferrobase_realtime::Message>,
    ) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        while let Ok(message) = receiver.try_recv() {
            events.push((
                message.name.clone(),
                serde_json::from_slice(&message.data).expect("event payload"),
            ));
        }
        events
    }

    /// M3: Go defers the realtime after-success hooks to transaction commit, so
    /// a rolled-back batch emits no create/update/delete event; a committed
    /// batch still emits them.
    #[tokio::test]
    async fn rolled_back_batches_emit_no_realtime_events() {
        let server = test_server().await;
        let (_client, mut receiver) = register_realtime_client(&server.app, &["batch_public/*"]);

        // Rolled-back create.
        let (status, body) = post_batch(
            &server,
            json!({"requests": [
                {"method": "POST", "url": "/api/collections/batch_public/records",
                 "body": {"title": "rollback-create"}},
                {"method": "GET", "url": "/api/collections/doesnotexist/records"},
            ]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            drain_events(&mut receiver).is_empty(),
            "a rolled-back batch must not broadcast the aborted create"
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("rollback-create")).await,
            0
        );

        // Rolled-back update.
        seed_record(&server.app, "batch_public", "rollbackupd0001", "before").await;
        let (status, body) = post_batch(
            &server,
            json!({"requests": [
                {"method": "PATCH", "url": "/api/collections/batch_public/records/rollbackupd0001",
                 "body": {"title": "after"}},
                {"method": "GET", "url": "/api/collections/doesnotexist/records"},
            ]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            drain_events(&mut receiver).is_empty(),
            "a rolled-back batch must not broadcast the aborted update"
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("before")).await,
            1,
            "the update must have been rolled back"
        );

        // Rolled-back delete.
        let (status, body) = post_batch(
            &server,
            json!({"requests": [
                {"method": "DELETE", "url": "/api/collections/batch_public/records/rollbackupd0001"},
                {"method": "GET", "url": "/api/collections/doesnotexist/records"},
            ]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            drain_events(&mut receiver).is_empty(),
            "a rolled-back batch must not broadcast the aborted delete"
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("before")).await,
            1,
            "the delete must have been rolled back"
        );

        // The same operations committed do broadcast, in item order.
        let (status, body) = post_batch(
            &server,
            json!({"requests": [
                {"method": "POST", "url": "/api/collections/batch_public/records",
                 "body": {"title": "committed-create"}},
                {"method": "PATCH", "url": "/api/collections/batch_public/records/rollbackupd0001",
                 "body": {"title": "committed-update"}},
            ]}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let events = drain_events(&mut receiver);
        assert_eq!(
            events.len(),
            2,
            "a committed batch must broadcast every after-success event: {events:?}"
        );
        assert_eq!(events[0].0, "batch_public/*");
        assert_eq!(events[0].1["action"], "create");
        assert_eq!(events[0].1["record"]["title"], "committed-create");
        assert_eq!(events[1].1["action"], "update");
        assert_eq!(events[1].1["record"]["title"], "committed-update");
    }

    /// W1: a transient external writer makes the batch owner replay the whole
    /// unit instead of failing the request.
    ///
    /// The app connections use a 20 ms `busy_timeout`, so SQLite does not hide
    /// the contention: `begin_transaction_scope` returns `SQLITE_BUSY` while
    /// the external `BEGIN IMMEDIATE` is held. The wrapper then uses
    /// PocketBase's 12-retry schedule (100 ms -> 1 s) and starts the complete
    /// batch again once the writer commits. Both creates must be applied and
    /// broadcast exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transient_external_lock_retries_the_whole_batch_once() {
        let server = test_server_with_busy_timeout(Duration::from_millis(20)).await;
        let (_client, mut receiver) = register_realtime_client(&server.app, &["batch_public/*"]);

        let holder = Connection::open(&server.db_path).expect("external connection");
        holder
            .busy_timeout(Duration::from_millis(0))
            .expect("external busy timeout");
        holder
            .execute_batch("BEGIN IMMEDIATE")
            .expect("external writer takes the lock");

        let server_for_request = server.clone();
        let request = tokio::spawn(async move {
            post_batch(
                &server_for_request,
                json!({"requests": [
                    create_request("batch_public", "first"),
                    create_request("batch_public", "second"),
                ]}),
                None,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        holder
            .execute_batch("COMMIT")
            .expect("external writer releases the lock");

        let (status, body) = tokio::time::timeout(Duration::from_secs(30), request)
            .await
            .expect("the batch finishes within the retry budget")
            .expect("request task");
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().map(Vec::len), Some(2), "{body}");

        assert_eq!(
            count_records(&server.app, "batch_public", Some("first")).await,
            1,
            "a replayed batch must insert the first item exactly once"
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("second")).await,
            1,
            "a replayed batch must insert the second item exactly once"
        );
        let events = drain_events(&mut receiver);
        assert_eq!(
            events.len(),
            2,
            "a replayed batch must broadcast each after-success event once: {events:?}"
        );
        assert_eq!(events[0].1["record"]["title"], "first");
        assert_eq!(events[1].1["record"]["title"], "second");
    }

    /// W1: a persistent external writer exhausts the retry budget and returns
    /// PocketBase's generic batch envelope without leaving a row or an event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persistent_external_lock_returns_pb_envelope_and_rolls_back() {
        let server = test_server_with_busy_timeout(Duration::from_millis(20)).await;
        let (_client, mut receiver) = register_realtime_client(&server.app, &["batch_public/*"]);

        let holder = Connection::open(&server.db_path).expect("external connection");
        holder
            .busy_timeout(Duration::from_millis(0))
            .expect("external busy timeout");
        holder
            .execute_batch("BEGIN IMMEDIATE")
            .expect("external writer takes the lock");

        let (status, body) = tokio::time::timeout(
            Duration::from_secs(30),
            post_batch(
                &server,
                json!({"requests": [create_request("batch_public", "blocked")]}),
                None,
            ),
        )
        .await
        .expect("the request exhausts the retry budget");
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body,
            json!({"status": 400, "message": "Batch transaction failed.", "data": {}})
        );

        holder
            .execute_batch("ROLLBACK")
            .expect("external writer releases the lock");
        assert_eq!(
            count_records(&server.app, "batch_public", None).await,
            0,
            "an exhausted retry must not leave a partial batch"
        );
        assert!(
            drain_events(&mut receiver).is_empty(),
            "an exhausted retry must not broadcast a partial batch"
        );
    }

    /// W1: a lock observed by an item handler mid-batch rolls the executed
    /// items back and replays the whole transaction. The injection is
    /// deterministic (no SQLite timing): the first attempt applies item 0 and
    /// then reports busy before item 1, exactly like a handler that maps
    /// `SQLITE_BUSY` to its normal error envelope.
    #[tokio::test]
    async fn item_lock_retries_whole_batch_without_partial_apply() {
        let server = test_server().await;
        let (_client, mut receiver) = register_realtime_client(&server.app, &["batch_public/*"]);

        // Two item checks before the injected failure: item 0 runs on the
        // first attempt, item 1 reports the lock, so the retry must roll back
        // item 0's insert and broadcast nothing from the failed attempt.
        let countdown = Arc::new(AtomicUsize::new(2));
        let (status, body) = INJECT_LOCK_BEFORE_ITEM
            .scope(countdown, async {
                post_batch(
                    &server,
                    json!({"requests": [
                        create_request("batch_public", "first"),
                        create_request("batch_public", "second"),
                    ]}),
                    None,
                )
                .await
            })
            .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().map(Vec::len), Some(2), "{body}");
        assert_eq!(
            count_records(&server.app, "batch_public", Some("first")).await,
            1,
            "the first attempt's item must be rolled back, not duplicated"
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("second")).await,
            1
        );
        let events = drain_events(&mut receiver);
        assert_eq!(
            events.len(),
            2,
            "only the committed attempt may broadcast events: {events:?}"
        );
        assert_eq!(events[0].1["record"]["title"], "first");
        assert_eq!(events[1].1["record"]["title"], "second");
    }

    /// `DELETE` batch items run the relation cascade in the batch transaction:
    /// a later failing item restores every row *and* keeps the cascade-deleted
    /// records' storage files; a committed batch removes both.
    #[tokio::test]
    async fn cascade_delete_rolls_back_with_the_batch_and_keeps_files() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;

        // post <- comment (cascade) with a file on the comment.
        let mut posts = Collection::new_base("cascade_batch_posts");
        posts.add_field(Field::text("title").with_required(true));
        for rule in [
            "list_rule",
            "view_rule",
            "create_rule",
            "update_rule",
            "delete_rule",
        ] {
            match rule {
                "list_rule" => posts.list_rule = Some(String::new()),
                "view_rule" => posts.view_rule = Some(String::new()),
                "create_rule" => posts.create_rule = Some(String::new()),
                "update_rule" => posts.update_rule = Some(String::new()),
                "delete_rule" => posts.delete_rule = Some(String::new()),
                _ => {}
            }
        }
        server
            .app
            .save_collection(&mut posts, None)
            .await
            .expect("save posts");
        let mut comments = Collection::new_base("cascade_batch_comments");
        comments.add_field(Field::text("title").with_required(true));
        comments.add_field(
            Field::relation("parent", &posts.id, 1).with_option("cascadeDelete", json!(true)),
        );
        comments.add_field(Field::file("doc", 1024));
        comments.list_rule = Some(String::new());
        comments.view_rule = Some(String::new());
        comments.delete_rule = Some(String::new());
        server
            .app
            .save_collection(&mut comments, None)
            .await
            .expect("save comments");

        let post_id = "cascbp000000001".to_owned();
        let comment_id = "cascbc000000001".to_owned();
        {
            let (post, comment, collection_id) =
                (post_id.clone(), comment_id.clone(), comments.id.clone());
            server
                .app
                .db()
                .with_write(move |conn| {
                    conn.execute(
                        "INSERT INTO `cascade_batch_posts` (`id`, `title`) VALUES (?1, 'post')",
                        [&post],
                    )?;
                    conn.execute(
                        "INSERT INTO `cascade_batch_comments` (`id`, `title`, `parent`, `doc`)
                         VALUES (?1, 'comment', ?2, '[\"file.txt\"]')",
                        rusqlite::params![comment, post],
                    )
                })
                .await
                .expect("seed cascade rows");
            let dir = ferrobase_files::storage_root(&server.app.config().data_dir)
                .join(collection_id)
                .join(&comment_id);
            std::fs::create_dir_all(&dir).expect("storage dir");
            std::fs::write(dir.join("file.txt"), b"batch cascade file").expect("storage file");
        }
        let storage = ferrobase_files::storage_root(&server.app.config().data_dir)
            .join(&comments.id)
            .join(&comment_id);

        // Rollback: the DELETE item succeeds, the second item fails.
        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    {"method": "DELETE", "url": format!("/api/collections/cascade_batch_posts/records/{post_id}")},
                    {"method": "POST", "url": "/api/collections/does_not_exist/records", "body": {"title": "x"}}
                ]
            }),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Batch transaction failed.");
        assert_eq!(
            count_records(&server.app, "cascade_batch_posts", None).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "cascade_batch_comments", None).await,
            1
        );
        assert!(
            storage.exists(),
            "a rolled-back batch must keep cascade-deleted storage files"
        );

        // Commit: both the post and the cascaded comment (and its file) go away.
        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    {"method": "DELETE", "url": format!("/api/collections/cascade_batch_posts/records/{post_id}")}
                ]
            }),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["status"], 204);
        assert_eq!(
            count_records(&server.app, "cascade_batch_posts", None).await,
            0
        );
        assert_eq!(
            count_records(&server.app, "cascade_batch_comments", None).await,
            0
        );
        assert!(
            !storage.exists(),
            "a committed batch must delete cascade-deleted storage files"
        );
    }

    fn slug_create(collection: &str, title: &str, slug: Option<&str>) -> Value {
        let mut body = json!({"title": title});
        if let Some(slug) = slug {
            body["slug"] = json!(slug);
        }
        json!({
            "method": "POST",
            "url": format!("/api/collections/{collection}/records"),
            "body": body,
        })
    }

    #[tokio::test]
    async fn urlencoded_json_payload_creates_records() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;
        let payload = json!({
            "requests": [
                slug_create("batch_unique", "form1", Some("form1")),
                slug_create("batch_unique", "form2", Some("form2")),
            ]
        })
        .to_string();

        let (status, body) = post_urlencoded_batch(
            &server,
            "/api/batch",
            &[("@jsonPayload", payload.as_str())],
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body.as_array().expect("array");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["body"]["title"], "form1");
        assert_eq!(results[1]["body"]["title"], "form2");
        assert_eq!(
            count_records(&server.app, "batch_unique", Some("form1")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_unique", Some("form2")).await,
            1
        );
    }

    #[tokio::test]
    async fn urlencoded_plain_item_keys_are_ignored_like_go() {
        let server = test_server().await;

        // Go's struct binder cannot fill the `[]*InternalRequest` slice from
        // `requests.N.*` fields, so the batch form stays empty.
        let (status, body) = post_urlencoded_batch(
            &server,
            "/api/batch",
            &[
                ("requests.0.method", "POST"),
                ("requests.0.url", "/api/collections/batch_unique/records"),
                ("requests.0.body", "{\"title\":\"plain\"}"),
            ],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        assert_eq!(body["data"]["requests"]["code"], "validation_required");
        assert_eq!(body["data"]["requests"]["message"], "Cannot be blank.");
        assert_eq!(count_records(&server.app, "batch_unique", None).await, 0);
    }

    #[tokio::test]
    async fn urlencoded_malformed_payload_is_a_read_error() {
        let server = test_server().await;

        let (status, body) = post_urlencoded_batch(
            &server,
            "/api/batch",
            &[("@jsonPayload", "{\"requests\": [}")],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Failed to read the submitted batch data.");
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn urlencoded_malformed_escape_is_a_read_error() {
        let server = test_server().await;

        let (status, body) = send_raw_batch(
            &server,
            "/api/batch",
            "application/x-www-form-urlencoded",
            "@jsonPayload=%zz".to_owned(),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Failed to read the submitted batch data.");

        // Go's `url.ParseQuery` also rejects a `;` separator.
        let (status, _) = send_raw_batch(
            &server,
            "/api/batch",
            "application/x-www-form-urlencoded",
            "a=1;b=2".to_owned(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn urlencoded_query_payload_wins_over_the_body() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;
        let body_payload = json!({
            "requests": [create_request("batch_unique", "body-payload")]
        })
        .to_string();
        let query_payload = json!({
            "requests": [create_request("batch_unique", "query-payload")]
        })
        .to_string();
        let query = urlencoded_body(&[("@jsonPayload", query_payload.as_str())]);

        let (status, body) = post_urlencoded_batch(
            &server,
            &format!("/api/batch?{query}"),
            &[("@jsonPayload", body_payload.as_str())],
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        // `Request.ParseForm` appends the query values after the body values
        // and the binder applies every `@jsonPayload` in order, so the query
        // payload is the effective one.
        assert_eq!(body[0]["body"]["title"], "query-payload");
        assert_eq!(
            count_records(&server.app, "batch_unique", Some("body-payload")).await,
            0
        );
    }

    #[tokio::test]
    async fn urlencoded_max_requests_is_enforced() {
        let server = test_server().await;
        set_batch_settings(&server, |batch| batch.max_requests = 2).await;
        let token = superuser_token(&server.app).await;
        let payload = json!({
            "requests": [
                create_request("batch_unique", "a"),
                create_request("batch_unique", "b"),
                create_request("batch_unique", "c"),
            ]
        })
        .to_string();

        let (status, body) = post_urlencoded_batch(
            &server,
            "/api/batch",
            &[("@jsonPayload", payload.as_str())],
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        assert_eq!(
            body["data"]["requests"]["code"],
            "validation_length_too_long"
        );
        assert_eq!(
            body["data"]["requests"]["message"],
            "The length must be no more than 2."
        );
        assert_eq!(count_records(&server.app, "batch_unique", None).await, 0);
    }

    #[tokio::test]
    async fn multipart_body_payload_wins_over_the_query() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;
        let boundary = "batch-query-payload";
        let body_payload = json!({
            "requests": [create_request("batch_unique", "body-payload")]
        })
        .to_string();
        let query_payload = json!({
            "requests": [create_request("batch_unique", "query-payload")]
        })
        .to_string();
        let query = urlencoded_body(&[("@jsonPayload", query_payload.as_str())]);
        let body = multipart_body(boundary, &[("@jsonPayload", &body_payload)], &[]);

        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri(format!("/api/batch?{query}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header(header::AUTHORIZATION, token)
            .body(Body::from(body))
            .unwrap();
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("multipart query request");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&bytes).expect("json body");

        assert_eq!(status, StatusCode::OK, "{value}");
        // `ParseMultipartForm` appends the multipart values after the query
        // values, so the body payload wins here (unlike urlencoded).
        assert_eq!(value[0]["body"]["title"], "body-payload");
    }

    #[tokio::test]
    async fn duplicate_unique_values_in_a_batch_match_go() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    slug_create("batch_unique", "dup-one", Some("dup")),
                    slug_create("batch_unique", "dup-two", Some("dup")),
                ]
            }),
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Batch transaction failed.");
        let response = &body["data"]["requests"]["1"]["response"];
        assert_eq!(response["message"], "Failed to create record.");
        assert_eq!(response["data"]["slug"]["code"], "validation_not_unique");
        assert_eq!(response["data"]["slug"]["message"], "Value must be unique.");
        assert_eq!(count_records(&server.app, "batch_unique", None).await, 0);

        // Normal (non-batch) creates keep the identical envelope.
        let (status, _) = post_record(
            &server,
            "batch_unique",
            json!({"title": "direct-one", "slug": "direct"}),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = post_record(
            &server,
            "batch_unique",
            json!({"title": "direct-two", "slug": "direct"}),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Failed to create record.");
        assert_eq!(body["data"]["slug"]["code"], "validation_not_unique");
    }

    #[tokio::test]
    async fn duplicate_empty_unique_values_match_go() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;

        // The app-level probe skips empty values (Go's `validation.Required`
        // equivalent), so the database unique index decides. Go normalizes the
        // constraint failure into the same per-field validation error; the
        // batch must surface it instead of the generic data-less envelope.
        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    slug_create("batch_unique", "empty-one", None),
                    slug_create("batch_unique", "empty-two", None),
                ]
            }),
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let response = &body["data"]["requests"]["1"]["response"];
        assert_eq!(response["data"]["slug"]["code"], "validation_not_unique");
        assert_eq!(response["data"]["slug"]["message"], "Value must be unique.");
        assert_eq!(count_records(&server.app, "batch_unique", None).await, 0);

        let (status, _) = post_record(
            &server,
            "batch_unique",
            json!({"title": "direct-empty-one"}),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = post_record(
            &server,
            "batch_unique",
            json!({"title": "direct-empty-two"}),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"]["slug"]["code"], "validation_not_unique");
    }

    #[tokio::test]
    async fn partial_unique_index_allows_rows_outside_its_predicate() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;

        // The index is `WHERE title != 'skip'`, so two 'skip' rows with the
        // same slug are not covered by it. Go permits them; the old app-level
        // probe rejected them because it ignored the index predicate.
        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    slug_create("batch_unique_partial", "skip", Some("same")),
                    slug_create("batch_unique_partial", "skip", Some("same")),
                ]
            }),
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            count_records(&server.app, "batch_unique_partial", None).await,
            2
        );

        let (status, _) = post_record(
            &server,
            "batch_unique_partial",
            json!({"title": "skip", "slug": "same"}),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Rows inside the predicate still conflict, with the normalized Go
        // envelope.
        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    slug_create("batch_unique_partial", "keep", Some("kept")),
                    slug_create("batch_unique_partial", "keep", Some("kept")),
                ]
            }),
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let response = &body["data"]["requests"]["1"]["response"];
        assert_eq!(response["data"]["slug"]["code"], "validation_not_unique");
        assert_eq!(response["message"], "Failed to create record.");
        assert_eq!(
            count_records(&server.app, "batch_unique_partial", None).await,
            3
        );
    }
}
