//! PocketBase's global request body limit (`apis/middlewares_body_limit.go`).
//!
//! Go binds `BodyLimit(DefaultMaxBodySize)` on the root router, so it covers
//! **every** route — API, dashboard (`/_/...`), public static files, backups
//! and the catch-all 404 — and runs at hook priority -990, i.e. after the
//! authentication, security-header and rate-limit middlewares but before any
//! route handler. Two routes deliberately override it by rebinding the same
//! hook id:
//!
//! * `POST /api/batch` unbinds it (the batch handler applies
//!   `Settings.Batch.MaxBodySize` itself),
//! * `POST /api/backups/upload` binds `BodyLimit(0)` (unlimited; the uploaded
//!   archive is validated by the backup handler),
//!
//! and the record create/update routes rebind it with
//! `dynamicCollectionBodyLimit`, which adds the maximum size of every file,
//! JSON and editor field of the target collection.
//!
//! [`middleware`] reproduces that middleware: it rejects an oversized declared
//! `Content-Length` before reading anything, and otherwise wraps the body so
//! the limit is enforced while streaming. Both rejection paths answer with
//! PocketBase's 413 envelope (`{"status":413,"message":"Request entity too
//! large.","data":{}}`) instead of letting the handler turn the read error
//! into a generic 400.
//!
//! Deviation: for a *streamed* (no `Content-Length`) overflow Go's handlers
//! decide between 413 and their generic 400 depending on whether they wrap the
//! `BindBody` error (`/api/realtime` and most auth forms wrap it; record CRUD
//! and collection import propagate the `ApiError`). Ferrobase rejects every
//! streamed overflow with 413 uniformly; the advertised-`Content-Length` path —
//! what every non-streaming client sends, including the audited 32 MiB + 1
//! requests — is identical to Go.
//!
//! The wrapped reader mirrors Go's `maxBytesReader` + `net/http` connection
//! bookkeeping: at most `limit` body bytes reach the handler, the next read
//! fails with the 413 error, and the connection is kept alive only when the
//! remainder can be drained within `maxPostHandlerReadBytes` (256 KiB).
//! Otherwise the response carries `Connection: close` and the connection is
//! dropped, exactly like Go does for an unread oversized upload.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, Version, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_schema::Collection;
use ferrobase_schema::field::{
    DEFAULT_EDITOR_FIELD_MAX_SIZE, DEFAULT_FILE_FIELD_MAX_SIZE, DEFAULT_JSON_FIELD_MAX_SIZE,
};
use ferrobase_schema::field_type::FieldType;
use http_body::{Body as HttpBody, Frame};
use serde_json::json;

use crate::error::ApiError;

/// PocketBase's `apis.DefaultMaxBodySize` (`32 << 20`).
pub(crate) const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Go's `maxPostHandlerReadBytes`: how many unread request bytes `net/http`
/// consumes after the handler to decide whether the connection can be reused.
const MAX_POST_HANDLER_READ_BYTES: u64 = 256 * 1024;

/// The route's effective body limit; [`BodyLimit::Unlimited`] mirrors Go's
/// unbinding (`BodyLimit(0)` / `Unbind`) for that route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyLimit {
    Unlimited,
    Bytes(usize),
}

/// Enforces PocketBase's global 32 MiB request body limit.
pub(crate) async fn middleware(
    State(app): State<Arc<App>>,
    request: Request,
    next: Next,
) -> Response {
    // Go's unbindings (`Batch`, `backupUpload`) only remove the *limit*; the
    // body is still tracked so that the post-handler connection bookkeeping
    // matches. `usize::MAX` is the "unlimited" sentinel and can never trip.
    let limit = match request_limit(&app, &request) {
        BodyLimit::Bytes(limit) => limit,
        BodyLimit::Unlimited => usize::MAX,
    };

    let http1 = matches!(request.version(), Version::HTTP_10 | Version::HTTP_11);
    let head = request.method() == Method::HEAD;
    let content_length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());

    // Go's optimistic `ContentLength > limitBytes` check: reject before any of
    // the body is read. The whole body is still unread, so Go always gives up
    // on the connection here (the remaining length exceeds the drain budget).
    if content_length.is_some_and(|length| length > limit as u64) {
        return entity_too_large(http1, head);
    }

    let (parts, body) = request.into_parts();
    let state = Arc::new(LimitState {
        limit,
        content_length,
        tripped: AtomicBool::new(false),
        close_connection: AtomicBool::new(false),
        used: AtomicUsize::new(0),
    });
    let body = Body::new(LimitedBody {
        inner: body,
        state: Arc::clone(&state),
        used: 0,
        phase: Phase::Forwarding,
    });

    let mut response = next.run(Request::from_parts(parts, body)).await;

    if state.tripped.load(Ordering::Relaxed) {
        return entity_too_large(
            http1 && state.close_connection.load(Ordering::Relaxed),
            head,
        );
    }

    // Even for a non-413 response, Go closes the connection when the handler
    // left more than `maxPostHandlerReadBytes` of the request body unread
    // (e.g. a 401 that never parsed the body). Match the response header so
    // HTTP/1.1 clients stop reusing the connection.
    if http1
        && content_length.is_some_and(|length| {
            length.saturating_sub(state.used.load(Ordering::Relaxed) as u64)
                > MAX_POST_HANDLER_READ_BYTES
        })
    {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

/// PocketBase's 413 envelope (`ErrRequestEntityTooLarge`).
///
/// Go's `net/http` suppresses the body of a `HEAD` response and, because the
/// body is never written, omits `Content-Length` as well. Axum's `Json`
/// response would otherwise advertise the unused 62-byte body.
fn entity_too_large(close_connection: bool, head: bool) -> Response {
    let mut response = ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "Request entity too large",
        json!({}),
    )
    .into_response();
    // Go spells the 413 reason phrase "Request Entity Too Large" while the
    // `http` crate uses "Payload Too Large"; hyper lets a response override it
    // through an extension (ignored on HTTP/2, where there is no reason
    // phrase).
    response
        .extensions_mut()
        .insert(hyper::ext::ReasonPhrase::from_static(
            b"Request Entity Too Large",
        ));
    if close_connection {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    if head {
        response.headers_mut().remove(header::CONTENT_LENGTH);
        // Axum's top-level route wrapper (`RouteFuture`) re-adds
        // `Content-Length` from the exact body size hint before suppressing a
        // HEAD body. Replace the JSON body with an empty stream whose size is
        // unknown so no header is synthesized, matching Go.
        *response.body_mut() = Body::from_stream(futures_util::stream::empty::<
            Result<Bytes, std::convert::Infallible>,
        >());
    }
    response
}

/// Returns the limit Go applies to `request`.
fn request_limit(app: &App, request: &Request) -> BodyLimit {
    let method = request.method();
    let path = request.uri().path();

    // `bindBatchApi` unbinds `pbBodyLimit` (the body limit is inlined).
    if method == Method::POST && path == "/api/batch" {
        return BodyLimit::Unlimited;
    }
    // `backupUpload` rebinds `pbBodyLimit` with `BodyLimit(0)` (unlimited).
    if method == Method::POST && path == "/api/backups/upload" {
        return BodyLimit::Unlimited;
    }

    // `dynamicCollectionBodyLimit` replaces the global handler on the record
    // create/update routes. A missing collection is answered with Go's 404 by
    // the handler before the limit could matter, so leave the body unlimited
    // there instead of rejecting with a 413 the oracle would not return.
    if let Some(name) = record_collection_path(method, path) {
        return match app.collection(name) {
            Some(collection) => BodyLimit::Bytes(collection_body_limit(&collection)),
            None => BodyLimit::Unlimited,
        };
    }

    BodyLimit::Bytes(MAX_BODY_BYTES)
}

/// Extracts the `{collection}` segment for `POST .../records` and
/// `PATCH .../records/{id}` — the two routes bound to
/// `dynamicCollectionBodyLimit`.
fn record_collection_path<'a>(method: &Method, path: &'a str) -> Option<&'a str> {
    let rest = path.strip_prefix("/api/collections/")?;
    match *method {
        Method::POST => {
            let name = rest.strip_suffix("/records")?;
            (!name.is_empty() && !name.contains('/')).then_some(name)
        }
        Method::PATCH => {
            let mut segments = rest.split('/');
            let name = segments.next()?;
            let records = segments.next()?;
            let id = segments.next()?;
            (records == "records"
                && !name.is_empty()
                && !id.is_empty()
                && segments.next().is_none())
            .then_some(name)
        }
        _ => None,
    }
}

/// Go's `dynamicCollectionBodyLimit`: `DefaultMaxBodySize` plus the maximum
/// body size of every file, JSON and editor field (`core.MaxBodySizeCalculator`).
pub(crate) fn collection_body_limit(collection: &Collection) -> usize {
    let mut total: i128 = MAX_BODY_BYTES as i128;
    if !collection.is_view() {
        for field in &collection.fields {
            match field.field_type {
                // `FileField.CalculateMaxBodySize`: maxSize * maxSelect.
                FieldType::File => {
                    let options = field.as_file().unwrap_or_default();
                    let max_size = positive_or(options.max_size, DEFAULT_FILE_FIELD_MAX_SIZE);
                    let max_select = if options.max_select > 1 {
                        options.max_select
                    } else {
                        1
                    };
                    total += i128::from(max_size) * i128::from(max_select);
                }
                // `JSONField.CalculateMaxBodySize`: maxSize.
                FieldType::Json => {
                    let options = field.as_json().unwrap_or_default();
                    total += i128::from(positive_or(options.max_size, DEFAULT_JSON_FIELD_MAX_SIZE));
                }
                // `EditorField.CalculateMaxBodySize`: maxSize.
                FieldType::Editor => {
                    let options = field.as_editor().unwrap_or_default();
                    total +=
                        i128::from(positive_or(options.max_size, DEFAULT_EDITOR_FIELD_MAX_SIZE));
                }
                _ => {}
            }
        }
    }
    usize::try_from(total).unwrap_or(usize::MAX)
}

fn positive_or(value: i64, default: i64) -> i64 {
    if value <= 0 { default } else { value }
}

/// State shared between the middleware and the wrapped request body.
struct LimitState {
    limit: usize,
    content_length: Option<u64>,
    /// Set as soon as more than [`LimitState::limit`] bytes were available.
    tripped: AtomicBool,
    /// Set when the unread remainder cannot be drained (`Connection: close`).
    close_connection: AtomicBool,
    /// Body bytes consumed from the underlying body so far (forwarded or
    /// drained).
    used: AtomicUsize,
}

enum Phase {
    Forwarding,
    Draining,
    /// The limit was exceeded and a sticky error is returned on every poll.
    Errored,
}

/// A request body that lets at most `limit` bytes reach the handler.
///
/// The behaviour mirrors Go's `maxBytesReader`: the read that crosses the limit
/// reports an error, and `net/http`'s post-handler drain decides whether the
/// connection survives. Draining happens before the error is handed to the
/// handler so that a small remainder is consumed exactly like Go's
/// `maxPostHandlerReadBytes` loop.
struct LimitedBody {
    inner: Body,
    state: Arc<LimitState>,
    used: usize,
    phase: Phase,
}

impl HttpBody for LimitedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        loop {
            match this.phase {
                Phase::Errored => return Poll::Ready(Some(Err(body_limit_error()))),
                Phase::Draining => {
                    // The frame that crossed the limit may already carry more
                    // than the drain budget (Go's `maxBytesReader` consumes
                    // only one byte past the limit before failing, so those
                    // extra bytes would still be unread there).
                    let drain_budget = this
                        .state
                        .limit
                        .saturating_add(MAX_POST_HANDLER_READ_BYTES as usize)
                        .saturating_add(1);
                    if this.used > drain_budget {
                        this.state.close_connection.store(true, Ordering::Relaxed);
                        this.phase = Phase::Errored;
                        return Poll::Ready(Some(Err(body_limit_error())));
                    }
                    match Pin::new(&mut this.inner).poll_frame(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            this.phase = Phase::Errored;
                            return Poll::Ready(Some(Err(body_limit_error())));
                        }
                        Poll::Ready(Some(Err(_))) => {
                            // The remainder could not be read; `net/http` closes
                            // the connection in that case too.
                            this.state.close_connection.store(true, Ordering::Relaxed);
                            this.phase = Phase::Errored;
                            return Poll::Ready(Some(Err(body_limit_error())));
                        }
                        Poll::Ready(Some(Ok(frame))) => {
                            if let Some(data) = frame.data_ref() {
                                this.used = this.used.saturating_add(data.len());
                                this.state.used.store(this.used, Ordering::Relaxed);
                                let drain_budget = this
                                    .state
                                    .limit
                                    .saturating_add(MAX_POST_HANDLER_READ_BYTES as usize)
                                    .saturating_add(1);
                                if this.used > drain_budget {
                                    this.state.close_connection.store(true, Ordering::Relaxed);
                                    this.phase = Phase::Errored;
                                    return Poll::Ready(Some(Err(body_limit_error())));
                                }
                            }
                            continue;
                        }
                    }
                }
                Phase::Forwarding => match Pin::new(&mut this.inner).poll_frame(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(None) => return Poll::Ready(None),
                    Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                    Poll::Ready(Some(Ok(frame))) => {
                        let Some(data) = frame.data_ref() else {
                            return Poll::Ready(Some(Ok(frame)));
                        };
                        let length = data.len();
                        if this.used.saturating_add(length) > this.state.limit {
                            this.state.tripped.store(true, Ordering::Relaxed);
                            this.used = this.used.saturating_add(length);
                            this.state.used.store(this.used, Ordering::Relaxed);
                            // Go's `maxBytesReader` consumes at most one byte
                            // past the limit before failing, so the close
                            // decision is based on the declared length when
                            // known; otherwise `Draining` applies the same
                            // 256 KiB budget.
                            if let Some(content_length) = this.state.content_length
                                && content_length.saturating_sub(this.state.limit as u64)
                                    > MAX_POST_HANDLER_READ_BYTES + 1
                            {
                                this.state.close_connection.store(true, Ordering::Relaxed);
                                this.phase = Phase::Errored;
                                return Poll::Ready(Some(Err(body_limit_error())));
                            }
                            this.phase = Phase::Draining;
                            continue;
                        }
                        this.used += length;
                        this.state.used.store(this.used, Ordering::Relaxed);
                        return Poll::Ready(Some(Ok(frame)));
                    }
                },
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        // `Draining`/`Errored` still owe the consumer the limit error, so they
        // are never an immediate `None`.
        matches!(self.phase, Phase::Forwarding) && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// The error Go stores in its `maxBytesReader`; it is only observed internally
/// because the middleware replaces whatever response the handler built.
fn body_limit_error() -> axum::Error {
    axum::Error::new(BodyLimitExceeded)
}

#[derive(Debug)]
struct BodyLimitExceeded;

impl std::fmt::Display for BodyLimitExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("request body exceeds the 32 MiB limit")
    }
}

impl std::error::Error for BodyLimitExceeded {}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrobase_schema::field::Field;

    fn collection_with_fields(fields: Vec<Field>) -> Collection {
        let mut collection = Collection::new_base("probe");
        collection.fields.extend(fields);
        collection
    }

    #[test]
    fn default_collection_uses_the_global_limit() {
        assert_eq!(
            collection_body_limit(&collection_with_fields(vec![Field::text("title")])),
            MAX_BODY_BYTES
        );
    }

    #[test]
    fn file_fields_add_max_size_times_max_select() {
        let collection = collection_with_fields(vec![
            Field::file("single", 0),
            Field::file("gallery", 0)
                .with_option("maxSize", json!(1024))
                .with_option("maxSelect", json!(3)),
        ]);
        assert_eq!(
            collection_body_limit(&collection),
            MAX_BODY_BYTES + DEFAULT_FILE_FIELD_MAX_SIZE as usize + 3 * 1024
        );
    }

    #[test]
    fn json_and_editor_fields_add_their_max_size() {
        let collection = collection_with_fields(vec![
            Field::json("payload"),
            Field::editor("body"),
            Field::json("custom").with_option("maxSize", json!(64)),
        ]);
        assert_eq!(
            collection_body_limit(&collection),
            MAX_BODY_BYTES
                + DEFAULT_JSON_FIELD_MAX_SIZE as usize
                + DEFAULT_EDITOR_FIELD_MAX_SIZE as usize
                + 64
        );
    }

    #[test]
    fn view_collections_use_the_global_limit() {
        let mut collection = Collection::new_view("view");
        collection.fields.push(Field::file("ignored", 0));
        assert_eq!(collection_body_limit(&collection), MAX_BODY_BYTES);
    }

    #[test]
    fn record_routes_are_recognized() {
        assert_eq!(
            record_collection_path(&Method::POST, "/api/collections/posts/records"),
            Some("posts")
        );
        assert_eq!(
            record_collection_path(&Method::PATCH, "/api/collections/posts/records/abc"),
            Some("posts")
        );
        // Other methods use the global limit.
        assert_eq!(
            record_collection_path(&Method::PUT, "/api/collections/posts/records"),
            None
        );
        // Nested/extra segments are not PocketBase record routes.
        assert_eq!(
            record_collection_path(&Method::POST, "/api/collections/posts/records/abc"),
            None
        );
        assert_eq!(
            record_collection_path(&Method::PATCH, "/api/collections/posts/records/abc/x"),
            None
        );
    }
}
