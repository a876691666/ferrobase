//! File serving and short-lived file tokens.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, NaiveDateTime, Utc};
use ferrobase_core::{App, FileEvent, FileRef};
use ferrobase_files::mime;
use ferrobase_files::{
    StoredFileReader, ThumbSize, file_key, is_servable_thumb_size, validate_key,
};
use ferrobase_record::Record;
use ferrobase_schema::{Collection, FieldType, quote_identifier};
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};

use crate::auth::{AuthContext, AuthRecord, load_token_key};
use crate::error::ApiError;
use crate::records::{
    REQUEST_CONTEXT_PROTECTED_FILE, RequestInfo, query_one_by_id, query_one_map,
    record_satisfies_rule,
};

/// Environment override for [`DEFAULT_THUMB_WORKER_FALLBACK`]:
/// PocketBase's `PB_THUMBS_MAX_WORKERS` (`apis/file.go`).
const THUMB_WORKERS_ENV: &str = "PB_THUMBS_MAX_WORKERS";

/// Worker count used when the platform cannot report its parallelism.
///
/// Go's `runtime.NumCPU()` cannot fail, so this only covers exotic targets
/// where [`std::thread::available_parallelism`] does; preferring a single
/// worker keeps the gate bounded rather than falling back to "unlimited".
const DEFAULT_THUMB_WORKER_FALLBACK: usize = 1;

/// How long a request waits for a thumbnail worker before falling back to the
/// original file (PocketBase's `PB_THUMBS_MAX_WAIT`, default 60s).
const THUMB_WORKER_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Concurrency gate for lazy thumbnail generation (PocketBase's `thumbGenSem`
/// + `thumbGenPending`).
///
/// PocketBase bounds the number of simultaneous thumbnail decodes with a
/// weighted semaphore (`runtime.NumCPU()+2` permits configured through
/// `PB_THUMBS_MAX_WORKERS`) and coalesces identical requests with a
/// `singleflight` group. Without both, every concurrent `?thumb=` request
/// decodes the full source image on its own
/// (`crates/ferrobase-files/src/storage.rs`, `ensure_thumb_with_source`);
/// decoding is bounded only by `DEFAULT_MAX_SOURCE_PIXELS` (100 MP) per
/// request, so a burst of requests for one large image allocates hundreds of
/// megabytes per request and can exhaust the process memory. The per-key
/// singleflight slot is what makes identical bursts cheap: the first request
/// decodes and writes the thumbnail, the followers then find it through the
/// object store's attribute lookup and never decode. The semaphore bounds
/// *distinct* concurrent decodes.
#[derive(Debug)]
struct ThumbWorkerGate {
    semaphore: Arc<tokio::sync::Semaphore>,
    /// One async lock per in-flight thumbnail key (`singleflight`).
    inflight: std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// Holds one singleflight slot and one worker permit for the duration of a
/// thumbnail generation; both are released on drop.
struct ThumbWorkerLease {
    gate: Arc<ThumbWorkerGate>,
    key: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
    _key: tokio::sync::OwnedMutexGuard<()>,
}

impl std::fmt::Debug for ThumbWorkerLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThumbWorkerLease")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl Drop for ThumbWorkerLease {
    fn drop(&mut self) {
        // The fields are still alive here: this lease holds one `Arc` clone of
        // the key lock and the map holds the other, so `strong_count() <= 2`
        // means no other request is waiting on (or holding) it.
        self.gate.forget(&self.key);
    }
}

impl ThumbWorkerGate {
    fn new(permits: usize) -> Self {
        Self {
            semaphore: Arc::new(tokio::sync::Semaphore::new(permits.max(1))),
            inflight: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Drops the map entry for `key` once nothing else is waiting on it, so the
    /// map stays bounded by the number of in-flight thumbnails.
    fn forget(&self, key: &str) {
        let mut inflight = self
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inflight
            .get(key)
            .is_some_and(|lock| Arc::strong_count(lock) <= 2)
        {
            inflight.remove(key);
        }
    }
}

/// Waits for the per-key singleflight slot (first) and a worker permit
/// (second), or `None` when either wait timed out.
///
/// The key lock is taken before the permit so that requests for the same
/// thumbnail queue behind it without consuming worker slots.
async fn acquire_thumb_slot(gate: &Arc<ThumbWorkerGate>, key: String) -> Option<ThumbWorkerLease> {
    let key_lock = {
        let mut inflight = gate
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(inflight.entry(key.clone()).or_default())
    };

    let key_guard = match tokio::time::timeout(THUMB_WORKER_MAX_WAIT, key_lock.lock_owned()).await {
        Ok(guard) => guard,
        // A timed-out wait means "serve the original file" (PocketBase's thumb
        // error path); the key lock itself is never closed.
        Err(_) => {
            gate.forget(&key);
            return None;
        }
    };

    let permit = match tokio::time::timeout(
        THUMB_WORKER_MAX_WAIT,
        Arc::clone(&gate.semaphore).acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) | Err(_) => {
            drop(key_guard);
            gate.forget(&key);
            return None;
        }
    };

    Some(ThumbWorkerLease {
        gate: Arc::clone(gate),
        key,
        _permit: permit,
        _key: key_guard,
    })
}

/// Returns the process-wide thumbnail worker gate.
fn thumb_workers() -> Arc<ThumbWorkerGate> {
    static GATE: std::sync::OnceLock<Arc<ThumbWorkerGate>> = std::sync::OnceLock::new();
    Arc::clone(GATE.get_or_init(|| Arc::new(ThumbWorkerGate::new(thumb_worker_limit()))))
}

/// `PB_THUMBS_MAX_WORKERS`, defaulting to `NumCPU()+2` like
/// PocketBase's `apis/file.go`.
fn thumb_worker_limit() -> usize {
    thumb_worker_limit_from(
        std::thread::available_parallelism()
            .map_or(DEFAULT_THUMB_WORKER_FALLBACK, |value| value.get()),
        std::env::var(THUMB_WORKERS_ENV).ok().as_deref(),
    )
}

/// Pure form of [`thumb_worker_limit`] for tests.
///
/// Go parses the environment value with `cast.ToInt64` and falls back to
/// `NumCPU()+2` when it is missing, zero or negative.
fn thumb_worker_limit_from(cpus: usize, env_value: Option<&str>) -> usize {
    let parsed = env_value
        .map(str::trim)
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0);
    match parsed {
        Some(workers) => usize::try_from(workers).unwrap_or(usize::MAX),
        None => cpus.saturating_add(2).max(1),
    }
}

/// `POST /api/files/token`
pub(crate) async fn token(State(app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    // Go binds only `POST /api/files/token`; an unmatched GET/HEAD falls
    // through to the static-file catch-all, so with a `pb_public/index.html`
    // present it serves the SPA index (200 HTML) and otherwise PocketBase's
    // `File not found.` 404. Other methods get the generic router 404.
    if matches!(*request.method(), Method::GET | Method::HEAD) {
        return crate::public_static::dispatch(app.as_ref(), request).await;
    }
    if request.method() != Method::POST {
        return ApiError::not_found().into_response();
    }

    let Some(auth) = request.extensions().get::<AuthContext>().cloned() else {
        return ApiError::unauthorized("The request requires valid record authorization token.")
            .into_response();
    };
    let Some(collection) = app.collection(&auth.record.collection_id) else {
        return ApiError::not_found().into_response();
    };
    // `Record.NewFileToken()` requires an auth record; the loaded auth context
    // always points at one, so this mirrors Go's internal error path only.
    let Ok(options) = collection.options.as_auth() else {
        return ApiError::internal("Failed to create file token.").into_response();
    };

    let ttl = if options.file_token.duration > 0 {
        options.file_token.duration as u64
    } else {
        180
    };
    let token_key = match load_token_key(&app, &collection, &auth.record.id).await {
        Ok(token_key) => token_key,
        Err(_) => return ApiError::internal("Failed to create file token.").into_response(),
    };
    let signer = ferrobase_auth::file_token::sign_file_token(
        &auth.record.id,
        &collection.id,
        &token_key,
        &options.file_token.secret,
        std::time::Duration::from_secs(ttl),
        ferrobase_auth::now_unix(),
    );

    match signer {
        Ok(token) => {
            // PocketBase fires `OnFileTokenRequest` after `NewFileToken()`
            // succeeds, so the event carries the signed value and a handler may
            // replace it before the JSON response. Skip the record load and the
            // owned payload when no handler is bound (the no-hook fast path).
            let hook = &app.hooks().on_file_token;
            if hook.is_empty() {
                return Json(json!({ "token": token })).into_response();
            }
            let record = load_event_record(&app, &collection, &auth.record.id).await;
            // PocketBase's file events embed `*RequestEvent`, so `e.Request` is
            // the live token request (`core/events.go:420-437`).
            let hook_request = Arc::new(crate::request_context::from_request(&request, None));
            let mut event = FileEvent::token(
                FileRef::for_record(&collection.id, &collection.name, &auth.record.id),
                collection.as_ref().clone(),
                record,
                token,
            )
            .with_request(Some(hook_request));
            event.app = app.handle();
            // The `{"token": ...}` response is the chain's terminal default:
            // PocketBase's `apis/file.go:78` passes it as the one-off handler,
            // so a handler that returns without `next()` answers the empty
            // `200 OK` instead of the token. The token is read at `next()`
            // time, so a pre-`next()` replacement wins.
            let out: Arc<std::sync::Mutex<Option<Response>>> =
                Arc::new(std::sync::Mutex::new(None));
            if let Err(handler_error) = hook
                .trigger_chain(&mut event, {
                    let out = Arc::clone(&out);
                    move |event: &mut FileEvent| {
                        let token = event.token.clone().unwrap_or_default();
                        let out = Arc::clone(&out);
                        Box::pin(async move {
                            // PocketBase always runs this one-off default after
                            // `e.Next()` (`apis/file.go:78`); a response the
                            // handler wrote first keeps its status/headers and
                            // the token JSON is appended (Go's `net/http`).
                            *out.lock().unwrap() =
                                Some(Json(json!({ "token": token })).into_response());
                            Ok(())
                        })
                    }
                })
                .await
            {
                // `apis/file.go:78` returns the raw `OnFileTokenRequest`
                // error, so the unified mapping renders it as the handler's
                // own envelope or the generic `400` (not the 500 used for
                // internal failures). Anything already written wins over the
                // error: Go's `ErrorHandler` returns early on `Written()`
                // (`tools/router/router.go:166`) because the bytes are on the
                // wire and cannot be recalled. That includes the one-off
                // default body: a handler that calls `next()` and only then
                // returns an error has already run it, so both responses are
                // merged in write order (the hook's status/headers, then the
                // default body) before deciding about the envelope.
                tracing::warn!(%handler_error, record_id = %auth.record.id, "file token hook failed");
                let hook_response = crate::hook_errors::response_override(&mut event);
                let default_response = out.lock().unwrap().take();
                if let Some(response) =
                    crate::hook_response::merge_default_response(hook_response, default_response)
                {
                    return response;
                }
                return crate::hook_errors::hook_error(
                    crate::hook_errors::HookStage::Request,
                    &handler_error,
                )
                .into_response();
            }
            // PocketBase's one-off token default always runs after `e.Next()`;
            // a response the handler wrote first keeps its status/headers and
            // the token JSON is appended after it, Go's `net/http` write order.
            let hook_response = crate::hook_errors::response_override(&mut event);
            let default_response = out.lock().unwrap().take();
            crate::hook_response::merge_default_response(hook_response, default_response)
                .unwrap_or_else(crate::record_hooks::default_skipped_response)
        }
        Err(_) => ApiError::internal("Failed to create file token.").into_response(),
    }
}

/// Loads the addressable record for a [`FileEvent`].
///
/// The file-token handler only has the auth record id; load the full record so
/// the event exposes the same value PocketBase sets in `event.Record`. A load
/// failure only leaves `event.record` empty (the token itself stays valid), so
/// it never changes the endpoint's behavior.
async fn load_event_record(app: &App, collection: &Collection, record_id: &str) -> Option<Record> {
    let data = app
        .db()
        .with_conn_retry(|conn| query_one_by_id(conn, collection, record_id))
        .await
        .ok()??;
    Record::from_data(Arc::new(collection.clone()), data).ok()
}

/// `GET /api/files/{collection}/{record}/{filename}`
///
/// Mirrors `apis/file.go:download` + `tools/filesystem/filesystem.go:Serve`,
/// which delegates to Go's `http.ServeContent`. That means:
///
/// * no `ETag` is ever emitted (PocketBase does not set one for stored files);
/// * `Last-Modified` is the mtime of the bytes actually served (the lazily
///   generated thumbnail for `?thumb=`, the original file otherwise);
/// * `Range`/`If-Range` produce `206` with either a single range or a
///   `multipart/byteranges` body, and unsatisfiable ranges produce Go's `416`;
/// * `If-Match`/`If-Unmodified-Since` produce `412`; `If-None-Match` and
///   `If-Modified-Since` produce a bodyless `304` that keeps `Last-Modified`,
///   `Cache-Control`, `Content-Disposition` and the CSP but drops
///   `Content-Type`/`Content-Length` (Go's `writeNotModified`);
/// * `HEAD` keeps the full metadata but sends no body.
///
/// Auth still runs before any of that: an unauthorized request never reaches
/// the storage read nor any validator/caching header.
pub(crate) async fn serve(
    State(app): State<Arc<App>>,
    Path((collection_name, record_id, filename)): Path<(String, String, String)>,
    request: Request,
) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return ApiError::not_found().into_response();
    }

    let Some(collection) = app.collection(&collection_name) else {
        // The file route runs PocketBase's `collectionPathRateLimit`
        // middleware, whose lookup failure uses this specific 404 message.
        return ApiError::not_found_with("Missing or invalid collection context.").into_response();
    };
    let table = quote_identifier(&collection.name);
    let sql = format!("SELECT * FROM {table} WHERE id = ?1");
    let id = record_id.clone();
    let collection_for_query = Arc::new(collection.clone());
    let record = app
        .db()
        .with_conn_retry(move |conn| {
            query_one_map(
                conn,
                &sql,
                &[SqlValue::Text(id.clone())],
                &collection_for_query,
            )
        })
        .await;

    let record = match record {
        Ok(Some(record)) => record,
        Ok(None) => return ApiError::not_found().into_response(),
        Err(error) => {
            tracing::warn!(%error, "file record lookup failed");
            return ApiError::not_found().into_response();
        }
    };

    // Where the bytes live. For ordinary collections that is the record
    // itself; for views PocketBase serves the underlying base record's file
    // (`apis/file.go` + `core.FindRecordByViewFile`), which may have a
    // different collection and record id.
    let (field, files_collection_id, files_record_id) = if collection.is_view() {
        let Some(source) = view_file_source(&app, &collection, &record, &filename).await else {
            // Any resolution failure is Go's generic 404 (the error is only
            // surfaced through the wrapped `FindRecordByViewFile` error).
            return ApiError::not_found().into_response();
        };
        (source.field, source.collection_id, source.record_id)
    } else {
        let Some(field) = collection.fields.iter().find(|field| {
            field.field_type == FieldType::File && file_field_contains(field, &record, &filename)
        }) else {
            // Go's `download` reports a missing record/file-field with
            // `NotFoundError("", ...)`, i.e. the generic 404 message.
            return ApiError::not_found().into_response();
        };
        (field.clone(), collection.id.clone(), record_id.clone())
    };

    let protected = field
        .as_file()
        .map(|options| options.protected)
        .unwrap_or(false);
    let mut download_token = None;
    if protected {
        // Mirrors Go's `file.Download`: protected files ignore the request
        // bearer token entirely and authorize only through the short-lived
        // `?token=` file JWT, whose *own* record becomes `@request.auth` when
        // the record's `viewRule` is evaluated.
        let token = query_value(&request, "token");
        download_token = token.clone();
        let auth = match token.as_deref() {
            Some(token) => file_token_auth(&app, token).await,
            None => None,
        };
        // Capture the request-derived data before the rule evaluation await:
        // `Request` is not `Sync`, so a `&Request` must not live across it.
        let info = RequestInfo::from_http(&request, REQUEST_CONTEXT_PROTECTED_FILE);
        let superuser_ip_ok = crate::auth::superuser_ip_allowed(&app, &request);
        let authorized = protected_file_authorized(
            &app,
            &collection,
            &record_id,
            auth.as_ref(),
            &info,
            superuser_ip_ok,
        )
        .await;
        if !authorized {
            // PocketBase hides protected files: `CanAccessRecord` failure is
            // reported as the generic 404, not 403.
            return ApiError::not_found().into_response();
        }
    }

    let storage = match app.async_storage() {
        Ok(storage) => storage,
        Err(error) => {
            tracing::warn!(%error, "file storage open failed");
            // Go's `NewFilesystem` failure is a 500, not a missing file.
            return ApiError::internal("Filesystem initialization failure.").into_response();
        }
    };

    let allowed_thumbs = field
        .as_file()
        .ok()
        .and_then(|options| options.thumbs)
        .unwrap_or_default();
    // PocketBase's `thumbSize` is the raw query value: a non-empty value that
    // did not produce a thumbnail fills `ThumbError` even when the size is not
    // servable (`apis/file.go:198-200`).
    let requested_thumb = query_value(&request, "thumb").filter(|value| !value.is_empty());
    let thumb_size = requested_thumb
        .as_ref()
        .filter(|value| is_servable_thumb_size(value, &allowed_thumbs))
        .and_then(|value| ThumbSize::parse(value).ok());

    // PocketBase resolves the original attributes first and only generates a
    // thumbnail for the image types it knows how to re-encode. A valid but
    // unservable/undecodable thumb silently falls back to the original file.
    //
    // The attributes lookup is a `HEAD` for S3, so it is only performed when a
    // thumb was requested (`apis/file.go` does the same); a plain download is a
    // single `GET` request, exactly like Go.
    let original = if thumb_size.is_some() {
        match storage
            .attributes(
                files_collection_id.clone(),
                files_record_id.clone(),
                filename.clone(),
            )
            .await
        {
            Ok(attributes) => Some(attributes),
            Err(_) => return ApiError::not_found().into_response(),
        }
    } else {
        None
    };
    // PocketBase's `ThumbError`: set when the requested `?thumb=` fell back to
    // the original file, either because generation failed or because the
    // size/format is unsupported. A handler can read it and serve its own
    // thumbnail (the bytes already fall back to the original file).
    let mut thumb_error: Option<String> = None;
    let mut thumb_file = None;
    if let Some(size) = &thumb_size
        && let Some(original) = &original
        && mime::is_image_content_type(&original.content_type)
    {
        // Coalesce identical requests and bound the simultaneous decodes
        // (PocketBase's `thumbGenPending` + `thumbGenSem`). A wait that times
        // out only skips the thumbnail: the request falls back to the original
        // file, exactly like Go's failed `createThumb`.
        let key = format!("{files_collection_id}/{files_record_id}/{filename}/{size}");
        if let Some(_lease) = acquire_thumb_slot(&thumb_workers(), key).await {
            // The original's attributes were just fetched above: hand their
            // content type over so the thumbnail path does not issue a second
            // metadata request for the same object (Go's `Thumb` receives it
            // from `FileField`).
            match storage
                .ensure_thumb_with_source(
                    files_collection_id.clone(),
                    files_record_id.clone(),
                    filename.clone(),
                    *size,
                    Default::default(),
                    Some(original.content_type.clone()),
                )
                .await
            {
                Ok(Some(info)) => thumb_file = Some(info),
                Ok(None) => {}
                Err(error) => thumb_error = Some(error.to_string()),
            }
        } else {
            // Go's semaphore/context deadline is what surfaces as `ThumbError`
            // when the worker wait expires.
            thumb_error = Some("context deadline exceeded".to_owned());
        }
    }
    if requested_thumb.is_some() && thumb_file.is_none() && thumb_error.is_none() {
        thumb_error = Some(format!(
            "the thumb size {:?} or the original file format are not supported",
            requested_thumb.as_deref().unwrap_or_default()
        ));
    }

    // PocketBase's `OnFileDownloadRequest` stage: everything about the request
    // is resolved (record, file field, protected-file auth, thumbnail fallback)
    // but no bytes have been read yet. `apis/file.go:207` returns the raw hook
    // error, so the router maps it to the generic 400 envelope; only the
    // handler's own `fsys.Serve` failure becomes the 404 this stage adds.
    //
    // The served name reflects the representation selected above: the lazily
    // generated thumbnail when one exists, otherwise the requested filename.
    //
    // The response action is the chain's terminal default: PocketBase passes
    // `fsys.Serve(...)` as the one-off handler, so a handler that returns
    // without `next()` serves nothing and answers the empty `200 OK`. The tail
    // is moved into the terminal and only resolves the representation metadata
    // once `next()` runs, so an aborting handler still costs no storage I/O.
    let download_hook = &app.hooks().on_file_download;
    let served_name = thumb_file
        .as_ref()
        .map(|info| info.name.clone())
        .unwrap_or_else(|| filename.clone());
    // PocketBase's file events embed `*RequestEvent` (`core/events.go:425-437`),
    // so build the same snapshot the API-layer builder produces for the hook.
    // Skipped on the no-hook fast path below (`None`).
    let hook_request = (!download_hook.is_empty())
        .then(|| Arc::new(crate::request_context::from_request(&request, None)));
    let mut plan_input = DownloadPlanInput {
        request,
        storage,
        files_collection_id,
        files_record_id,
        filename: filename.clone(),
        thumb_file,
        thumb_size,
        default_served_path: None,
    };
    // Skip the event construction entirely when no handler is bound, so the
    // normal download path keeps its exact pre-hook cost.
    if download_hook.is_empty() {
        return serve_download(plan_input, None, None).await;
    }
    // PocketBase's `ServedPath`: the flat storage key of the representation the
    // response will serve (original file or thumbnail). A handler may replace
    // it; equality with this default means "serve the resolved representation".
    let default_served_path = match plan_input.thumb_file.as_ref() {
        Some(info) => info.key.clone(),
        None => match file_key(
            &plan_input.files_collection_id,
            &plan_input.files_record_id,
            &plan_input.filename,
        ) {
            Ok(key) => key,
            Err(_) => return ApiError::not_found().into_response(),
        },
    };
    plan_input.default_served_path = Some(default_served_path.clone());
    let event_record = Record::from_data(Arc::clone(&collection), record.clone()).ok();
    let mut event = FileEvent::download(
        FileRef::for_record(&collection.id, &collection.name, &record_id)
            .with_file(&field.name, &filename),
        collection.as_ref().clone(),
        event_record,
    )
    .with_token(download_token)
    .with_request(hook_request)
    .with_served_path(default_served_path)
    .with_served_name(served_name.clone());
    if let Some(thumb_error) = thumb_error {
        event = event.with_thumb_error(thumb_error);
    }
    event.app = app.handle();
    let out: Arc<std::sync::Mutex<Option<Response>>> = Arc::new(std::sync::Mutex::new(None));
    let tail = Arc::new(std::sync::Mutex::new(Some(plan_input)));
    if let Err(handler_error) = download_hook
        .trigger_chain(&mut event, {
            let out = Arc::clone(&out);
            let tail = Arc::clone(&tail);
            move |event: &mut FileEvent| {
                let out = Arc::clone(&out);
                let tail = tail.lock().unwrap().take();
                Box::pin(async move {
                    // PocketBase always runs `fsys.Serve` after `e.Next()`
                    // (`apis/file.go:207`), so a handler-written response keeps
                    // its status/headers and the file bytes are appended after
                    // it (Go's `net/http`).
                    if let Some(input) = tail {
                        // `ServedPath`/`ServedName` are read after the chain, so
                        // a handler can reroute the bytes or rename the
                        // download (`apis/file.go:209`).
                        let served_path = event.served_path.clone();
                        let served_name = event.served_name.clone().filter(|name| !name.is_empty());
                        let response = serve_download(input, served_path, served_name).await;
                        *out.lock().unwrap() = Some(response);
                    }
                    Ok(())
                })
            }
        })
        .await
    {
        tracing::warn!(
            %handler_error,
            collection = %collection.name,
            record_id = %record_id,
            filename = %filename,
            served_name = %served_name,
            "file download hook failed"
        );
        // `apis/file.go:207` returns the raw hook error, which the router maps
        // to the generic `400`. Anything already written wins over that error:
        // Go's `ErrorHandler` returns early on `Written()`
        // (`tools/router/router.go:166`) because the bytes are on the wire and
        // cannot be recalled. That includes the default `fsys.Serve` body: a
        // handler that calls `next()` and only then returns an error has
        // already produced the file bytes (or the serve error body), so both
        // responses merge in write order before the envelope is considered.
        let hook_response = crate::hook_errors::response_override(&mut event);
        let default_response = out.lock().unwrap().take();
        if let Some(response) =
            crate::hook_response::merge_default_response(hook_response, default_response)
        {
            return response;
        }
        return crate::hook_errors::hook_error(
            crate::hook_errors::HookStage::Request,
            &handler_error,
        )
        .into_response();
    }
    // PocketBase's `fsys.Serve` always runs after `e.Next()`; a response the
    // handler wrote first keeps its status/headers and the file bytes are
    // appended after it, Go's `net/http` write order.
    let hook_response = crate::hook_errors::response_override(&mut event);
    let default_response = out.lock().unwrap().take();
    crate::hook_response::merge_default_response(hook_response, default_response)
        .unwrap_or_else(crate::record_hooks::default_skipped_response)
}

/// Everything the download response tail needs once the hook chain lets it run.
///
/// The values are owned so the terminal default can be a `'static` chain
/// element; the representation metadata itself is resolved inside
/// [`serve_download`], after `next()`, exactly where PocketBase's one-off
/// `fsys.Serve` closure runs.
struct DownloadPlanInput {
    request: Request,
    storage: ferrobase_files::AsyncStorage,
    files_collection_id: String,
    files_record_id: String,
    filename: String,
    thumb_file: Option<ferrobase_files::ThumbFileInfo>,
    thumb_size: Option<ThumbSize>,
    /// `ServedPath` resolved before the hook; `None` on the no-hook fast path,
    /// where nothing can rewrite it.
    default_served_path: Option<String>,
}

/// Builds the file download response (PocketBase's `fsys.Serve` default).
///
/// `served_path`/`served_name` are the values the hook left in the event. A
/// `served_path` different from [`DownloadPlanInput::default_served_path`] is a
/// PocketBase-style reroute: the response serves that storage key instead of
/// the resolved record file. `served_name` is only a rename when it differs
/// from the automatically selected representation name.
async fn serve_download(
    input: DownloadPlanInput,
    served_path: Option<String>,
    served_name: Option<String>,
) -> Response {
    let DownloadPlanInput {
        request,
        storage,
        files_collection_id,
        files_record_id,
        filename,
        thumb_file,
        thumb_size,
        default_served_path,
    } = input;

    let force_download = download_requested(&request);
    // A handler may replace PocketBase's `ServedPath` to serve another stored
    // object (`apis/file.go:209` passes the mutable event field to
    // `fsys.Serve`).
    if let (Some(default), Some(path)) = (default_served_path.as_deref(), served_path.as_deref())
        && path != default
    {
        return serve_rerouted(
            request,
            storage,
            path.to_owned(),
            served_name.unwrap_or_default(),
            force_download,
        )
        .await;
    }

    // Resolve the representation metadata before negotiating the response.
    //
    // Opening a *local* file is free (a handle, no read) and yields the
    // metadata at the same time, so local requests open first. A remote (S3)
    // body streams: opening it starts a `GET Object` and the response headers
    // carry the metadata, which is exactly Go's single-`GET` shape for a
    // download. A `Range` request whose start is known up front takes the same
    // path (the response's `Content-Range` supplies the total size), so no
    // extra `HEAD` is issued before the ranged GET. `HEAD` and range shapes
    // that need the size first (suffix ranges, malformed headers) still
    // resolve metadata with a `HEAD` and open a body only when bytes are going
    // to be sent.
    let remote = storage.is_remote();
    let stream_offset = remote_stream_offset(&request);
    let mut preopened = None;
    let mut served = if let Some(info) = thumb_file {
        ServedMeta::from_thumb(info)
    } else if !remote {
        match storage
            .open(
                files_collection_id.clone(),
                files_record_id.clone(),
                filename.clone(),
            )
            .await
        {
            Ok(reader) => {
                let meta = ServedMeta::from_reader(&reader);
                preopened = Some(reader);
                meta
            }
            Err(_) => return ApiError::not_found().into_response(),
        }
    } else if let Some(offset) = stream_offset {
        match storage
            .open_range(
                files_collection_id.clone(),
                files_record_id.clone(),
                filename.clone(),
                offset,
            )
            .await
        {
            Ok(reader) => {
                let meta = ServedMeta::from_reader(&reader);
                preopened = Some(reader);
                meta
            }
            Err(error) if error.is_not_found() => {
                return ApiError::not_found().into_response();
            }
            // A `416` (the range start is past the end) or a transient
            // backend failure: resolve the size with a metadata lookup so the
            // plan still answers with Go's `416`/`500` shape.
            Err(_) => match storage
                .attributes(
                    files_collection_id.clone(),
                    files_record_id.clone(),
                    filename.clone(),
                )
                .await
            {
                Ok(attributes) => ServedMeta::from_attributes(attributes),
                Err(_) => return ApiError::not_found().into_response(),
            },
        }
    } else {
        match storage
            .attributes(
                files_collection_id.clone(),
                files_record_id.clone(),
                filename.clone(),
            )
            .await
        {
            Ok(attributes) => ServedMeta::from_attributes(attributes),
            Err(_) => return ApiError::not_found().into_response(),
        }
    };

    // PocketBase's `ServedName` is what `http.ServeContent` uses for
    // content-type negotiation and `Content-Disposition`, so a handler that
    // renamed the download wins over the automatically selected name.
    if let Some(name) = served_name
        && !name.is_empty()
        && served.name != name
    {
        served.name = name;
    }

    let mut plan = plan_content(&request, served.content(force_download));

    // `http.ServeContent` only touches the content after the conditional and
    // range checks passed, so only now is the body opened. A pre-opened body
    // is reused as-is: a full GET streams it and a `Range` is already
    // positioned at the negotiated start. `HEAD`/`304`/`412`/`416` never get
    // here.
    let source = if plan.needs_body() {
        if let Some(reader) = preopened.take() {
            Some(ServedBody::from(reader.body))
        } else {
            // Open exactly at the negotiated range start: for S3 that is a
            // single `Range: bytes=<start>-` GET instead of a full download.
            let mut offset = plan.stream_start().unwrap_or(0);
            let thumb_reader = if served.thumb {
                if remote {
                    storage
                        .open_thumb_range(
                            files_collection_id.clone(),
                            files_record_id.clone(),
                            filename.clone(),
                            thumb_size.expect("a thumb representation implies a thumb size"),
                            offset,
                        )
                        .await
                        .ok()
                } else {
                    storage
                        .open_thumb(
                            files_collection_id.clone(),
                            files_record_id.clone(),
                            filename.clone(),
                            thumb_size.expect("a thumb representation implies a thumb size"),
                        )
                        .await
                        .ok()
                }
            } else {
                None
            };
            let reader = match thumb_reader {
                Some(reader) => reader,
                None => {
                    if served.thumb {
                        // The thumbnail disappeared between `ensure_thumb` and
                        // the open; fall back to the original file like the
                        // previous read-based path did, rebuilding the plan
                        // from the original's own metadata so the headers stay
                        // truthful.
                        let attributes = match storage
                            .attributes(
                                files_collection_id.clone(),
                                files_record_id.clone(),
                                filename.clone(),
                            )
                            .await
                        {
                            Ok(attributes) => attributes,
                            Err(_) => return ApiError::not_found().into_response(),
                        };
                        served = ServedMeta::from_attributes(attributes);
                        plan = plan_content(&request, served.content(force_download));
                        offset = plan.stream_start().unwrap_or(0);
                    }
                    let opened = if remote {
                        storage
                            .open_range(
                                files_collection_id.clone(),
                                files_record_id.clone(),
                                filename.clone(),
                                offset,
                            )
                            .await
                    } else {
                        storage
                            .open(
                                files_collection_id.clone(),
                                files_record_id.clone(),
                                filename.clone(),
                            )
                            .await
                    };
                    match opened {
                        Ok(reader) => reader,
                        Err(_) => return ApiError::not_found().into_response(),
                    }
                }
            };
            Some(ServedBody::from(reader.body))
        }
    } else {
        None
    };

    let mut response = plan.finish(source);
    response
        .extensions_mut()
        .insert(crate::router::ServedFileHeaders);
    // PocketBase removes `X-Frame-Options` only for successfully served
    // files; the security-headers middleware adds it for every other
    // response.
    response.headers_mut().remove("x-frame-options");
    response
}

/// Serves a hook-rewritten `ServedPath` (PocketBase's `fsys.Serve(e.ServedPath,
/// e.ServedName)` with a path other than the resolved record file).
///
/// The key is validated and then opened through the object store directly, so a
/// reroute can point at any stored object (another record file, a thumbnail, a
/// plugin-mounted layout) and keeps the normal `ServeContent` negotiation:
/// `HEAD`/`304`/`412`/`416` never read the body, and a range opens exactly at
/// the negotiated offset. Any storage error is PocketBase's generic `404`
/// (`apis/file.go:211-213` wraps the `fsys.Serve` failure in `NotFoundError`).
async fn serve_rerouted(
    request: Request,
    storage: ferrobase_files::AsyncStorage,
    served_path: String,
    served_name: String,
    force_download: bool,
) -> Response {
    if validate_key(&served_path).is_err() {
        return ApiError::not_found().into_response();
    }
    let Some(attributes) = attributes_by_key(&storage, &served_path).await else {
        return ApiError::not_found().into_response();
    };
    let name = if served_name.is_empty() {
        served_path
            .rsplit('/')
            .next()
            .unwrap_or(&served_path)
            .to_owned()
    } else {
        served_name
    };
    let served = ServedMeta {
        name,
        stored_content_type: attributes.content_type,
        size: attributes.size,
        modified: attributes.modified,
        thumb: false,
    };
    let plan = plan_content(&request, served.content(force_download));
    let source = if plan.needs_body() {
        match open_by_key(&storage, &served_path, plan.stream_start().unwrap_or(0)).await {
            Some(reader) => Some(ServedBody::from(reader.body)),
            None => return ApiError::not_found().into_response(),
        }
    } else {
        None
    };
    let mut response = plan.finish(source);
    response
        .extensions_mut()
        .insert(crate::router::ServedFileHeaders);
    response.headers_mut().remove("x-frame-options");
    response
}

/// Metadata for a flat storage key, on the blocking pool (S3 is blocking).
async fn attributes_by_key(
    storage: &ferrobase_files::AsyncStorage,
    key: &str,
) -> Option<ferrobase_files::ObjectAttributes> {
    let storage = storage.shared();
    let key = key.to_owned();
    tokio::task::spawn_blocking(move || storage.object_store().attributes(&key))
        .await
        .ok()?
        .ok()
}

/// Opens a flat storage key at `offset`, on the blocking pool.
async fn open_by_key(
    storage: &ferrobase_files::AsyncStorage,
    key: &str,
    offset: u64,
) -> Option<StoredFileReader> {
    let storage = storage.shared();
    let key = key.to_owned();
    tokio::task::spawn_blocking(move || -> ferrobase_files::Result<StoredFileReader> {
        let reader = storage.object_store().open_range(&key, offset)?;
        Ok(StoredFileReader {
            name: key.rsplit('/').next().unwrap_or_default().to_owned(),
            content_type: reader.attributes.content_type,
            size: reader.attributes.size,
            modified: reader.attributes.modified,
            original_name: reader
                .attributes
                .metadata
                .get(ferrobase_files::META_ORIGINAL_FILENAME)
                .cloned(),
            body: reader.body,
        })
    })
    .await
    .ok()?
    .ok()
}

/// The offset a remote `GET` can start streaming from without a metadata
/// lookup first.
///
/// `None` means the response cannot be fetched before its size is known: a
/// `HEAD` request, a suffix range (`bytes=-500`) or a malformed `Range` header
/// (which still has to produce Go's `416`). Every other `GET` — including
/// multi-range requests, opened at the first range's start — can be answered
/// by one `GET Object` whose response headers carry the metadata.
pub(crate) fn remote_stream_offset(request: &Request) -> Option<u64> {
    if request.method() != Method::GET {
        return None;
    }
    let Some(value) = header_str(request.headers(), header::RANGE) else {
        return Some(0);
    };
    if value.is_empty() {
        return Some(0);
    }
    let ranges = value.strip_prefix("bytes=")?;
    let mut first_start: Option<u64> = None;
    for part in ranges.split(',') {
        let part = trim_ows(part);
        if part.is_empty() {
            continue;
        }
        let (start, end) = part.split_once('-')?;
        let start = trim_ows(start);
        let end = trim_ows(end);
        if start.is_empty() {
            // `<suffix-length>`: the start depends on the object size.
            return None;
        }
        let start: u64 = start.parse().ok()?;
        if !end.is_empty() && end.parse::<u64>().is_err() {
            return None;
        }
        first_start = Some(first_start.map_or(start, |current: u64| current.min(start)));
    }
    first_start.or(Some(0))
}

/// The representation chosen for a download (original file or thumbnail).
struct ServedMeta {
    name: String,
    stored_content_type: String,
    size: i64,
    modified: Option<SystemTime>,
    thumb: bool,
}

impl ServedMeta {
    fn from_thumb(info: ferrobase_files::ThumbFileInfo) -> Self {
        ServedMeta {
            name: info.name,
            stored_content_type: info.content_type,
            size: info.size,
            modified: info.modified,
            thumb: true,
        }
    }

    fn from_attributes(attributes: ferrobase_files::StoredFileAttributes) -> Self {
        ServedMeta {
            name: attributes.name,
            stored_content_type: attributes.content_type,
            size: attributes.size,
            modified: attributes.modified,
            thumb: false,
        }
    }

    fn from_reader(reader: &ferrobase_files::StoredFileReader) -> Self {
        ServedMeta {
            name: reader.name.clone(),
            stored_content_type: reader.content_type.clone(),
            size: reader.size,
            modified: reader.modified,
            thumb: false,
        }
    }

    /// Representation metadata for `http.ServeContent`-style negotiation.
    fn content(&self, force_download: bool) -> ServedContent {
        // `Serve` sets these before `http.ServeContent`, so they survive a
        // `304` (except `Content-Type`, which `writeNotModified` deletes).
        let content_type = mime::serve_content_type(&self.name, &self.stored_content_type);
        ServedContent {
            size: u64::try_from(self.size).unwrap_or(0),
            content_disposition: mime::content_disposition(
                &self.name,
                force_download,
                &content_type,
            ),
            content_type,
            modified: self.modified.map(Into::into),
        }
    }
}

/// The representation metadata for a response served through Go's
/// `http.ServeContent`.
pub(crate) struct ServedContent {
    /// Size of the representation in bytes.
    pub size: u64,
    /// `Content-Type` set before `http.ServeContent` runs.
    pub content_type: String,
    /// `Content-Disposition` set before `http.ServeContent` runs.
    pub content_disposition: String,
    /// The representation's modification time, when known.
    pub modified: Option<DateTime<Utc>>,
}

/// The body of a served representation.
///
/// `File` and `Remote` are the streaming paths: the response body is pumped in
/// bounded chunks (from disk, or from a ranged S3 `GET`), so a 50 MiB download
/// never allocates 50 MiB. `Bytes` is the fallback for in-memory sources (the
/// static/backup handlers that already have bytes, and buffered object
/// stores).
pub(crate) enum ServedBody {
    /// A seekable local file streamed in 64 KiB chunks.
    File(std::fs::File),
    /// A seekable streamed remote object (S3).
    Remote(ferrobase_files::ObjectBody),
    /// An in-memory body.
    Bytes(Bytes),
}

impl From<ferrobase_files::ObjectBody> for ServedBody {
    fn from(body: ferrobase_files::ObjectBody) -> Self {
        match body {
            ferrobase_files::ObjectBody::File(file) => ServedBody::File(file),
            remote @ ferrobase_files::ObjectBody::Remote(_) => ServedBody::Remote(remote),
            ferrobase_files::ObjectBody::Buffered(cursor) => {
                ServedBody::Bytes(Bytes::from(cursor.into_inner()))
            }
        }
    }
}

/// One chunk/segment of a streamed file body.
enum FileSegment {
    Bytes(Bytes),
    /// `length` bytes starting at `start`, read from the file.
    File {
        start: u64,
        length: u64,
    },
}

/// Size of the chunk the streaming reader copies out of the file per read.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Streams `segments` from `source` as an axum body.
///
/// The reads happen on a dedicated blocking task, so the async runtime is never
/// blocked and the handler's future stays small. At most
/// [`STREAM_CHUNK_BYTES`] plus the channel capacity is resident per response,
/// independent of the file size. Dropping the response (client disconnect)
/// closes the channel, which makes the blocking task exit at its next send.
fn segments_body<S>(source: S, segments: Vec<FileSegment>) -> Body
where
    S: std::io::Read + std::io::Seek + Send + 'static,
{
    let (sender, receiver) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(8);
    tokio::task::spawn_blocking(move || {
        let mut file = source;
        let mut buffer = vec![0u8; STREAM_CHUNK_BYTES];
        for segment in segments {
            match segment {
                FileSegment::Bytes(bytes) => {
                    if sender.blocking_send(Ok(bytes)).is_err() {
                        return;
                    }
                }
                FileSegment::File { start, length } => {
                    if let Err(error) = seek_to(&mut file, start) {
                        let _ = sender.blocking_send(Err(error));
                        return;
                    }
                    let mut remaining = length;
                    while remaining > 0 {
                        let want = remaining.min(buffer.len() as u64) as usize;
                        match std::io::Read::read(&mut file, &mut buffer[..want]) {
                            Ok(0) => {
                                let _ = sender.blocking_send(Err(std::io::Error::new(
                                    std::io::ErrorKind::UnexpectedEof,
                                    "stored file ended before the promised range",
                                )));
                                return;
                            }
                            Ok(read) => {
                                remaining -= read as u64;
                                if sender
                                    .blocking_send(Ok(Bytes::copy_from_slice(&buffer[..read])))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Err(error) => {
                                let _ = sender.blocking_send(Err(error));
                                return;
                            }
                        }
                    }
                }
            }
        }
    });

    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    });
    Body::from_stream(stream)
}

fn seek_to<S: std::io::Seek>(source: &mut S, offset: u64) -> std::io::Result<()> {
    source.seek(std::io::SeekFrom::Start(offset)).map(|_| ())
}

/// How the (already negotiated) response body must be produced.
pub(crate) enum BodySpec {
    /// The whole representation.
    Full { size: u64 },
    /// Exactly one byte range.
    Range(ByteRange),
    /// `multipart/byteranges` over two or more ranges.
    Multipart {
        boundary: String,
        ranges: Vec<ByteRange>,
        size: u64,
        content_type: String,
    },
}

/// A negotiated response: headers/status plus the body it still needs.
pub(crate) struct ContentPlan {
    response: Response,
    body: Option<BodySpec>,
}

impl ContentPlan {
    /// A plan whose headers were negotiated by the caller.
    ///
    /// The static-file handler uses this to share the streaming body machinery
    /// while keeping its own header set (no `Cache-Control`/CSP there).
    pub(crate) fn from_parts(response: Response, body: Option<BodySpec>) -> Self {
        ContentPlan { response, body }
    }
    /// Whether bytes must actually be sent (false for `HEAD`, `304`, `412` and
    /// `416`).
    pub(crate) fn needs_body(&self) -> bool {
        self.body.is_some()
    }

    /// The object offset the negotiated body starts at, when it needs bytes.
    ///
    /// Used to open a remote body with a single ranged `GET` positioned at the
    /// first byte that will be sent (`0` for a full response, the first
    /// range's start for a `206`).
    pub(crate) fn stream_start(&self) -> Option<u64> {
        match self.body.as_ref()? {
            BodySpec::Full { .. } => Some(0),
            BodySpec::Range(range) => Some(range.start),
            BodySpec::Multipart { ranges, .. } => ranges.iter().map(|range| range.start).min(),
        }
    }

    /// Attaches the negotiated body. `source` must be `None` exactly when
    /// [`ContentPlan::needs_body`] is false.
    pub(crate) fn finish(self, source: Option<ServedBody>) -> Response {
        let ContentPlan { mut response, body } = self;
        let Some(spec) = body else {
            return response;
        };
        let source = source.expect("a body-carrying plan needs a source");
        *response.body_mut() = match (source, spec) {
            (ServedBody::Bytes(bytes), BodySpec::Full { .. }) => Body::from(bytes),
            (ServedBody::Bytes(bytes), BodySpec::Range(range)) => {
                // A remote object could have been replaced between the
                // metadata lookup and the body read; clamp instead of
                // panicking on a stale size.
                let start = usize::try_from(range.start).unwrap_or(usize::MAX);
                let end = usize::try_from(range.start.saturating_add(range.length))
                    .unwrap_or(usize::MAX)
                    .min(bytes.len());
                Body::from(bytes.slice(start.min(end)..end))
            }
            (
                ServedBody::Bytes(bytes),
                BodySpec::Multipart {
                    boundary,
                    ranges,
                    size,
                    content_type,
                },
            ) => Body::from(multipart_body(
                &ranges,
                &bytes,
                size,
                &content_type,
                &boundary,
            )),
            (ServedBody::File(file), BodySpec::Full { size }) => file_body(
                file,
                vec![FileSegment::File {
                    start: 0,
                    length: size,
                }],
            ),
            (ServedBody::File(file), BodySpec::Range(range)) => file_body(
                file,
                vec![FileSegment::File {
                    start: range.start,
                    length: range.length,
                }],
            ),
            (
                ServedBody::File(file),
                BodySpec::Multipart {
                    boundary,
                    ranges,
                    size,
                    content_type,
                },
            ) => file_body(
                file,
                multipart_segments(&boundary, &ranges, size, &content_type),
            ),
            (ServedBody::Remote(body), BodySpec::Full { size }) => segments_body(
                body,
                vec![FileSegment::File {
                    start: 0,
                    length: size,
                }],
            ),
            (ServedBody::Remote(body), BodySpec::Range(range)) => segments_body(
                body,
                vec![FileSegment::File {
                    start: range.start,
                    length: range.length,
                }],
            ),
            (
                ServedBody::Remote(body),
                BodySpec::Multipart {
                    boundary,
                    ranges,
                    size,
                    content_type,
                },
            ) => segments_body(
                body,
                multipart_segments(&boundary, &ranges, size, &content_type),
            ),
        };
        response
    }
}

/// The body segments of a `multipart/byteranges` response.
fn multipart_segments(
    boundary: &str,
    ranges: &[ByteRange],
    size: u64,
    content_type: &str,
) -> Vec<FileSegment> {
    let mut segments = Vec::with_capacity(ranges.len() * 2 + 1);
    for (index, range) in ranges.iter().enumerate() {
        segments.push(FileSegment::Bytes(Bytes::from(multipart_part_framing(
            boundary,
            index,
            *range,
            size,
            content_type,
        ))));
        segments.push(FileSegment::File {
            start: range.start,
            length: range.length,
        });
    }
    segments.push(FileSegment::Bytes(Bytes::from(multipart_trailer(boundary))));
    segments
}

/// Body size above which a file response is streamed from a blocking task.
///
/// Small files (thumbnails, avatars, static assets) are read inline: a few
/// page-cached kilobytes cost less than a `spawn_blocking` round-trip and a
/// channel, and the memory used is bounded by this constant. Anything larger
/// streams with a constant 64 KiB working set.
const INLINE_BODY_LIMIT: u64 = 256 * 1024;

/// Builds the body for a local file, reading small representations inline and
/// streaming large ones.
fn file_body(mut file: std::fs::File, segments: Vec<FileSegment>) -> Body {
    if let Some(bytes) = inline_file_body(&mut file, &segments) {
        return Body::from(bytes);
    }
    segments_body(file, segments)
}

/// Reads all `segments` into memory when their combined size is at most
/// [`INLINE_BODY_LIMIT`]; `None` means the body must be streamed.
fn inline_file_body(file: &mut std::fs::File, segments: &[FileSegment]) -> Option<Bytes> {
    use std::io::{Read as _, Seek as _};

    let mut total = 0u64;
    for segment in segments {
        total = total.saturating_add(match segment {
            FileSegment::Bytes(bytes) => bytes.len() as u64,
            FileSegment::File { length, .. } => *length,
        });
        if total > INLINE_BODY_LIMIT {
            return None;
        }
    }

    let mut body = Vec::with_capacity(total as usize);
    for segment in segments {
        match segment {
            FileSegment::Bytes(bytes) => body.extend_from_slice(bytes),
            FileSegment::File { start, length } => {
                file.seek(std::io::SeekFrom::Start(*start)).ok()?;
                let offset = body.len();
                body.resize(offset + *length as usize, 0);
                file.read_exact(&mut body[offset..]).ok()?;
            }
        }
    }
    Some(Bytes::from(body))
}

/// Negotiates a response like Go's `http.ServeContent` for a resource without
/// an `ETag`.
///
/// Shared by the `/api/files` download handler and the backup download
/// handler: both call PocketBase's filesystem `Serve` (which delegates to
/// `http.ServeContent`), so the cache headers, RFC 7232 preconditions,
/// `Range`/`If-Range` handling and `HEAD` semantics must match.
///
/// The response sets `Cache-Control`, `Content-Security-Policy`,
/// `Last-Modified` and the caller supplied representation headers;
/// `Content-Type` is dropped from a `304` (`writeNotModified`) and `Range`
/// errors use Go's plain-text `416` shape. No representation byte is read:
/// the caller opens the body only when [`ContentPlan::needs_body`] is true.
pub(crate) fn plan_content(request: &Request, content: ServedContent) -> ContentPlan {
    let ServedContent {
        size,
        content_type,
        content_disposition,
        modified,
    } = content;

    let mut response = Response::new(Body::empty());
    {
        let headers = response.headers_mut();
        set_header(headers, header::CONTENT_TYPE, &content_type);
        set_header(headers, header::CONTENT_DISPOSITION, &content_disposition);
        set_header(headers, header::CACHE_CONTROL, mime::SERVED_CACHE_CONTROL);
        set_header(
            headers,
            HeaderName::from_static("content-security-policy"),
            mime::SERVED_CONTENT_SECURITY_POLICY,
        );
        if let Some(modified) = modified {
            set_header(headers, header::LAST_MODIFIED, format_http_date(modified));
        }
    }
    let complete = |response: Response| ContentPlan {
        response,
        body: None,
    };

    let range = match check_preconditions(request, modified) {
        Precondition::NotModified => {
            // Go's writeNotModified: drop representation metadata, keep the
            // cache-relevant headers. `Last-Modified` is kept because no ETag
            // is emitted for stored files.
            let headers = response.headers_mut();
            headers.remove(header::CONTENT_TYPE);
            headers.remove(header::CONTENT_LENGTH);
            headers.remove(header::CONTENT_ENCODING);
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            // A `Body::empty()` has an exact size hint of 0, which makes
            // axum's top-level route re-add `content-length: 0`; Go's
            // `writeNotModified` sends no Content-Length for a 304. Use an
            // empty body with an unknown size hint instead.
            *response.body_mut() = Body::new(EmptyUnboundedBody);
            return complete(response);
        }
        Precondition::Failed => {
            *response.status_mut() = StatusCode::PRECONDITION_FAILED;
            response
                .headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
            return complete(response);
        }
        Precondition::Proceed(range) => range,
    };

    let mut ranges = match parse_range(range.as_deref(), size) {
        Ok(ranges) => ranges,
        // Go 1.22+: an empty file ignores the Range header and returns 200.
        Err(RangeError::NoOverlap) if size == 0 => Vec::new(),
        Err(RangeError::NoOverlap) => {
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{size}")).unwrap(),
            );
            return complete(range_error(
                response,
                request.method() == Method::HEAD,
                "invalid range: failed to overlap",
            ));
        }
        Err(RangeError::Invalid) => {
            return complete(range_error(
                response,
                request.method() == Method::HEAD,
                "invalid range",
            ));
        }
    };
    // Go ignores ranges whose combined size exceeds the file (range flood
    // protection) and serves the whole representation instead.
    if ranges
        .iter()
        .fold(0u64, |total, range| total.saturating_add(range.length))
        > size
    {
        ranges.clear();
    }

    let is_head = request.method() == Method::HEAD;
    let status;
    let body;
    match ranges.len() {
        0 => {
            let headers = response.headers_mut();
            set_header(headers, header::ACCEPT_RANGES, "bytes");
            set_header(headers, header::CONTENT_LENGTH, size.to_string());
            status = StatusCode::OK;
            body = Some(BodySpec::Full { size });
        }
        1 => {
            let range = ranges[0];
            let headers = response.headers_mut();
            set_header(headers, header::CONTENT_RANGE, content_range(range, size));
            set_header(headers, header::ACCEPT_RANGES, "bytes");
            set_header(headers, header::CONTENT_LENGTH, range.length.to_string());
            status = StatusCode::PARTIAL_CONTENT;
            body = Some(BodySpec::Range(range));
        }
        _ => {
            let boundary = multipart_boundary();
            let length = multipart_len(&ranges, size, &content_type, &boundary);
            let headers = response.headers_mut();
            set_header(
                headers,
                header::CONTENT_TYPE,
                format!("multipart/byteranges; boundary={boundary}"),
            );
            set_header(headers, header::ACCEPT_RANGES, "bytes");
            set_header(headers, header::CONTENT_LENGTH, length.to_string());
            status = StatusCode::PARTIAL_CONTENT;
            body = Some(BodySpec::Multipart {
                boundary,
                ranges,
                size,
                content_type: content_type.clone(),
            });
        }
    }

    *response.status_mut() = status;
    // `HEAD` advertises the same metadata but sends no representation bytes,
    // so the body is never opened for it.
    ContentPlan {
        response,
        body: if is_head { None } else { body },
    }
}

/// Negotiates a static-file response exactly like Go's `http.ServeContent`,
/// without the stored-file `Cache-Control`/CSP headers.
///
/// This is the shared core of PocketBase's `apis.Static` handler: it is called
/// with the representation metadata the filesystem stat reported, and returns
/// a [`ContentPlan`] whose body the caller attaches after opening the file.
/// The response carries `Last-Modified` and `Accept-Ranges`, handles the RFC
/// 7232 preconditions (`304`/`412`), `Range`/`If-Range` (`206`/`416`, including
/// `multipart/byteranges`) and keeps `HEAD` bodyless.
pub(crate) fn plan_static_content(
    request: &Request,
    size: u64,
    modified: Option<SystemTime>,
    content_type: &str,
) -> ContentPlan {
    let is_head = request.method() == Method::HEAD;

    let mut response = Response::new(Body::empty());
    if let Some(modified) = modified {
        set_header(
            response.headers_mut(),
            header::LAST_MODIFIED,
            httpdate::fmt_http_date(modified),
        );
    }
    let complete = |response: Response| ContentPlan {
        response,
        body: None,
    };

    let range = match check_preconditions_for_headers(
        request.headers(),
        modified.map(DateTime::<Utc>::from),
    ) {
        Precondition::Failed => {
            *response.status_mut() = StatusCode::PRECONDITION_FAILED;
            if is_head {
                *response.body_mut() = Body::new(EmptyUnboundedBody);
            } else {
                response
                    .headers_mut()
                    .insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
            }
            return complete(response);
        }
        Precondition::NotModified => {
            // Go's `writeNotModified`: no Content-Type/Content-Length
            // (never set yet here) and a body with an unknown size hint so
            // axum does not add `Content-Length: 0`.
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            *response.body_mut() = Body::new(EmptyUnboundedBody);
            return complete(response);
        }
        Precondition::Proceed(range) => range,
    };

    let mut ranges = match parse_range(range.as_deref(), size) {
        Ok(ranges) => ranges,
        // Go 1.22+: an empty file ignores the Range header and returns 200.
        Err(RangeError::NoOverlap) if size == 0 => Vec::new(),
        Err(RangeError::NoOverlap) => {
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{size}")).unwrap(),
            );
            return complete(range_error(
                response,
                is_head,
                "invalid range: failed to overlap",
            ));
        }
        Err(RangeError::Invalid) => {
            return complete(range_error(response, is_head, "invalid range"));
        }
    };
    // Range flood protection: a range set larger than the file is ignored.
    if ranges
        .iter()
        .fold(0u64, |total, range| total.saturating_add(range.length))
        > size
    {
        ranges.clear();
    }

    let status;
    let body;
    match ranges.len() {
        0 => {
            let headers = response.headers_mut();
            set_header(headers, header::ACCEPT_RANGES, "bytes");
            set_header(headers, header::CONTENT_TYPE, content_type);
            set_header(headers, header::CONTENT_LENGTH, size.to_string());
            status = StatusCode::OK;
            body = Some(BodySpec::Full { size });
        }
        1 => {
            let range = ranges[0];
            let headers = response.headers_mut();
            set_header(headers, header::CONTENT_TYPE, content_type);
            set_header(headers, header::CONTENT_RANGE, content_range(range, size));
            set_header(headers, header::ACCEPT_RANGES, "bytes");
            set_header(headers, header::CONTENT_LENGTH, range.length.to_string());
            status = StatusCode::PARTIAL_CONTENT;
            body = Some(BodySpec::Range(range));
        }
        _ => {
            let boundary = multipart_boundary();
            let length = multipart_len(&ranges, size, content_type, &boundary);
            let headers = response.headers_mut();
            set_header(
                headers,
                header::CONTENT_TYPE,
                format!("multipart/byteranges; boundary={boundary}"),
            );
            set_header(headers, header::ACCEPT_RANGES, "bytes");
            set_header(headers, header::CONTENT_LENGTH, length.to_string());
            status = StatusCode::PARTIAL_CONTENT;
            body = Some(BodySpec::Multipart {
                boundary,
                ranges,
                size,
                content_type: content_type.to_owned(),
            });
        }
    }

    *response.status_mut() = status;
    ContentPlan {
        response,
        body: if is_head { None } else { body },
    }
}

/// Authorization for a file field marked `protected` (`apis/file.go:download`).
///
/// Go treats the `?token=` file token as the request identity: it loads the
/// record and checks the collection's `viewRule`.
///
/// An always-empty body whose size hint is unknown, so axum does not infer a
/// `Content-Length` for a `304 Not Modified` response. Shared with the static
/// handler, whose `http.ServeContent` semantics are the same.
pub(crate) struct EmptyUnboundedBody;

impl HttpBody for EmptyUnboundedBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::task::Poll::Ready(None)
    }
}

/// Outcome of the RFC 7232 precondition checks that `http.ServeContent` runs.
pub(crate) enum Precondition {
    /// Continue serving; the value is the `Range` header to honor, when any.
    Proceed(Option<String>),
    NotModified,
    Failed,
}

/// Implements Go's `checkPreconditions` (`net/http/fs.go`) for a response that
/// never has an `ETag`.
///
/// Shared by the `/api/files` download handler and the static handler: both
/// serve through Go's `http.ServeContent`, so `If-Match`,
/// `If-Unmodified-Since`, `If-None-Match` and `If-Modified-Since` must behave
/// exactly the same way.
pub(crate) fn check_preconditions(
    request: &Request,
    modified: Option<DateTime<Utc>>,
) -> Precondition {
    check_preconditions_for_headers(request.headers(), modified)
}

/// [`check_preconditions`] for callers that only have the request headers (the
/// static handler, where holding a `&Request` across an `await` would make the
/// handler future non-`Send`).
pub(crate) fn check_preconditions_for_headers(
    headers: &HeaderMap,
    modified: Option<DateTime<Utc>>,
) -> Precondition {
    let modified = modified.map(truncate_to_second);

    // Go's `Header.Get` returns "" for a missing header and treats an empty
    // value as absent for If-Match/If-None-Match/If-Range.
    let if_match = header_str(headers, header::IF_MATCH).filter(|value| !value.is_empty());
    let if_none_match =
        header_str(headers, header::IF_NONE_MATCH).filter(|value| !value.is_empty());

    // checkIfMatch / checkIfUnmodifiedSince
    if let Some(value) = if_match {
        if !if_match_proceeds(value) {
            return Precondition::Failed;
        }
    } else if let Some(value) = header_str(headers, header::IF_UNMODIFIED_SINCE)
        && let (Some(modified), Some(date)) = (modified, parse_http_date(value))
        && modified > date
    {
        return Precondition::Failed;
    }

    // checkIfNoneMatch / checkIfModifiedSince. A present but non-matching
    // If-None-Match suppresses If-Modified-Since, per RFC 7232 §6.
    if let Some(value) = if_none_match {
        if if_none_match_matches(value) {
            return Precondition::NotModified;
        }
    } else if let Some(value) = header_str(headers, header::IF_MODIFIED_SINCE)
        && let (Some(modified), Some(date)) = (modified, parse_http_date(value))
        && modified <= date
    {
        return Precondition::NotModified;
    }

    let range = header_str(headers, header::RANGE).filter(|value| !value.is_empty());
    let range = match range {
        Some(value) => match header_str(headers, header::IF_RANGE) {
            Some(if_range) if !if_range.is_empty() && !if_range_allows(if_range, modified) => None,
            _ => Some(value.to_owned()),
        },
        None => None,
    };
    Precondition::Proceed(range)
}

/// Go's `checkIfMatch` for a resource without an `ETag`: `*` proceeds,
/// any other (well-formed) tag list can never match and yields `412`.
fn if_match_proceeds(value: &str) -> bool {
    let mut rest = value;
    loop {
        rest = trim_ows(rest);
        if rest.is_empty() {
            return false;
        }
        if let Some(next) = rest.strip_prefix(',') {
            rest = next;
            continue;
        }
        if rest.starts_with('*') {
            return true;
        }
        match scan_etag(rest) {
            Some((_, next)) => rest = next,
            None => return false,
        }
    }
}

/// Go's `checkIfNoneMatch` for a resource without an `ETag`: only `*` matches.
fn if_none_match_matches(value: &str) -> bool {
    let mut rest = value;
    loop {
        rest = trim_ows(rest);
        if rest.is_empty() {
            return false;
        }
        if let Some(next) = rest.strip_prefix(',') {
            rest = next;
            continue;
        }
        if rest.starts_with('*') {
            return true;
        }
        match scan_etag(rest) {
            Some((_, next)) => rest = next,
            None => return false,
        }
    }
}

/// Go's `checkIfRange`: a date form only applies the range when it equals the
/// representation's mtime (whole seconds); an `ETag` form never matches.
fn if_range_allows(value: &str, modified: Option<DateTime<Utc>>) -> bool {
    if scan_etag(value).is_some() {
        return false;
    }
    let Some(modified) = modified else {
        return false;
    };
    parse_http_date(value).is_some_and(|date| date.timestamp() == modified.timestamp())
}

/// Scans one `ETag` at the start of `value` (`scanETag` in Go), returning the
/// tag and the unconsumed remainder.
fn scan_etag(value: &str) -> Option<(&str, &str)> {
    let value = trim_ows(value);
    let start = if value.starts_with("W/") { 2 } else { 0 };
    let bytes = value.as_bytes();
    if bytes.len() < start + 2 || bytes[start] != b'"' {
        return None;
    }
    for (offset, byte) in bytes.iter().enumerate().skip(start + 1) {
        match *byte {
            b'"' => return Some((&value[..=offset], &value[offset + 1..])),
            // etagc = %x21 / %x23-7E / obs-text
            0x21 | 0x23..=0x7e | 0x80..=0xff => {}
            _ => return None,
        }
    }
    None
}

fn trim_ows(value: &str) -> &str {
    value.trim_matches(|c| c == ' ' || c == '\t')
}

/// Parses the three date formats Go's `http.ParseTime` accepts.
fn parse_http_date(value: &str) -> Option<DateTime<Utc>> {
    const FORMATS: [&str; 3] = [
        // net/http.TimeFormat (RFC 1123, GMT)
        "%a, %d %b %Y %H:%M:%S GMT",
        // net/http.RFC850 (obsolete RFC 850, two-digit year)
        "%A, %d-%b-%y %H:%M:%S GMT",
        // net/http.ANSIC
        "%a %b %e %H:%M:%S %Y",
    ];
    for format in FORMATS {
        if let Ok(value) = NaiveDateTime::parse_from_str(value, format) {
            return Some(value.and_utc());
        }
    }
    None
}

/// Formats `Last-Modified` exactly like Go's `http.TimeFormat`.
fn format_http_date(value: DateTime<Utc>) -> String {
    value.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn truncate_to_second(value: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp(value.timestamp(), 0).unwrap_or(value)
}

fn header_str(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(&name).and_then(|value| value.to_str().ok())
}

/// A satisfiable byte range, in Go's `httpRange` shape (`start` + `length`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ByteRange {
    pub(crate) start: u64,
    pub(crate) length: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RangeError {
    /// Malformed `Range` header.
    Invalid,
    /// Well-formed but nothing overlaps the representation.
    NoOverlap,
}

/// Go's `parseRange`: first overlapping range list wins, unsatisfiable ranges
/// are dropped unless none remains (`errNoOverlap`).
pub(crate) fn parse_range(header: Option<&str>, size: u64) -> Result<Vec<ByteRange>, RangeError> {
    let Some(value) = header else {
        return Ok(Vec::new());
    };
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let Some(ranges) = value.strip_prefix("bytes=") else {
        return Err(RangeError::Invalid);
    };

    let mut parsed = Vec::new();
    let mut no_overlap = false;
    for part in ranges.split(',') {
        let part = trim_ows(part);
        if part.is_empty() {
            continue;
        }
        let Some((start, end)) = part.split_once('-') else {
            return Err(RangeError::Invalid);
        };
        let start = trim_ows(start);
        let end = trim_ows(end);
        if start.is_empty() {
            // `<suffix-length>`: last `end` bytes.
            if end.is_empty() || end.starts_with('-') {
                return Err(RangeError::Invalid);
            }
            let suffix = parse_range_int(end)?;
            let suffix = suffix.min(size);
            parsed.push(ByteRange {
                start: size - suffix,
                length: suffix,
            });
            continue;
        }

        let from = parse_range_int(start)?;
        if from >= size {
            no_overlap = true;
            continue;
        }
        if end.is_empty() {
            parsed.push(ByteRange {
                start: from,
                length: size - from,
            });
            continue;
        }
        let to = parse_range_int(end)?;
        if from > to {
            return Err(RangeError::Invalid);
        }
        let to = to.min(size - 1);
        parsed.push(ByteRange {
            start: from,
            length: to - from + 1,
        });
    }

    if no_overlap && parsed.is_empty() {
        return Err(RangeError::NoOverlap);
    }
    Ok(parsed)
}

fn parse_range_int(value: &str) -> Result<u64, RangeError> {
    value
        .parse::<i64>()
        .ok()
        .filter(|value| *value >= 0)
        .map(|value| value as u64)
        .ok_or(RangeError::Invalid)
}

/// `Content-Range` value for a single range (Go's `httpRange.contentRange`).
pub(crate) fn content_range(range: ByteRange, size: u64) -> String {
    let start = range.start as i64;
    let end = start + range.length as i64 - 1;
    format!("bytes {start}-{end}/{size}")
}

/// Builds the `multipart/byteranges` body exactly like Go's `mime/multipart`
/// writer (`CreatePart` + `Close`), so `Content-Length` matches as well.
pub(crate) fn multipart_body(
    ranges: &[ByteRange],
    data: &[u8],
    size: u64,
    content_type: &str,
    boundary: &str,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(multipart_len(ranges, size, content_type, boundary) as usize);
    for (index, range) in ranges.iter().enumerate() {
        body.extend_from_slice(&multipart_part_framing(
            boundary,
            index,
            *range,
            size,
            content_type,
        ));
        let start = usize::try_from(range.start)
            .unwrap_or(usize::MAX)
            .min(data.len());
        let end = usize::try_from(range.start.saturating_add(range.length))
            .unwrap_or(usize::MAX)
            .min(data.len());
        body.extend_from_slice(&data[start..end.max(start)]);
    }
    body.extend_from_slice(&multipart_trailer(boundary));
    body
}

/// Exactly the bytes `multipart_len` + [`multipart_body`] consume for the
/// per-range framing (everything except the range payloads).
fn multipart_part_framing(
    boundary: &str,
    index: usize,
    range: ByteRange,
    size: u64,
    content_type: &str,
) -> Vec<u8> {
    let mut framing = Vec::new();
    if index > 0 {
        framing.extend_from_slice(b"\r\n");
    }
    framing.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    framing
        .extend_from_slice(format!("Content-Range: {}\r\n", content_range(range, size)).as_bytes());
    framing.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
    framing.extend_from_slice(b"\r\n");
    framing
}

fn multipart_trailer(boundary: &str) -> Vec<u8> {
    format!("\r\n--{boundary}--\r\n").into_bytes()
}

/// Size of the `multipart/byteranges` body without building it, so a `HEAD`
/// (or the `Content-Length` header) never buffers the payloads.
pub(crate) fn multipart_len(
    ranges: &[ByteRange],
    size: u64,
    content_type: &str,
    boundary: &str,
) -> u64 {
    let mut length = multipart_trailer(boundary).len() as u64;
    for (index, range) in ranges.iter().enumerate() {
        length += multipart_part_framing(boundary, index, *range, size, content_type).len() as u64;
        length += range.length;
    }
    length
}

/// Random 60-character hex boundary, matching the shape (and therefore the
/// `Content-Length` contribution) of Go's `mime/multipart` boundary.
pub(crate) fn multipart_boundary() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or_default();
    let mut state = nanos
        ^ (std::process::id() as u64).rotate_left(17)
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    if state == 0 {
        state = 0x2545_f491_4f6c_dd1d;
    }

    let mut boundary = String::with_capacity(60);
    for _ in 0..30 {
        // xorshift64
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        boundary.push_str(&format!("{:02x}", (state & 0xff) as u8));
    }
    boundary
}

/// Go's `http.Error` shape for a bad `Range` request: plain-text body, the
/// message and a newline, and no `Accept-Ranges`.
pub(crate) fn range_error(mut response: Response, is_head: bool, message: &str) -> Response {
    let body = format!("{message}\n");
    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    let headers = response.headers_mut();
    // Go's `serveError` drops these before delegating to `http.Error`.
    for name in [
        header::CACHE_CONTROL,
        header::CONTENT_ENCODING,
        header::ETAG,
        header::LAST_MODIFIED,
    ] {
        headers.remove(name);
    }
    set_header(headers, header::CONTENT_TYPE, "text/plain; charset=utf-8");
    headers.remove(header::CONTENT_LENGTH);
    set_header(headers, header::CONTENT_LENGTH, body.len().to_string());
    if is_head {
        response
    } else {
        *response.body_mut() = Body::from(body);
        response
    }
}

pub(crate) fn set_header(headers: &mut HeaderMap, name: HeaderName, value: impl AsRef<str>) {
    if let Ok(value) = HeaderValue::from_str(value.as_ref()) {
        headers.insert(name, value);
    }
}

fn file_field_contains(
    field: &ferrobase_schema::Field,
    record: &serde_json::Map<String, Value>,
    filename: &str,
) -> bool {
    match record.get(&field.name) {
        Some(Value::String(value)) => value == filename,
        Some(Value::Array(values)) => values.iter().any(|value| value.as_str() == Some(filename)),
        _ => false,
    }
}

/// Whether a view record's field value mentions `filename`.
///
/// Ferrobase materializes view fields from the SQLite view column types, so a
/// multi-value file column arrives as the raw JSON-array string rather than
/// the `[]string` Go's materialized `FileField` produces. Accept both shapes
/// (and the array shape for completeness).
fn record_value_contains(value: Option<&Value>, filename: &str) -> bool {
    match value {
        Some(Value::String(value)) => {
            value == filename
                || serde_json::from_str::<Vec<String>>(value)
                    .is_ok_and(|values| values.iter().any(|value| value == filename))
        }
        Some(Value::Array(values)) => values.iter().any(|value| value.as_str() == Some(filename)),
        _ => false,
    }
}

/// Base record + file field that back a view-collection file request.
struct ViewFileSource {
    /// Base collection's file field (options such as `protected`/`thumbs` are
    /// inherited by Go's view field clone, so they are authoritative here).
    field: ferrobase_schema::Field,
    /// Id of the collection that physically stores the file.
    collection_id: String,
    /// Id of the base record that stores the file.
    record_id: String,
}

/// Resolves which base record/file a view-collection download must serve.
///
/// Mirrors `apis/file.go:download`: `Record.FindFileFieldByFile` picks the
/// first view *file* field containing the filename, then
/// `FindRecordByViewFile` maps that field back to the source base record.
async fn view_file_source(
    app: &App,
    view: &ferrobase_schema::Collection,
    record: &serde_json::Map<String, Value>,
    filename: &str,
) -> Option<ViewFileSource> {
    let collections = app.collections();
    for field in &view.fields {
        if !record_value_contains(record.get(&field.name), filename) {
            continue;
        }
        let Some(source) =
            crate::view_query::resolve_view_file_field(view, &collections, &field.name)
        else {
            // Computed/aggregated columns have no source collection field, so
            // they can never be file fields in Go either.
            continue;
        };
        if source.field.field_type != FieldType::File {
            continue;
        }
        // From here Go has committed to this field: a missing/ambiguous base
        // record is a 404, not a fallback to the next field.
        let record_id = crate::view_query::find_view_file_record(app, &source, filename).await?;
        return Some(ViewFileSource {
            field: source.field,
            collection_id: source.collection.id,
            record_id,
        });
    }
    None
}

/// Returns the first decoded `?name=` query value, like Go's `URL.Query().Get`.
fn query_value(request: &Request, name: &str) -> Option<String> {
    let query = request.uri().query()?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// `tools/filesystem/filesystem.go:Serve` only honors `?download` when it is
/// non-empty and parses with `strconv.ParseBool`.
fn download_requested(request: &Request) -> bool {
    match query_value(request, "download") {
        Some(raw) if !raw.is_empty() => go_parse_bool(&raw).unwrap_or(false),
        _ => false,
    }
}

fn go_parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Resolves a `?token=` file JWT to the auth record it was minted for.
///
/// Mirrors Go's `App.FindAuthRecordByToken(token, core.TokenTypeFile)`: the
/// claims name the *auth* record (not the file's owning record), and the
/// signature uses that record's `tokenKey` plus its collection's
/// `fileToken.secret`.
async fn file_token_auth(app: &App, token: &str) -> Option<AuthContext> {
    let now = ferrobase_auth::now_unix();
    let unverified = ferrobase_auth::jwt::verify_unverified(token, now).ok()?;
    unverified.validate_record_claims().ok()?;

    let record_id = unverified.id.clone();
    let collection_id = unverified.collection_id.clone()?;
    let collection = app.collection(&collection_id)?;
    if !collection.is_auth() {
        return None;
    }
    let options = collection.options.as_auth().ok()?;
    // `row_to_record` redacts `tokenKey`, so read the column directly.
    let token_key = load_token_key(app, &collection, &record_id).await.ok()?;
    ferrobase_auth::file_token::verify_file_token(
        token,
        &token_key,
        &options.file_token.secret,
        now,
    )
    .ok()?;

    Some(AuthContext {
        record: AuthRecord {
            id: record_id,
            collection_id,
            collection_name: collection.name.clone(),
        },
        token: token.to_owned(),
    })
}

/// Reproduces Go's `CanAccessRecord(record, requestInfo, record.ViewRule)` for a
/// protected file download: superusers always pass, a `null` rule denies, an
/// empty rule allows everyone and anything else is compiled against the file
/// record with the file-token auth context.
async fn protected_file_authorized(
    app: &App,
    collection: &ferrobase_schema::Collection,
    record_id: &str,
    auth: Option<&AuthContext>,
    info: &RequestInfo,
    superuser_ip_ok: bool,
) -> bool {
    // Go resets a superuser file-token auth when its IP is not whitelisted.
    let auth = auth.filter(|context| !context.record.is_superuser() || superuser_ip_ok);

    if auth.is_some_and(|context| context.record.is_superuser()) {
        return true;
    }

    let Some(rule) = collection.view_rule.as_deref() else {
        return false;
    };
    if rule.is_empty() {
        return true;
    }

    record_satisfies_rule(app, collection, record_id, rule, auth, Some(info))
        .await
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use axum::http::Request as HttpRequest;
    use base64::Engine as _;
    use ferrobase_core::ChainEvent;
    use ferrobase_files::{SaveOptions, Storage, Upload, storage_root};
    use ferrobase_schema::{Collection, Field};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    /// 2024-05-06 07:08:09 UTC, the mtime pinned on every served file.
    const MODIFIED_SECS: i64 = 1_714_979_289;
    const MODIFIED_HTTP: &str = "Mon, 06 May 2024 07:08:09 GMT";
    const EARLIER_HTTP: &str = "Sun, 05 May 2024 07:08:09 GMT";
    const LATER_HTTP: &str = "Wed, 06 May 2026 07:08:09 GMT";
    const TEXT_BODY: &[u8] = b"hello go oracle range body 0123456789\n";
    const TEXT_RECORD: &str = "rec_txt_0000001";

    /// 8x8 red PNG (77 bytes), detectably `image/png`.
    const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAFElEQVR4nGO8IyfHgA0wYRUdtBIA4FYBKCgCg6AAAAAASUVORK5CYII=";

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TestServer {
        app: Arc<App>,
        router: axum::Router,
        data_dir: PathBuf,
    }

    fn temp_dir(label: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "ferrobase-api-files-{label}-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    async fn test_server(label: &str) -> TestServer {
        test_server_with(label, |_| {}).await
    }

    async fn test_server_with<F>(label: &str, setup: F) -> TestServer
    where
        F: FnOnce(&mut App),
    {
        let data_dir = temp_dir(label);
        let config = ferrobase_core::Config::new(&data_dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        setup(&mut app);
        let app = Arc::new(app);
        let router = crate::router::router(Arc::clone(&app));
        TestServer {
            app,
            router,
            data_dir,
        }
    }

    async fn create_collection(
        app: &App,
        name: &str,
        auth: bool,
        protected: bool,
        thumbs: &[&str],
    ) -> Arc<Collection> {
        let mut collection = if auth {
            Collection::new_auth(name)
        } else {
            Collection::new_base(name)
        };
        collection.add_field(Field::text("title"));
        let mut field = Field::file("doc", 0).with_option("maxSelect", json!(1));
        if protected {
            field = field.with_option("protected", json!(true));
        }
        if !thumbs.is_empty() {
            field = field.with_option("thumbs", json!(thumbs));
        }
        collection.add_field(field);
        collection.view_rule = Some(String::new());
        app.save_collection(&mut collection, None)
            .await
            .expect("save collection");
        app.collection(name).expect("persisted collection")
    }

    /// Updates an existing collection's `viewRule` and returns the persisted copy.
    async fn set_view_rule(
        app: &App,
        collection: &Collection,
        rule: Option<&str>,
    ) -> Arc<Collection> {
        let mut updated = collection.clone();
        updated.view_rule = rule.map(str::to_owned);
        app.save_collection(&mut updated, Some(collection))
            .await
            .expect("save collection");
        app.collection(&collection.name)
            .expect("persisted collection")
    }

    /// Creates a protected file fixture (collection + stored file + record).
    async fn protected_fixture(
        server: &TestServer,
        name: &str,
        auth: bool,
        view_rule: Option<&str>,
    ) -> (Arc<Collection>, String, String, String) {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let collection = create_collection(&server.app, name, auth, true, &[]).await;
        let collection = set_view_rule(&server.app, &collection, view_rule).await;
        let record_id = format!("rec_prot_{id:07}");
        let token_key = format!("tokey_prot_{id:038}");
        let filename = save_file(
            server,
            &collection,
            &record_id,
            "secret.txt",
            b"top secret\n",
        );
        seed_record(
            &server.app,
            &collection,
            &record_id,
            &filename,
            auth.then_some(token_key.as_str()),
        )
        .await;
        (collection, record_id, filename, token_key)
    }

    /// Stores `bytes` for `record_id` and pins the stored file's mtime.
    fn save_file(
        server: &TestServer,
        collection: &Collection,
        record_id: &str,
        name: &str,
        bytes: &[u8],
    ) -> String {
        let storage = Storage::local(&server.data_dir).expect("storage");
        let stored = storage
            .save(
                &collection.id,
                record_id,
                Upload::new(bytes.to_vec(), name),
                &SaveOptions::unlimited(),
            )
            .expect("save file");
        let path = storage_root(&server.data_dir)
            .join(&collection.id)
            .join(record_id)
            .join(&stored.name);
        set_modified(&path, MODIFIED_SECS);
        stored.name
    }

    fn set_modified(path: &Path, seconds: i64) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open stored file");
        let modified = std::time::UNIX_EPOCH + Duration::from_secs(seconds as u64);
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .expect("set mtime");
    }

    fn modified_time(seconds: i64) -> SystemTime {
        std::time::UNIX_EPOCH + Duration::from_secs(seconds as u64)
    }

    async fn seed_record(
        app: &App,
        collection: &Collection,
        record_id: &str,
        filename: &str,
        token_key: Option<&str>,
    ) {
        let table = quote_identifier(&collection.name);
        let (sql, values) = match token_key {
            Some(token_key) => (
                format!("INSERT INTO {table} (`id`, `tokenKey`, `doc`) VALUES (?1, ?2, ?3)"),
                vec![
                    SqlValue::Text(record_id.to_owned()),
                    SqlValue::Text(token_key.to_owned()),
                    SqlValue::Text(filename.to_owned()),
                ],
            ),
            None => (
                format!("INSERT INTO {table} (`id`, `doc`) VALUES (?1, ?2)"),
                vec![
                    SqlValue::Text(record_id.to_owned()),
                    SqlValue::Text(filename.to_owned()),
                ],
            ),
        };
        app.db()
            .with_write(move |conn| conn.execute(&sql, rusqlite::params_from_iter(values.iter())))
            .await
            .expect("seed record");
    }

    async fn send(
        server: &TestServer,
        method: Method,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> Response {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        server
            .router
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .expect("request")
    }

    async fn send_get(server: &TestServer, uri: &str) -> Response {
        send(server, Method::GET, uri, &[]).await
    }

    fn header(response: &Response, name: HeaderName) -> Option<&str> {
        response
            .headers()
            .get(&name)
            .and_then(|value| value.to_str().ok())
    }

    async fn read_body(response: Response) -> Vec<u8> {
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    async fn body_json(response: Response) -> Value {
        serde_json::from_slice(&read_body(response).await).expect("json body")
    }

    /// Asserts Go's 404 envelope and returns it.
    async fn assert_not_found(response: Response, message: &str) {
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(response).await,
            json!({ "status": 404, "message": message, "data": {} })
        );
    }

    async fn text_fixture(server: &TestServer, name: &str) -> (Arc<Collection>, String) {
        let collection = create_collection(&server.app, name, false, false, &[]).await;
        let record_id = TEXT_RECORD;
        let filename = save_file(server, &collection, record_id, "notes.txt", TEXT_BODY);
        seed_record(&server.app, &collection, record_id, &filename, None).await;
        (collection, filename)
    }

    /// Creates a view collection over `query` and returns the persisted copy.
    async fn create_view(
        app: &App,
        name: &str,
        query: &str,
        view_rule: Option<&str>,
    ) -> Arc<Collection> {
        let mut view = Collection::new_view(name);
        view.view_options_mut().expect("view options").view_query = query.to_owned();
        view.view_rule = view_rule.map(str::to_owned);
        app.save_collection(&mut view, None)
            .await
            .expect("save view");
        app.collection(name).expect("persisted view")
    }

    /// Asserts a view-collection file response is identical (status, served
    /// headers and bytes) to the base-collection response.
    async fn assert_view_matches_base(
        server: &TestServer,
        method: Method,
        view_uri: &str,
        base_uri: &str,
        request_headers: &[(&str, &str)],
    ) {
        let view = send(server, method.clone(), view_uri, request_headers).await;
        let base = send(server, method, base_uri, request_headers).await;
        assert_eq!(view.status(), base.status(), "status for {view_uri}");
        for name in [
            "content-type",
            "content-disposition",
            "cache-control",
            "last-modified",
            "accept-ranges",
            "content-length",
            "content-range",
            "etag",
            "content-security-policy",
            "x-frame-options",
        ] {
            let header_name = HeaderName::from_static(name);
            assert_eq!(
                header(&view, header_name.clone()),
                header(&base, header_name),
                "{name} for {view_uri}"
            );
        }
        assert_eq!(
            read_body(view).await,
            read_body(base).await,
            "body for {view_uri}"
        );
    }

    fn png_bytes() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(PNG_BASE64)
            .unwrap()
    }

    #[tokio::test]
    async fn get_serves_go_headers_and_no_etag() {
        let server = test_server("get").await;
        let (collection, filename) = text_fixture(&server, "docs_get").await;
        let uri = format!("/api/files/{}/{TEXT_RECORD}/{filename}", collection.name);

        let response = send_get(&server, &uri).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header(&response, header::CONTENT_TYPE),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            header(&response, header::CONTENT_DISPOSITION),
            Some(format!("attachment; filename=\"{filename}\"").as_str())
        );
        assert_eq!(
            header(&response, header::CACHE_CONTROL),
            Some(mime::SERVED_CACHE_CONTROL)
        );
        assert_eq!(
            header(
                &response,
                HeaderName::from_static("content-security-policy")
            ),
            Some(mime::SERVED_CONTENT_SECURITY_POLICY)
        );
        assert_eq!(header(&response, header::ACCEPT_RANGES), Some("bytes"));
        assert_eq!(
            header(&response, header::CONTENT_LENGTH),
            Some(TEXT_BODY.len().to_string().as_str())
        );
        assert_eq!(
            header(&response, header::LAST_MODIFIED),
            Some(MODIFIED_HTTP)
        );
        // PocketBase's http.ServeContent never sets an ETag for stored files.
        assert_eq!(header(&response, header::ETAG), None);
        assert_eq!(header(&response, header::CONTENT_RANGE), None);
        assert!(header(&response, HeaderName::from_static("x-frame-options")).is_none());
        assert_eq!(read_body(response).await, TEXT_BODY);
    }

    // ------------------------------------------------------------------
    // on_file_download / on_file_token hook wiring
    // ------------------------------------------------------------------

    type SeenFileEvents =
        Arc<Mutex<Vec<(FileRef, Option<String>, Option<String>, Option<String>)>>>;

    fn record_file_event(event: &FileEvent, seen: &SeenFileEvents) {
        seen.lock().unwrap().push((
            event.file.clone(),
            event.record.as_ref().map(|record| record.id().to_owned()),
            event.token.clone(),
            event.served_name.clone(),
        ));
    }

    async fn token_auth_fixture(
        server: &TestServer,
        name: &str,
    ) -> (Arc<Collection>, String, String) {
        let collection = create_collection(&server.app, name, true, false, &[]).await;
        let record_id = "rec_token_hook01";
        let token_key = "tokey_token_hook_000000000000000000000000001";
        seed_record(&server.app, &collection, record_id, "", Some(token_key)).await;

        let auth_options = collection.options.as_auth().expect("auth options");
        let auth_token = ferrobase_auth::jwt::sign_record_token(
            ferrobase_auth::jwt::auth_claims(record_id, &collection.id),
            token_key,
            &auth_options.auth_token.secret,
            Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();
        (collection, record_id.to_owned(), auth_token)
    }

    #[tokio::test]
    async fn download_hook_fires_once_with_the_resolved_file() {
        let seen: SeenFileEvents = Arc::new(Mutex::new(Vec::new()));
        let seen_hook = Arc::clone(&seen);
        let server = test_server_with("download-hook", move |app| {
            app.hooks_mut().on_file_download.bind(move |event| {
                record_file_event(event, &seen_hook);
                Box::pin(async move { event.next().await })
            });
        })
        .await;

        let (collection, filename) = text_fixture(&server, "docs_hook_download").await;
        let uri = format!("/api/files/{}/{TEXT_RECORD}/{filename}", collection.name);

        let response = send_get(&server, &uri).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_body(response).await, TEXT_BODY);

        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1, "one trigger per served request");
        let (file, record_id, token, served_name) = &events[0];
        assert_eq!(file.collection_id, collection.id);
        assert_eq!(file.collection_name, collection.name);
        assert_eq!(file.record_id, TEXT_RECORD);
        assert_eq!(file.field, "doc");
        assert_eq!(file.filename, filename);
        assert_eq!(served_name.as_deref(), Some(filename.as_str()));
        assert_eq!(record_id.as_deref(), Some(TEXT_RECORD));
        assert_eq!(token, &None);
    }

    #[tokio::test]
    async fn download_hook_preserves_head_and_range_shapes() {
        let calls = Arc::new(AtomicU64::new(0));
        let calls_hook = Arc::clone(&calls);
        let server = test_server_with("download-hook-shapes", move |app| {
            app.hooks_mut().on_file_download.bind(move |event| {
                let calls = Arc::clone(&calls_hook);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    event.next().await
                })
            });
        })
        .await;

        let (collection, filename) = text_fixture(&server, "docs_hook_shapes").await;
        let uri = format!("/api/files/{}/{TEXT_RECORD}/{filename}", collection.name);

        // HEAD still carries the metadata and no body.
        let head = send(&server, Method::HEAD, &uri, &[]).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            header(&head, header::CONTENT_LENGTH),
            Some(TEXT_BODY.len().to_string().as_str())
        );
        assert!(read_body(head).await.is_empty());

        // A byte range still answers Go's 206 shape.
        let ranged = send(&server, Method::GET, &uri, &[("range", "bytes=0-4")]).await;
        assert_eq!(ranged.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header(&ranged, header::CONTENT_RANGE),
            Some(format!("bytes 0-4/{}", TEXT_BODY.len()).as_str())
        );
        assert_eq!(read_body(ranged).await, b"hello");

        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn download_hook_error_maps_to_the_pb_400_envelope() {
        let server = test_server_with("download-hook-abort", |app| {
            app.hooks_mut().on_file_download.bind(|_| {
                Box::pin(async { Err(ferrobase_core::hooks::hook_error("download blocked")) })
            });
        })
        .await;

        let (collection, filename) = text_fixture(&server, "docs_hook_abort").await;
        let uri = format!("/api/files/{}/{TEXT_RECORD}/{filename}", collection.name);

        let response = send_get(&server, &uri).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await,
            json!({
                "status": 400,
                "message": "Something went wrong while processing your request.",
                "data": {}
            })
        );
    }

    #[tokio::test]
    async fn token_hook_fires_once_with_the_record_and_signed_token() {
        let seen: SeenFileEvents = Arc::new(Mutex::new(Vec::new()));
        let seen_hook = Arc::clone(&seen);
        let server = test_server_with("token-hook", move |app| {
            app.hooks_mut().on_file_token.bind(move |event| {
                record_file_event(event, &seen_hook);
                Box::pin(async move { event.next().await })
            });
        })
        .await;

        let (collection, record_id, auth_token) =
            token_auth_fixture(&server, "docs_hook_token").await;
        let authorization = format!("Bearer {auth_token}");
        let response = send(
            &server,
            Method::POST,
            "/api/files/token",
            &[("authorization", authorization.as_str())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let minted = body["token"].as_str().expect("token string").to_owned();

        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1, "one trigger per token request");
        let (file, seen_record, seen_token, served_name) = &events[0];
        assert_eq!(file.collection_id, collection.id);
        assert_eq!(file.collection_name, collection.name);
        assert_eq!(file.record_id, record_id);
        assert!(file.field.is_empty());
        assert!(file.filename.is_empty());
        assert!(served_name.is_none(), "a token event serves no file");
        assert_eq!(seen_record.as_deref(), Some(record_id.as_str()));
        assert_eq!(seen_token.as_deref(), Some(minted.as_str()));
    }

    #[tokio::test]
    async fn token_hook_can_replace_the_response_token() {
        let server = test_server_with("token-hook-overwrite", |app| {
            app.hooks_mut().on_file_token.bind(|event| {
                event.token = Some("hooked-token".to_owned());
                Box::pin(async move { event.next().await })
            });
        })
        .await;

        let (_collection, _record_id, auth_token) =
            token_auth_fixture(&server, "docs_hook_token_replace").await;
        let authorization = format!("Bearer {auth_token}");
        let response = send(
            &server,
            Method::POST,
            "/api/files/token",
            &[("authorization", authorization.as_str())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["token"], "hooked-token");
    }

    #[tokio::test]
    async fn token_hook_error_maps_to_the_pb_400_envelope() {
        let server = test_server_with("token-hook-abort", |app| {
            app.hooks_mut().on_file_token.bind(|_| {
                Box::pin(async { Err(ferrobase_core::hooks::hook_error("token blocked")) })
            });
        })
        .await;

        let (_collection, _record_id, auth_token) =
            token_auth_fixture(&server, "docs_hook_token_abort").await;
        let authorization = format!("Bearer {auth_token}");
        let response = send(
            &server,
            Method::POST,
            "/api/files/token",
            &[("authorization", authorization.as_str())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await,
            json!({
                "status": 400,
                "message": "Something went wrong while processing your request.",
                "data": {}
            })
        );
    }

    #[tokio::test]
    async fn download_query_uses_go_bool_parsing() {
        let server = test_server("download").await;
        let (collection, filename) = text_fixture(&server, "docs_download").await;
        let base = format!("/api/files/{}/{TEXT_RECORD}/{filename}", collection.name);

        // A non-empty, parseable `download` forces attachment; `0`/`false`
        // keep the content-type-based disposition; a bare `download` is empty
        // and therefore ignored (strconv.ParseBool is only called when non-empty).
        let inline_disposition = format!("attachment; filename=\"{filename}\"");
        for query in [
            "?download=0",
            "?download=false",
            "?download",
            "?download=bogus",
        ] {
            let response = send_get(&server, &format!("{base}{query}")).await;
            assert_eq!(response.status(), StatusCode::OK, "{query}");
            assert_eq!(
                header(&response, header::CONTENT_DISPOSITION),
                Some(inline_disposition.as_str()),
                "{query}"
            );
        }
        // Text files are always attachments, so use an inline-servable image
        // to verify `download=true` flips the disposition.
        let image_collection =
            create_collection(&server.app, "imgs_download", false, false, &[]).await;
        let png = base64::engine::general_purpose::STANDARD
            .decode(PNG_BASE64)
            .unwrap();
        let image = save_file(
            &server,
            &image_collection,
            "rec_img_0000001",
            "image.png",
            &png,
        );
        seed_record(
            &server.app,
            &image_collection,
            "rec_img_0000001",
            &image,
            None,
        )
        .await;
        let image_uri = format!(
            "/api/files/{}/rec_img_0000001/{image}",
            image_collection.name
        );
        let inline = send_get(&server, &image_uri).await;
        assert_eq!(
            header(&inline, header::CONTENT_DISPOSITION),
            Some(format!("inline; filename=\"{image}\"").as_str())
        );
        let forced = send_get(&server, &format!("{image_uri}?download=true")).await;
        assert_eq!(
            header(&forced, header::CONTENT_DISPOSITION),
            Some(format!("attachment; filename=\"{image}\"").as_str())
        );
        let ignored = send_get(&server, &format!("{image_uri}?download=no")).await;
        assert_eq!(
            header(&ignored, header::CONTENT_DISPOSITION),
            Some(format!("inline; filename=\"{image}\"").as_str())
        );
    }

    /// MIME fixtures through the real storage + serve path.
    ///
    /// PocketBase stores `mimetype.Detect(bytes).String()` in `.attrs` and
    /// serves that string verbatim (plus the manual-extension override); the
    /// disposition follows `inlineServeContentTypes`. These assertions pin the
    /// stored content type, the served `Content-Type` and the
    /// `Content-Disposition` for the reference formats.
    #[tokio::test]
    async fn served_headers_use_pocketbase_mime_detection() {
        const DOCX: &str =
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

        fn zip_entry(name: &str) -> Vec<u8> {
            let name = name.as_bytes();
            let mut entry = Vec::new();
            entry.extend_from_slice(b"PK\x03\x04");
            let mut header = [0u8; 22];
            header[4] = 8; // compression method at the absolute offset 8
            header[10] = 1; // non-zero CRC (not a Zipflinger entry)
            entry.extend_from_slice(&header);
            entry.extend_from_slice(&u16::try_from(name.len()).unwrap().to_le_bytes());
            entry.extend_from_slice(&0u16.to_le_bytes());
            entry.extend_from_slice(name);
            entry
        }

        let server = test_server("mime").await;
        let collection = create_collection(&server.app, "mime_fixture", false, false, &[]).await;
        let png = base64::engine::general_purpose::STANDARD
            .decode(PNG_BASE64)
            .unwrap();

        let mut docx = zip_entry("[Content_Types].xml");
        docx.extend_from_slice(&zip_entry("word/document.xml"));

        let cases: Vec<(&str, Vec<u8>, &str, &str)> = vec![
            ("image.png", png, "image/png", "inline"),
            (
                "doc.pdf",
                b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n".to_vec(),
                "application/pdf",
                "inline",
            ),
            (
                "archive.zip",
                zip_entry("hello.txt"),
                "application/zip",
                "attachment",
            ),
            ("report.docx", docx, DOCX, "attachment"),
            (
                "notes.txt",
                b"hello world\n".to_vec(),
                "text/plain; charset=utf-8",
                "attachment",
            ),
            (
                "data.json",
                br#"{"a":1}"#.to_vec(),
                "application/json",
                "attachment",
            ),
            (
                "blob.bin",
                vec![0x00, 0x01, 0x02, 0xFF],
                "application/octet-stream",
                "attachment",
            ),
        ];

        let storage = Storage::local(&server.data_dir).expect("storage");
        for (index, (name, bytes, expected_type, disposition)) in cases.into_iter().enumerate() {
            let record_id = format!("rec_mime_{index:07}");
            let filename = save_file(&server, &collection, &record_id, name, &bytes);
            seed_record(&server.app, &collection, &record_id, &filename, None).await;

            // The `.attrs` sidecar is what PocketBase-written directories keep.
            let attributes = storage
                .attributes(&collection.id, &record_id, &filename)
                .expect("stored attributes");
            assert_eq!(attributes.content_type, expected_type, "attrs for {name}");

            let response = send_get(
                &server,
                &format!("/api/files/{}/{record_id}/{filename}", collection.name),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{name}");
            assert_eq!(
                header(&response, header::CONTENT_TYPE),
                Some(expected_type),
                "content-type for {name}"
            );
            assert_eq!(
                header(&response, header::CONTENT_DISPOSITION),
                Some(format!("{disposition}; filename=\"{filename}\"").as_str()),
                "content-disposition for {name}"
            );
            assert_eq!(read_body(response).await, bytes, "body for {name}");
        }
    }

    #[tokio::test]
    async fn if_modified_since_and_if_none_match_conditionals() {
        let server = test_server("conditional").await;
        let (collection, filename) = text_fixture(&server, "docs_conditional").await;
        let uri = format!("/api/files/{}/{TEXT_RECORD}/{filename}", collection.name);

        // Matching / future If-Modified-Since -> bodyless 304 keeping the
        // cache-relevant headers and dropping Content-Type/Content-Length.
        for date in [MODIFIED_HTTP, LATER_HTTP] {
            let response = send(&server, Method::GET, &uri, &[("if-modified-since", date)]).await;
            assert_eq!(response.status(), StatusCode::NOT_MODIFIED, "{date}");
            assert_eq!(
                header(&response, header::LAST_MODIFIED),
                Some(MODIFIED_HTTP)
            );
            assert_eq!(
                header(&response, header::CACHE_CONTROL),
                Some(mime::SERVED_CACHE_CONTROL)
            );
            assert_eq!(
                header(&response, header::CONTENT_DISPOSITION),
                Some(format!("attachment; filename=\"{filename}\"").as_str())
            );
            assert_eq!(header(&response, header::CONTENT_TYPE), None);
            assert_eq!(header(&response, header::CONTENT_LENGTH), None);
            assert_eq!(header(&response, header::ACCEPT_RANGES), None);
            assert_eq!(header(&response, header::ETAG), None);
            assert!(read_body(response).await.is_empty());
        }

        // Older If-Modified-Since -> full 200.
        let response = send(
            &server,
            Method::GET,
            &uri,
            &[("if-modified-since", EARLIER_HTTP)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        // If-None-Match: * always matches a representation.
        let response = send(&server, Method::GET, &uri, &[("if-none-match", "*")]).await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            header(&response, header::LAST_MODIFIED),
            Some(MODIFIED_HTTP)
        );
        assert_eq!(header(&response, header::CONTENT_TYPE), None);

        // A specific tag can never match (no ETag exists) and, per RFC 7232,
        // suppresses If-Modified-Since entirely.
        for tag in ["\"abc\"", "W/\"abc\""] {
            let response = send(
                &server,
                Method::GET,
                &uri,
                &[("if-none-match", tag), ("if-modified-since", MODIFIED_HTTP)],
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{tag}");
        }

        // An empty If-None-Match value is treated as absent, so
        // If-Modified-Since still applies.
        let response = send(
            &server,
            Method::GET,
            &uri,
            &[("if-none-match", ""), ("if-modified-since", MODIFIED_HTTP)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        // Go's http.ServeContent also accepts RFC 850 and ANSI C dates.
        for date in ["Monday, 06-May-24 07:08:09 GMT", "Mon May  6 07:08:09 2024"] {
            let response = send(&server, Method::GET, &uri, &[("if-modified-since", date)]).await;
            assert_eq!(response.status(), StatusCode::NOT_MODIFIED, "{date}");
        }
    }

    #[tokio::test]
    async fn range_requests_match_go_semantics() {
        let server = test_server("range").await;
        let (collection, filename) = text_fixture(&server, "docs_range").await;
        let uri = format!("/api/files/{}/{TEXT_RECORD}/{filename}", collection.name);
        let total = TEXT_BODY.len();

        // bytes=0-4
        let response = send(&server, Method::GET, &uri, &[("range", "bytes=0-4")]).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header(&response, header::CONTENT_RANGE),
            Some(format!("bytes 0-4/{total}").as_str())
        );
        assert_eq!(header(&response, header::CONTENT_LENGTH), Some("5"));
        assert_eq!(header(&response, header::ACCEPT_RANGES), Some("bytes"));
        assert_eq!(read_body(response).await, b"hello");

        // suffix range bytes=-5
        let response = send(&server, Method::GET, &uri, &[("range", "bytes=-5")]).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header(&response, header::CONTENT_RANGE),
            Some(format!("bytes {}-{}/{total}", total - 5, total - 1).as_str())
        );
        assert_eq!(read_body(response).await, &TEXT_BODY[total - 5..]);

        // open-ended range bytes=33-
        let response = send(&server, Method::GET, &uri, &[("range", "bytes=33-")]).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header(&response, header::CONTENT_RANGE),
            Some(format!("bytes 33-{}/{total}", total - 1).as_str())
        );

        // unsatisfiable -> 416 with Go's plain-text error body
        let response = send(
            &server,
            Method::GET,
            &uri,
            &[("range", format!("bytes={total}-{}", total + 10).as_str())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            header(&response, header::CONTENT_RANGE),
            Some(format!("bytes */{total}").as_str())
        );
        assert_eq!(
            header(&response, header::CONTENT_TYPE),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(header(&response, header::ACCEPT_RANGES), None);
        assert_eq!(header(&response, header::CACHE_CONTROL), None);
        assert_eq!(header(&response, header::LAST_MODIFIED), None);
        assert_eq!(
            read_body(response).await,
            b"invalid range: failed to overlap\n"
        );

        // malformed unit/value -> 416 without Content-Range
        let response = send(&server, Method::GET, &uri, &[("range", "items=0-1")]).await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(header(&response, header::CONTENT_RANGE), None);
        assert_eq!(read_body(response).await, b"invalid range\n");

        // multiple ranges -> multipart/byteranges with Go's exact framing
        let response = send(&server, Method::GET, &uri, &[("range", "bytes=0-1,3-4")]).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let content_type = header(&response, header::CONTENT_TYPE)
            .expect("multipart content type")
            .to_owned();
        let boundary = content_type
            .strip_prefix("multipart/byteranges; boundary=")
            .expect("boundary");
        assert_eq!(boundary.len(), 60);
        let content_length: usize = header(&response, header::CONTENT_LENGTH)
            .unwrap()
            .parse()
            .unwrap();
        let body = read_body(response).await;
        assert_eq!(body.len(), content_length);
        assert!(body.starts_with(format!("--{boundary}\r\n").as_bytes()));
        assert!(body.ends_with(format!("\r\n--{boundary}--\r\n").as_bytes()));
        assert!(body.windows(4).any(|window| window == b"he\r\n"));
        assert!(body.windows(4).any(|window| window == b"lo\r\n"));
        assert_eq!(
            header(&send_get(&server, &uri).await, header::CONTENT_TYPE),
            Some("text/plain; charset=utf-8")
        );

        // If-Range with the matching date applies the range...
        let response = send(
            &server,
            Method::GET,
            &uri,
            &[("range", "bytes=0-4"), ("if-range", MODIFIED_HTTP)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        // An empty If-Range is treated as absent, so the range still applies.
        let response = send(
            &server,
            Method::GET,
            &uri,
            &[("range", "bytes=0-4"), ("if-range", "")],
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        // ...a mismatching date or any ETag form ignores it and serves 200.
        for value in [EARLIER_HTTP, "\"abc\"", "W/\"abc\""] {
            let response = send(
                &server,
                Method::GET,
                &uri,
                &[("range", "bytes=0-4"), ("if-range", value)],
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{value}");
            assert_eq!(read_body(response).await, TEXT_BODY);
        }

        // If-Match without a current ETag -> 412; If-Match: * proceeds.
        let response = send(&server, Method::GET, &uri, &[("if-match", "\"abc\"")]).await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(header(&response, header::CONTENT_LENGTH), Some("0"));
        assert!(read_body(response).await.is_empty());
        let response = send(&server, Method::GET, &uri, &[("if-match", "*")]).await;
        assert_eq!(response.status(), StatusCode::OK);
        let response = send(
            &server,
            Method::GET,
            &uri,
            &[("if-unmodified-since", EARLIER_HTTP)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        let response = send(
            &server,
            Method::GET,
            &uri,
            &[("if-unmodified-since", LATER_HTTP)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn head_keeps_metadata_without_body() {
        let server = test_server("head").await;
        let (collection, filename) = text_fixture(&server, "docs_head").await;
        let uri = format!("/api/files/{}/{TEXT_RECORD}/{filename}", collection.name);

        let response = send(&server, Method::HEAD, &uri, &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header(&response, header::CONTENT_LENGTH),
            Some(TEXT_BODY.len().to_string().as_str())
        );
        assert_eq!(header(&response, header::ACCEPT_RANGES), Some("bytes"));
        assert_eq!(
            header(&response, header::LAST_MODIFIED),
            Some(MODIFIED_HTTP)
        );
        assert!(read_body(response).await.is_empty());

        let response = send(&server, Method::HEAD, &uri, &[("range", "bytes=0-4")]).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(header(&response, header::CONTENT_LENGTH), Some("5"));
        assert_eq!(
            header(&response, header::CONTENT_RANGE),
            Some(format!("bytes 0-4/{}", TEXT_BODY.len()).as_str())
        );
        assert!(read_body(response).await.is_empty());

        let response = send(
            &server,
            Method::HEAD,
            &uri,
            &[("if-modified-since", MODIFIED_HTTP)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert!(read_body(response).await.is_empty());
    }

    #[tokio::test]
    async fn protected_files_check_auth_before_validators() {
        let server = test_server("protected").await;
        let (collection, record_id, filename, token_key) = protected_fixture(
            &server,
            "docs_protected",
            true,
            Some("@request.auth.id != \"\""),
        )
        .await;
        let uri = format!("/api/files/{}/{record_id}/{filename}", collection.name);

        // Unauthorized requests are rejected before storage/validators are
        // touched: no Last-Modified/Accept-Ranges/Cache-Control leak and no
        // 304 for a conditional request.
        for headers in [
            vec![],
            vec![("if-modified-since", MODIFIED_HTTP)],
            vec![("if-none-match", "*")],
        ] {
            let response = send(&server, Method::GET, &uri, &headers).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(header(&response, header::LAST_MODIFIED), None);
            assert_eq!(header(&response, header::ACCEPT_RANGES), None);
            assert_eq!(header(&response, header::CACHE_CONTROL), None);
            assert_eq!(header(&response, header::ETAG), None);
            assert_eq!(header(&response, header::CONTENT_DISPOSITION), None);
            // PocketBase only deletes X-Frame-Options once a file is served;
            // early rejections keep the global middleware value.
            assert_eq!(
                header(&response, HeaderName::from_static("x-frame-options")),
                Some("SAMEORIGIN")
            );
        }
        let response = send_get(&server, &format!("{uri}?token=not-a-token")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let options = collection.options.as_auth().expect("auth options");
        let token = ferrobase_auth::file_token::sign_file_token(
            &record_id,
            &collection.id,
            &token_key,
            &options.file_token.secret,
            Duration::from_secs(180),
            ferrobase_auth::now_unix(),
        )
        .unwrap();
        let authorized_uri = format!("{uri}?token={token}");
        let response = send_get(&server, &authorized_uri).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_body(response).await, b"top secret\n");

        let response = send(
            &server,
            Method::GET,
            &authorized_uri,
            &[("if-modified-since", MODIFIED_HTTP)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            header(&response, header::LAST_MODIFIED),
            Some(MODIFIED_HTTP)
        );
    }

    #[tokio::test]
    async fn anonymous_view_rule_grants_protected_file() {
        let server = test_server("public-protected").await;
        let (collection, record_id, filename, _) =
            protected_fixture(&server, "docs_public_prot", false, Some("")).await;
        let uri = format!("/api/files/{}/{record_id}/{filename}", collection.name);

        // Go evaluates the record's `viewRule` before requiring a token: an
        // empty (public) rule serves the protected file to guests.
        let response = send_get(&server, &uri).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header(&response, header::CONTENT_DISPOSITION),
            Some(format!("attachment; filename=\"{filename}\"").as_str())
        );
        assert_eq!(read_body(response).await, b"top secret\n");
    }

    #[tokio::test]
    async fn non_matching_view_rule_hides_protected_file() {
        let server = test_server("denied-protected").await;
        let (collection, record_id, filename, _) =
            protected_fixture(&server, "docs_denied_prot", false, Some("title = 'other'")).await;
        let uri = format!("/api/files/{}/{record_id}/{filename}", collection.name);

        // A rule that doesn't match the record and an invalid token both fall
        // back to Go's generic 404 envelope (never a 403).
        assert_not_found(
            send_get(&server, &uri).await,
            "The requested resource wasn't found.",
        )
        .await;
        assert_not_found(
            send_get(&server, &format!("{uri}?token=not-a-token")).await,
            "The requested resource wasn't found.",
        )
        .await;

        // A nil `viewRule` is superusers-only in Go.
        let (collection, record_id, filename, _) =
            protected_fixture(&server, "docs_nilrule_prot", false, None).await;
        let uri = format!("/api/files/{}/{record_id}/{filename}", collection.name);
        assert_not_found(
            send_get(&server, &uri).await,
            "The requested resource wasn't found.",
        )
        .await;
    }

    #[tokio::test]
    async fn protected_file_view_rule_sees_request_info() {
        let server = test_server("protected-request-info").await;
        let rule = "@request.context = 'protectedFile' && @request.method = 'GET' \
                    && @request.headers.x_token = 'let-me-in' && @request.query.allow = '1'";
        let (collection, record_id, filename, _) =
            protected_fixture(&server, "docs_reqinfo_prot", false, Some(rule)).await;
        let base = format!("/api/files/{}/{record_id}/{filename}", collection.name);
        let uri = format!("{base}?allow=1");

        // The rule is evaluated with the real request headers/query/method and
        // Go's `protectedFile` context.
        let response = send(&server, Method::GET, &uri, &[("x-token", "let-me-in")]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_body(response).await, b"top secret\n");

        // Missing header or query value flips the rule to false.
        assert_not_found(
            send_get(&server, &uri).await,
            "The requested resource wasn't found.",
        )
        .await;
        assert_not_found(
            send(&server, Method::GET, &base, &[("x-token", "let-me-in")]).await,
            "The requested resource wasn't found.",
        )
        .await;
    }

    #[tokio::test]
    async fn file_token_authenticates_the_viewer_not_the_target_record() {
        let server = test_server("token-cross-record").await;
        let (owner_collection, owner_record, owner_file, token_key) = protected_fixture(
            &server,
            "docs_token_owner",
            true,
            Some("@request.auth.id != ''"),
        )
        .await;
        let (target_collection, target_record, target_file, _) = protected_fixture(
            &server,
            "docs_token_target",
            false,
            Some("@request.auth.id != ''"),
        )
        .await;

        let file_token_secret = owner_collection
            .options
            .as_auth()
            .expect("auth options")
            .file_token
            .secret
            .clone();
        let token = ferrobase_auth::file_token::sign_file_token(
            &owner_record,
            &owner_collection.id,
            &token_key,
            &file_token_secret,
            Duration::from_secs(180),
            ferrobase_auth::now_unix(),
        )
        .unwrap();

        // Go uses the token's record as `requestInfo.Auth`; it never compares
        // the token's record/collection with the URL. The same token therefore
        // opens the owner's protected file and a base collection's protected
        // file whose `viewRule` the owner satisfies.
        for (collection, record, filename) in [
            (&owner_collection, &owner_record, &owner_file),
            (&target_collection, &target_record, &target_file),
        ] {
            let uri = format!(
                "/api/files/{}/{record}/{filename}?token={token}",
                collection.name
            );
            let response = send_get(&server, &uri).await;
            assert_eq!(response.status(), StatusCode::OK, "{}", collection.name);
            assert_eq!(read_body(response).await, b"top secret\n");
        }

        // The token only authenticates the viewer: a record whose rule the
        // viewer doesn't satisfy is still hidden.
        let (denied_collection, denied_record, denied_file, _) = protected_fixture(
            &server,
            "docs_token_denied",
            false,
            Some("@request.auth.id = 'someone-else'"),
        )
        .await;
        let uri = format!(
            "/api/files/{}/{denied_record}/{denied_file}?token={token}",
            denied_collection.name
        );
        assert_not_found(
            send_get(&server, &uri).await,
            "The requested resource wasn't found.",
        )
        .await;
    }

    #[tokio::test]
    async fn token_endpoint_issues_file_tokens_for_any_auth_record() {
        let server = test_server("token-endpoint").await;
        let collection = create_collection(&server.app, "docs_token_users", true, false, &[]).await;
        let record_id = "rec_token_user01";
        let token_key = "tokey_token_user_000000000000000000000000001";
        seed_record(&server.app, &collection, record_id, "", Some(token_key)).await;

        let auth_options = collection.options.as_auth().expect("auth options");
        let auth_token = ferrobase_auth::jwt::sign_record_token(
            ferrobase_auth::jwt::auth_claims(record_id, &collection.id),
            token_key,
            &auth_options.auth_token.secret,
            Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();

        // `POST /api/files/token` only requires *an auth record*, not a
        // superuser and not a specific collection.
        let authorization = format!("Bearer {auth_token}");
        let response = send(
            &server,
            Method::POST,
            "/api/files/token",
            &[("authorization", authorization.as_str())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(
            body.as_object()
                .expect("object body")
                .keys()
                .collect::<Vec<_>>(),
            vec!["token"],
            "the response never exposes the record"
        );

        let file_token = body["token"].as_str().expect("token string");
        let claims = ferrobase_auth::file_token::verify_file_token(
            file_token,
            token_key,
            &auth_options.file_token.secret,
            ferrobase_auth::now_unix() + 1,
        )
        .unwrap();
        assert_eq!(claims.id, record_id);
        assert_eq!(
            claims.collection_id.as_deref(),
            Some(collection.id.as_str())
        );
        assert_eq!(
            claims.token_type(),
            Ok(ferrobase_auth::jwt::TokenType::File)
        );

        // Guests cannot mint a file token.
        assert_eq!(
            send(&server, Method::POST, "/api/files/token", &[])
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn missing_file_resources_use_go_404_messages() {
        let server = test_server("missing").await;
        let (collection, record_id, filename, _) =
            protected_fixture(&server, "docs_missing", false, Some("")).await;

        // The collection lookup runs in Go's collection rate-limit middleware,
        // which uses its own message.
        assert_not_found(
            send_get(
                &server,
                &format!("/api/files/no_such_collection/{record_id}/{filename}"),
            )
            .await,
            "Missing or invalid collection context.",
        )
        .await;

        for uri in [
            format!("/api/files/{}/no_such_record/{filename}", collection.name),
            format!(
                "/api/files/{}/{record_id}/no_such_file.txt",
                collection.name
            ),
        ] {
            assert_not_found(
                send_get(&server, &uri).await,
                "The requested resource wasn't found.",
            )
            .await;
        }

        // Missing bytes behind an existing record/file value are reported with
        // the same generic message (Go wraps the `fsys.Serve` error).
        let stored = storage_root(&server.data_dir)
            .join(&collection.id)
            .join(&record_id)
            .join(&filename);
        std::fs::remove_file(stored).expect("remove stored file");
        assert_not_found(
            send_get(
                &server,
                &format!("/api/files/{}/{record_id}/{filename}", collection.name),
            )
            .await,
            "The requested resource wasn't found.",
        )
        .await;

        // An unmatched GET for the token endpoint falls through to the
        // static-file catch-all in Go.
        assert_not_found(
            send_get(&server, "/api/files/token").await,
            "File not found.",
        )
        .await;
    }

    #[tokio::test]
    async fn thumbnails_use_the_stored_thumb_metadata() {
        let server = test_server("thumb").await;
        let collection =
            create_collection(&server.app, "docs_thumb", false, false, &["100x100"]).await;
        let record_id = "rec_thumb_000001";
        let png = base64::engine::general_purpose::STANDARD
            .decode(PNG_BASE64)
            .unwrap();
        let filename = save_file(&server, &collection, record_id, "image.png", &png);
        seed_record(&server.app, &collection, record_id, &filename, None).await;
        let uri = format!("/api/files/{}/{record_id}/{filename}", collection.name);

        // First request creates the thumbnail on disk, like PocketBase.
        let response = send_get(&server, &format!("{uri}?thumb=100x100")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let thumb_name = format!("100x100_{filename}");
        assert_eq!(
            header(&response, header::CONTENT_DISPOSITION),
            Some(format!("inline; filename=\"{thumb_name}\"").as_str())
        );
        assert_eq!(header(&response, header::CONTENT_TYPE), Some("image/png"));
        let thumb_body = read_body(response).await;
        assert!(!thumb_body.is_empty());
        assert_ne!(thumb_body, png);

        let thumb_path = storage_root(&server.data_dir)
            .join(&collection.id)
            .join(record_id)
            .join(format!("thumbs_{filename}"))
            .join(&thumb_name);
        assert!(thumb_path.exists(), "thumbnail stored on disk");

        // Last-Modified is the thumbnail's mtime, not the original's.
        set_modified(&thumb_path, MODIFIED_SECS + 60);
        let response = send_get(&server, &format!("{uri}?thumb=100x100")).await;
        assert_eq!(
            header(&response, header::LAST_MODIFIED),
            Some(format_http_date(modified_time(MODIFIED_SECS + 60).into()).as_str())
        );
        assert_eq!(
            header(&response, header::CONTENT_LENGTH),
            Some(thumb_body.len().to_string().as_str())
        );
        assert_eq!(header(&response, header::ACCEPT_RANGES), Some("bytes"));

        // If-Modified-Since on the thumb uses the thumb mtime.
        let response = send(
            &server,
            Method::GET,
            &format!("{uri}?thumb=100x100"),
            &[(
                "if-modified-since",
                format_http_date(modified_time(MODIFIED_SECS + 60).into()).as_str(),
            )],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        // Unlisted thumb sizes and non-image files silently serve the original.
        for query in ["?thumb=999x999", "?thumb=bogus"] {
            let response = send_get(&server, &format!("{uri}{query}")).await;
            assert_eq!(response.status(), StatusCode::OK, "{query}");
            assert_eq!(
                header(&response, header::CONTENT_DISPOSITION),
                Some(format!("inline; filename=\"{filename}\"").as_str()),
                "{query}"
            );
            assert_eq!(
                header(&response, header::LAST_MODIFIED),
                Some(MODIFIED_HTTP),
                "{query}"
            );
        }

        let text_collection =
            create_collection(&server.app, "docs_thumb_text", false, false, &[]).await;
        let text_record = "rec_thumb_text_1";
        let text_name = save_file(
            &server,
            &text_collection,
            text_record,
            "plain.txt",
            TEXT_BODY,
        );
        seed_record(&server.app, &text_collection, text_record, &text_name, None).await;
        let response = send_get(
            &server,
            &format!(
                "/api/files/{}/{text_record}/{text_name}?thumb=100x100",
                text_collection.name
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header(&response, header::CONTENT_DISPOSITION),
            Some(format!("attachment; filename=\"{text_name}\"").as_str())
        );
        assert_eq!(read_body(response).await, TEXT_BODY);
    }

    #[tokio::test]
    async fn view_file_serves_the_base_bytes_and_headers() {
        let server = test_server("view-basic").await;
        let (base, filename) = text_fixture(&server, "view_docs_base").await;
        let view = create_view(
            &server.app,
            "view_docs",
            &format!("select id, title, doc from {}", base.name),
            Some(""),
        )
        .await;

        let view_uri = format!("/api/files/{}/{TEXT_RECORD}/{filename}", view.name);
        let base_uri = format!("/api/files/{}/{TEXT_RECORD}/{filename}", base.name);

        // Full body, HEAD, ranges, unsatisfiable ranges and conditional
        // requests all match the base collection byte-for-byte and
        // header-for-header.
        let scenarios: Vec<(Method, Vec<(&str, &str)>)> = vec![
            (Method::GET, vec![]),
            (Method::HEAD, vec![]),
            (Method::GET, vec![("range", "bytes=0-4")]),
            (Method::GET, vec![("range", "bytes=-5")]),
            (Method::GET, vec![("range", "bytes=99-")]),
            (Method::GET, vec![("if-modified-since", MODIFIED_HTTP)]),
            (Method::GET, vec![("if-none-match", "*")]),
            (Method::GET, vec![("if-match", "\"nope\"")]),
            (Method::GET, vec![("if-unmodified-since", EARLIER_HTTP)]),
        ];
        for (method, headers) in scenarios {
            assert_view_matches_base(&server, method, &view_uri, &base_uri, &headers).await;
        }

        // Sanity-check the resolved representation directly: the bytes and
        // validators come from the base record's stored file.
        let response = send_get(&server, &view_uri).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header(&response, header::CONTENT_TYPE),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            header(&response, header::LAST_MODIFIED),
            Some(MODIFIED_HTTP)
        );
        assert_eq!(header(&response, header::ETAG), None);
        assert_eq!(read_body(response).await, TEXT_BODY);
    }

    #[tokio::test]
    async fn view_file_resolves_renamed_nested_and_multi_fields() {
        let server = test_server("view-renamed").await;
        let base = create_collection(&server.app, "view_rename_base", false, false, &[]).await;
        let record_id = "rec_view_rename1";
        let filename = save_file(&server, &base, record_id, "renamed.txt", TEXT_BODY);
        seed_record(&server.app, &base, record_id, &filename, None).await;

        // Renamed single-value file field.
        let renamed = create_view(
            &server.app,
            "view_rename_one",
            &format!("select id, title, doc as attachment from {}", base.name),
            Some(""),
        )
        .await;
        assert!(
            renamed.field("attachment").is_some(),
            "the view field keeps the query alias"
        );
        let response = send_get(
            &server,
            &format!("/api/files/{}/{record_id}/{filename}", renamed.name),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_body(response).await, TEXT_BODY);

        // Nested view: inner view over the base, outer view over the inner.
        let inner = create_view(
            &server.app,
            "view_rename_inner",
            &format!("select id, title, doc from {}", base.name),
            Some(""),
        )
        .await;
        let outer = create_view(
            &server.app,
            "view_rename_outer",
            &format!("select id, doc from {}", inner.name),
            Some(""),
        )
        .await;
        let response = send_get(
            &server,
            &format!("/api/files/{}/{record_id}/{filename}", outer.name),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_body(response).await, TEXT_BODY);

        // Multi-value file field, renamed in the view.
        let mut multi = Collection::new_base("view_multi_base");
        multi.add_field(Field::text("title"));
        multi.add_field(
            Field::file("gallery", 0)
                .with_option("maxSelect", json!(3))
                .with_option("thumbs", json!(["100x100"])),
        );
        multi.view_rule = Some(String::new());
        server
            .app
            .save_collection(&mut multi, None)
            .await
            .expect("save multi collection");
        let multi = server.app.collection("view_multi_base").expect("multi");
        let multi_record = "rec_view_multi1";
        let png = png_bytes();
        let first = save_file(&server, &multi, multi_record, "first.png", &png);
        let second = save_file(&server, &multi, multi_record, "second.png", &png);
        let sql = format!(
            "INSERT INTO {} (`id`, `gallery`) VALUES (?1, ?2)",
            quote_identifier(&multi.name)
        );
        let gallery = serde_json::to_string(&[&first, &second]).unwrap();
        server
            .app
            .db()
            .with_write(move |conn| conn.execute(&sql, rusqlite::params![multi_record, gallery]))
            .await
            .expect("seed multi record");

        let multi_view = create_view(
            &server.app,
            "view_rename_many",
            "select id, gallery as pics from view_multi_base",
            Some(""),
        )
        .await;
        for name in [&first, &second] {
            let response = send_get(
                &server,
                &format!("/api/files/{}/{multi_record}/{name}", multi_view.name),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{name}");
            assert_eq!(read_body(response).await, png, "{name}");
        }
        // A filename that no base row references is a generic 404.
        assert_not_found(
            send_get(
                &server,
                &format!("/api/files/{}/{multi_record}/missing.png", multi_view.name),
            )
            .await,
            "The requested resource wasn't found.",
        )
        .await;
    }

    #[tokio::test]
    async fn view_file_thumbnails_use_the_base_file_field_options() {
        let server = test_server("view-thumb").await;
        let base =
            create_collection(&server.app, "view_thumb_base", false, false, &["100x100"]).await;
        let record_id = "rec_view_thumb1";
        let png = png_bytes();
        let filename = save_file(&server, &base, record_id, "image.png", &png);
        seed_record(&server.app, &base, record_id, &filename, None).await;
        let view = create_view(
            &server.app,
            "view_thumb",
            "select id, doc from view_thumb_base",
            Some(""),
        )
        .await;
        let uri = format!("/api/files/{}/{record_id}/{filename}", view.name);

        // The thumb allow-list and storage path come from the base field, so
        // the generated preview lands in the base record's `thumbs_` dir.
        let response = send_get(&server, &format!("{uri}?thumb=100x100")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let thumb_name = format!("100x100_{filename}");
        assert_eq!(
            header(&response, header::CONTENT_DISPOSITION),
            Some(format!("inline; filename=\"{thumb_name}\"").as_str())
        );
        assert_eq!(header(&response, header::CONTENT_TYPE), Some("image/png"));
        let thumb_body = read_body(response).await;
        assert!(!thumb_body.is_empty());
        assert_ne!(thumb_body, png);
        let thumb_path = storage_root(&server.data_dir)
            .join(&base.id)
            .join(record_id)
            .join(format!("thumbs_{filename}"))
            .join(&thumb_name);
        assert!(thumb_path.exists(), "thumbnail stored in the base path");

        // Unlisted sizes fall back to the original bytes and metadata, like
        // the base-collection handler.
        let response = send_get(&server, &format!("{uri}?thumb=999x999")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header(&response, header::CONTENT_DISPOSITION),
            Some(format!("inline; filename=\"{filename}\"").as_str())
        );
        assert_eq!(
            header(&response, header::LAST_MODIFIED),
            Some(MODIFIED_HTTP)
        );
        assert_eq!(read_body(response).await, png);
    }

    #[tokio::test]
    async fn protected_view_file_uses_the_view_rule_and_file_token() {
        let server = test_server("view-protected").await;
        let (base, record_id, filename, token_key) = protected_fixture(
            &server,
            "view_prot_base",
            true,
            Some("@request.auth.id != ''"),
        )
        .await;
        let view = create_view(
            &server.app,
            "view_prot",
            &format!("select id, title, doc from {}", base.name),
            Some("@request.auth.id != ''"),
        )
        .await;
        let uri = format!("/api/files/{}/{record_id}/{filename}", view.name);

        // Go evaluates the *view* record against the *view* collection's rule;
        // without a file token the protected file is hidden.
        assert_not_found(
            send_get(&server, &uri).await,
            "The requested resource wasn't found.",
        )
        .await;

        let auth_options = base.options.as_auth().expect("auth options");
        let token = ferrobase_auth::file_token::sign_file_token(
            &record_id,
            &base.id,
            &token_key,
            &auth_options.file_token.secret,
            Duration::from_secs(180),
            ferrobase_auth::now_unix(),
        )
        .unwrap();
        let authorized = format!("{uri}?token={token}");
        let response = send_get(&server, &authorized).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_body(response).await, b"top secret\n");

        // A nil view rule is superusers-only, even for a valid file token.
        let view = set_view_rule(&server.app, &view, None).await;
        assert_not_found(
            send_get(&server, &authorized).await,
            "The requested resource wasn't found.",
        )
        .await;
        let _ = view;

        // An empty (public) rule serves the protected base file to guests.
        let view = create_view(
            &server.app,
            "view_prot_public",
            "select id, title, doc from view_prot_base",
            Some(""),
        )
        .await;
        let response = send_get(
            &server,
            &format!("/api/files/{}/{record_id}/{filename}", view.name),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_body(response).await, b"top secret\n");
    }

    #[tokio::test]
    async fn view_file_missing_resources_use_go_404() {
        let server = test_server("view-missing").await;
        let (base, filename) = text_fixture(&server, "view_missing_base").await;
        let view = create_view(
            &server.app,
            "view_missing",
            &format!("select id, title, doc from {}", base.name),
            Some(""),
        )
        .await;

        // Unknown collection keeps the collection-middleware message.
        assert_not_found(
            send_get(
                &server,
                &format!("/api/files/view_absent/{TEXT_RECORD}/{filename}"),
            )
            .await,
            "Missing or invalid collection context.",
        )
        .await;

        // Unknown view record / unknown filename / a record the view query
        // filters out all use the generic 404.
        for uri in [
            format!("/api/files/{}/aaaaaaaaaaaaaaa/{filename}", view.name),
            format!("/api/files/{}/{TEXT_RECORD}/missing.txt", view.name),
        ] {
            assert_not_found(
                send_get(&server, &uri).await,
                "The requested resource wasn't found.",
            )
            .await;
        }
        let filtered = create_view(
            &server.app,
            "view_missing_filtered",
            &format!(
                "select id, title, doc from {} where title = 'nope'",
                base.name
            ),
            Some(""),
        )
        .await;
        assert_not_found(
            send_get(
                &server,
                &format!("/api/files/{}/{TEXT_RECORD}/{filename}", filtered.name),
            )
            .await,
            "The requested resource wasn't found.",
        )
        .await;

        // A computed/renamed text column is not a file field source in Go.
        let computed = create_view(
            &server.app,
            "view_missing_computed",
            &format!("select id, cast(doc as text) as doc from {}", base.name),
            Some(""),
        )
        .await;
        assert_not_found(
            send_get(
                &server,
                &format!("/api/files/{}/{TEXT_RECORD}/{filename}", computed.name),
            )
            .await,
            "The requested resource wasn't found.",
        )
        .await;

        // The view record still advertises the filename but the base bytes
        // are gone: Go reports the storage error as the generic 404.
        let stored = storage_root(&server.data_dir)
            .join(&base.id)
            .join(TEXT_RECORD)
            .join(&filename);
        std::fs::remove_file(stored).expect("remove stored file");
        assert_not_found(
            send_get(
                &server,
                &format!("/api/files/{}/{TEXT_RECORD}/{filename}", view.name),
            )
            .await,
            "The requested resource wasn't found.",
        )
        .await;
    }

    #[tokio::test]
    async fn view_file_ambiguous_filename_serves_the_first_base_row() {
        let server = test_server("view-ambiguous").await;
        let base = create_collection(&server.app, "view_amb_base", false, false, &[]).await;
        let first = "rec_amb_first01";
        let second = "rec_amb_second1";
        let stored = save_file(&server, &base, first, "dup.txt", TEXT_BODY);
        // Both base rows advertise the same filename; only the first one owns
        // the bytes. Go resolves with `LIMIT 1` and no `ORDER BY`.
        seed_record(&server.app, &base, first, &stored, None).await;
        seed_record(&server.app, &base, second, &stored, None).await;
        let view = create_view(
            &server.app,
            "view_amb",
            "select id, doc from view_amb_base",
            Some(""),
        )
        .await;

        for record in [first, second] {
            let response = send_get(
                &server,
                &format!("/api/files/{}/{record}/{stored}", view.name),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{record}");
            assert_eq!(read_body(response).await, TEXT_BODY, "{record}");
        }
    }

    /// The streaming multipart `Content-Length` is computed from the framing
    /// without building the body, so it must equal the buffered body length
    /// for every range shape (including arbitrary order and tiny ranges).
    #[test]
    fn multipart_length_matches_the_buffered_body() {
        let data: Vec<u8> = (0..512).map(|index| (index % 251) as u8).collect();
        let size = data.len() as u64;
        let header_sets: &[&[(u64, u64)]] = &[
            &[(0, 2), (100, 10)],
            &[(511, 1), (0, 1)],
            &[(0, 1), (1, 1), (2, 1)],
            &[(250, 100), (10, 20), (400, 112)],
        ];
        for ranges in header_sets {
            let ranges: Vec<ByteRange> = ranges
                .iter()
                .map(|(start, length)| ByteRange {
                    start: *start,
                    length: *length,
                })
                .collect();
            let boundary = multipart_boundary();
            let body = multipart_body(&ranges, &data, size, "text/plain; charset=utf-8", &boundary);
            assert_eq!(
                multipart_len(&ranges, size, "text/plain; charset=utf-8", &boundary),
                body.len() as u64,
                "ranges {ranges:?}"
            );
        }
    }

    /// `PB_THUMBS_MAX_WORKERS` parsing: a positive value wins, everything else
    /// (missing, `0`, negative, not a number) falls back to `NumCPU()+2` like
    /// PocketBase's `cast.ToInt64` + `maxWorkers <= 0` check.
    #[test]
    fn thumb_worker_limit_follows_pocketbase() {
        assert_eq!(thumb_worker_limit_from(4, None), 6);
        assert_eq!(thumb_worker_limit_from(4, Some("3")), 3);
        assert_eq!(thumb_worker_limit_from(4, Some(" 12 ")), 12);
        for invalid in ["", "0", "-1", "abc", "1.5"] {
            assert_eq!(
                thumb_worker_limit_from(4, Some(invalid)),
                6,
                "PB_THUMBS_MAX_WORKERS={invalid:?} must fall back to NumCPU()+2"
            );
        }
        assert!(thumb_worker_limit_from(1, Some("1")) >= 1);
    }

    /// Regression test for the unbounded lazy-thumbnail decode: the gate must
    /// never let more than its permit count decode at the same time, otherwise a
    /// burst of `?thumb=` requests decodes the same (up to 100 MP) source image
    /// once per request and can exhaust the process memory.
    #[tokio::test]
    async fn thumb_worker_gate_bounds_concurrent_decodes() {
        let gate = Arc::new(ThumbWorkerGate::new(2));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let mut tasks = Vec::new();
        for index in 0..8 {
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let gate = Arc::clone(&gate);
            tasks.push(tokio::spawn(async move {
                let _lease = acquire_thumb_slot(
                    &gate,
                    format!("collection/record/photo.png/100x100{index}"),
                )
                .await
                .expect("worker lease");
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                // Yield so the other tasks can attempt to acquire a lease.
                tokio::time::sleep(Duration::from_millis(20)).await;
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for task in tasks {
            task.await.expect("gate task");
        }

        assert_eq!(
            max_active.load(Ordering::SeqCst),
            2,
            "exactly the two permits may run concurrently"
        );
        assert_eq!(active.load(Ordering::SeqCst), 0, "all permits released");
        assert!(
            gate.inflight.lock().expect("inflight map").is_empty(),
            "the singleflight map must not grow after the requests finish"
        );
    }

    /// Regression test for the amplification this gate fixes: concurrent
    /// requests for the *same* thumbnail must decode once, not once per
    /// request. The followers re-check the stored object (the handler's
    /// `ensure_thumb_with_source`) and find what the leader wrote.
    #[tokio::test]
    async fn thumb_worker_gate_coalesces_identical_requests() {
        let gate = Arc::new(ThumbWorkerGate::new(16));
        let decodes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stored = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let decodes = Arc::clone(&decodes);
            let stored = Arc::clone(&stored);
            let gate = Arc::clone(&gate);
            tasks.push(tokio::spawn(async move {
                let _lease =
                    acquire_thumb_slot(&gate, "collection/record/photo.png/100x100".to_owned())
                        .await
                        .expect("worker lease");
                // Mirrors `Storage::ensure_thumb_with_source`: the thumbnail is
                // only generated when it is not stored yet.
                if !stored.load(Ordering::SeqCst) {
                    decodes.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    stored.store(true, Ordering::SeqCst);
                }
            }));
        }
        for task in tasks {
            task.await.expect("gate task");
        }

        assert_eq!(
            decodes.load(Ordering::SeqCst),
            1,
            "identical concurrent thumb requests must share one decode"
        );
        assert!(stored.load(Ordering::SeqCst));
    }

    /// A lease must release both the permit and the singleflight slot so the
    /// next request and a later request for the same key proceed.
    #[tokio::test]
    async fn thumb_worker_gate_releases_its_slots() {
        let gate = Arc::new(ThumbWorkerGate::new(1));
        let first = acquire_thumb_slot(&gate, "k".to_owned())
            .await
            .expect("first lease");
        assert_eq!(gate.semaphore.available_permits(), 0);
        drop(first);
        assert_eq!(gate.semaphore.available_permits(), 1);
        assert!(gate.inflight.lock().expect("inflight map").is_empty());
        let second = acquire_thumb_slot(&gate, "k".to_owned())
            .await
            .expect("second lease");
        drop(second);
    }
}
