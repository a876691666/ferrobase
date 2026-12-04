//! PocketBase's `router.Event` response helpers for hook handlers.
//!
//! PocketBase request handlers answer the request themselves and return
//! without `e.Next()`, which stops the endpoint's default logic:
//!
//! ```go
//! e.JSON(http.StatusTeapot, map[string]any{"error": "teapot"})
//! e.String(http.StatusPaymentRequired, "pay")
//! e.HTML(http.StatusOK, "<h1>hi</h1>")
//! e.Redirect(http.StatusFound, "/login")
//! ```
//!
//! A handler that writes **and** calls `e.Next()` is the other half of the
//! contract: the default body still runs. PocketBase itself consults
//! `e.Written()` in exactly one endpoint chain — the record-auth response
//! (`apis/record_helpers.go:72`), where a written response makes the default
//! return before the `{token, record}` JSON — plus the JSVM bridge. Everywhere
//! else Go's `net/http` keeps the first status line and appends the later body.
//! Ferrobase implements both halves: see "Write semantics" below for the append
//! rule and the auth-response short-circuit.
//!
//! Ferrobase events expose the same one-call builders through
//! [`HookResponseExt`], implemented for every event that carries a response
//! slot. The table maps each helper to its Go counterpart:
//!
//! | PocketBase (`tools/router/event.go`) | Ferrobase |
//! |---|---|
//! | `e.String` (:166) | [`set_text`](HookResponseExt::set_text) |
//! | `e.HTML` (:174) | [`set_html`](HookResponseExt::set_html) |
//! | `e.JSON` (:191) | [`set_json`](HookResponseExt::set_json) |
//! | `e.XML` (:221) | [`set_xml`](HookResponseExt::set_xml) |
//! | `e.Stream` (:231) | [`set_stream`](HookResponseExt::set_stream) |
//! | `e.Blob` (:239) | [`set_blob`](HookResponseExt::set_blob) |
//! | `e.FileFS` (:249) | [`set_file`](HookResponseExt::set_file) (and the [`set_file_with_status`](HookResponseExt::set_file_with_status) extension) |
//! | `e.NoContent` (:287) | [`set_no_content`](HookResponseExt::set_no_content) |
//! | `e.Redirect` (:294) | [`set_redirect`](HookResponseExt::set_redirect) |
//!
//! ```no_run
//! use axum::http::StatusCode;
//! use ferrobase_api::HookResponseExt;
//!
//! # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
//! // PocketBase: e.JSON(200, map[string]any{"ok": true})
//! event
//!     .set_json(StatusCode::OK, serde_json::json!({"ok": true}))
//!     .expect("the payload serializes");
//!
//! // PocketBase: e.String(402, "pay")
//! event.set_text(StatusCode::PAYMENT_REQUIRED, "pay");
//! # }
//! ```
//!
//! Every helper builds an [`axum::response::Response`] and stores it through
//! [`ferrobase_core::events::ResponseSlot::set_response`] — the same path a
//! hand-rolled override takes. A helper that returns an error (`set_json`,
//! `set_xml`, `set_redirect`) stores nothing, so the request falls through to
//! the default logic just as if the handler had never answered. `set_file`
//! stores PocketBase's `ErrFileNotFound` `404` for a missing file (an error the
//! Go handler would return), and only a different I/O error leaves the event
//! unanswered.
//!
//! # Write semantics (Go's `net/http`)
//!
//! A handler that writes and then calls `e.Next()` does **not** take the
//! request over: PocketBase always runs the chain's default body after
//! `e.Next()`, and Go's `net/http` keeps the first `WriteHeader` status and
//! headers while every later `Write` appends its bytes. Ferrobase implements
//! the same rule in [`store`]:
//!
//! * the first writer commits the status line and the headers;
//! * a later writer (a second helper call in the same handler, a later handler,
//!   or the endpoint's default body) appends its body after the first one;
//! * a **streamed** first response ([`HookResponseExt::set_stream`] /
//!   [`HookResponseExt::set_file`], or a response stored by hand) cannot be
//!   concatenated, so the first response is kept and the later body is dropped —
//!   the one documented deviation, forced by the body being a stream rather
//!   than bytes;
//! * a first status that forbids a body — `1xx`, `204` and `304` — drops every
//!   later byte, exactly like Go's `net/http` `Write` (`bodyAllowedForStatus`,
//!   `net/http/transfer.go:461`). The first status line and headers stay; the
//!   body is empty.
//!
//! A handler that writes and returns **without** `e.Next()` still stops the
//! chain: the default body never runs and the client receives only what the
//! handler wrote (PocketBase's `e.Next()` contract).
//!
//! # Auth responses short-circuit on a written response
//!
//! The record-auth endpoints are the one chain where PocketBase reads
//! `e.Written()` (`apis/record_helpers.go:72`): `OnRecordAuthRequest`, and the
//! password/OTP/OAuth2/refresh slots whose default funnels into
//! `recordAuthResponse`, still run their default for its side effects
//! (credential verification, token signing, row writes), but when the handler
//! already wrote a response the default's `{token, record}` (or MFA) body is
//! **not** appended. The handler's response is returned unchanged, so no token
//! and no serialized record leak into a hook's answer. The record CRUD, file,
//! realtime and OTP-request chains keep Go's append rule above.
//!
//! # Approximations and extensions
//!
//! - PocketBase's `e.JSON` post-processes the payload with the request's
//!   `?fields=` picker (`tools/router/event.go:191`). The helper has no request
//!   handle, so the body is serialized as-is.
//! - PocketBase's `e.XML` uses Go's `encoding/xml`, which takes the struct type
//!   name as the root element. Rust has no type-name reflection, so
//!   [`HookResponseExt::set_xml`] takes the root element name explicitly —
//!   the single difference from a Go `xml.Marshal` of an equivalent struct.
//!   Everything else follows Go's encoder (`xml.Header`, elements from field
//!   names, attributes from `@`-prefixed names, `Option::None` omitted like
//!   `omitempty`, repeated elements for sequences, sorted map keys, Go's
//!   escaping and number spellings); see [`crate::hook_xml`].
//! - PocketBase's `e.Stream` copies an `io.Reader`. Ferrobase has one entry
//!   point, [`HookResponseExt::set_stream`], whose [`StreamBody`] argument
//!   accepts either an `AsyncRead` source (Go's `io.Reader` analogue, wrapped
//!   with `tokio_util::io::ReaderStream` by [`ReaderBody`]) or a
//!   [`futures_util::Stream`] of `Result<Bytes, E>` chunks. The two sources
//!   need different spellings because Rust's coherence rules reject a second
//!   blanket impl; see [`StreamBody`].
//! - PocketBase's `e.FileFS` serves through `http.ServeContent` and takes no
//!   status: Go always answers `200 OK` for a full representation (and `206`/
//!   `304`/`412`/`416` for the negotiated outcomes). [`HookResponseExt::set_file`]
//!   matches that signature. [`HookResponseExt::set_file_with_status`] is a
//!   **Ferrobase extension** (`e.FileFS` has no equivalent) and applies the
//!   caller's status only to the full-representation outcome.
//! - `set_file` runs the same negotiation as PocketBase's stored-file serving:
//!   `If-*` preconditions (`304`/`412`), `Range` (`206` with `Content-Range`,
//!   `multipart/byteranges` for multiple ranges, `416` when unsatisfiable),
//!   `Accept-Ranges`, `Content-Length`, `Last-Modified`, content-type sniffing
//!   and the `index.html` directory fallback. The logic is shared with
//!   `/api/files` through `crate::files::plan_content` instead of being
//!   duplicated. Two differences from `e.FileFS` remain: the file is read
//!   synchronously and in full instead of streamed, and the helper keeps the
//!   PocketBase-style `Content-Disposition` header that `e.FileFS` does not
//!   set (the stored-file handler sets one, so the header is kept for
//!   consistency with the rest of the API). The stored-file cache headers
//!   (`Cache-Control`, CSP) that `plan_content` adds are removed, because
//!   `e.FileFS` does not send them.
//! - When the file's extension has no known mime type, Go's `http.ServeContent`
//!   falls back to `net/http.DetectContentType`; `detect_content_type` is a
//!   faithful port of its `sniff.go` signature table (HTML, XML, PDF,
//!   PostScript, UTF BOMs, images, audio/video, fonts, archives, WASM, text).

use std::io::ErrorKind;
use std::path::Path;

use axum::body::{Body, Bytes};
use axum::extract::Request as HttpRequest;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use chrono::{DateTime, Utc};
use ferrobase_core::events::{HookResponse, RequestContext, ResponseSlot};

use crate::JSON_CONTENT_TYPE;
use crate::error::ApiError;
use crate::files::{ServedBody, ServedContent, plan_content};

/// `Content-Type` PocketBase's `e.String` sets (`tools/router/event.go:167`).
const TEXT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";

/// `Content-Type` PocketBase's `e.HTML` sets (`tools/router/event.go:175`).
const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";

/// `Content-Type` PocketBase's `e.XML` sets (`tools/router/event.go:222`).
const XML_CONTENT_TYPE: &str = "application/xml; charset=utf-8";

/// Error returned by [`HookResponseExt::set_redirect`].
///
/// PocketBase returns sentinel errors from `e.Redirect`
/// (`tools/router/event.go:295`); this is the typed equivalent. No response is
/// stored when it is returned.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidRedirect {
    /// The status is outside Go's `300`–`399` redirect range.
    #[error("redirect status {0} is outside the 300-399 range")]
    Status(StatusCode),
    /// The location is not a valid `Location` header value (for example a
    /// newline or another control character).
    #[error("redirect location is not a valid Location header value")]
    Location,
}

/// The body source accepted by [`HookResponseExt::set_stream`].
///
/// Go's `e.Stream` (`tools/router/event.go:231`) copies one `io.Reader` into
/// the response. Rust has two natural body sources, and both are supported:
///
/// * [`ReaderBody`] wraps a [`tokio::io::AsyncRead`] — Go's `io.Reader`
///   analogue, streamed through `tokio_util::io::ReaderStream`;
/// * any [`futures_util::Stream`] of `Result<Bytes, E>` chunks is accepted
///   directly, for callers that already own a stream.
///
/// # Why readers need a wrapper
///
/// Rust's coherence rules reject two blanket impls of one trait
/// (`impl<R: AsyncRead> StreamBody for R` together with
/// `impl<S: Stream> StreamBody for S`): a type may implement both traits, so
/// the compiler cannot prove the impls are disjoint. The chunk-stream impl is
/// therefore the blanket one, and the reader source is named explicitly with
/// [`ReaderBody::new`]. The trait itself stays the single bound on
/// `set_stream`, so a handler chooses the source, not the method.
pub trait StreamBody: Send + 'static {
    /// Converts the source into an [`axum::body::Body`].
    fn into_body(self) -> Body;
}

/// An [`tokio::io::AsyncRead`] body source for
/// [`HookResponseExt::set_stream`] (Go's `io.Reader`).
///
/// ```no_run
/// use axum::http::StatusCode;
/// use ferrobase_api::HookResponseExt;
/// use ferrobase_api::hook_response::ReaderBody;
///
/// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
/// event.set_stream(
///     StatusCode::OK,
///     "text/plain",
///     ReaderBody::new(&b"hello"[..]),
/// );
/// # }
/// ```
pub struct ReaderBody<R>(R);

impl<R> ReaderBody<R> {
    /// Wraps `reader` as a response body source.
    pub fn new(reader: R) -> Self {
        Self(reader)
    }
}

impl<R> StreamBody for ReaderBody<R>
where
    R: tokio::io::AsyncRead + Send + 'static,
{
    fn into_body(self) -> Body {
        // `ReaderStream` turns the reader into the `Stream<Item =
        // Result<Bytes, io::Error>>` that `Body::from_stream` consumes. This is
        // the direct translation of `io.Copy(e.Response, reader)`.
        Body::from_stream(tokio_util::io::ReaderStream::new(self.0))
    }
}

impl<S, E> StreamBody for S
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    fn into_body(self) -> Body {
        Body::from_stream(self)
    }
}

/// One-call response builders for request-level hook handlers.
///
/// The Ferrobase spelling of PocketBase's `router.Event` writers: each helper
/// builds the response, sets its status and content type, and writes it to the
/// event's response slot with Go's `net/http` semantics (the first writer wins
/// the status line and headers; later writers append their body). A handler
/// that returns without [`ChainEvent::next`](ferrobase_core::ChainEvent::next)
/// stops the chain before the endpoint's default body.
///
/// Implemented blanketly for every [`ResponseSlot`] — the record, collection,
/// batch, settings, auth, file and realtime request events — including
/// dynamically sized event types. PocketBase embeds `*router.Event` in every
/// request event, so the request a writer needs (for `e.FileFS`'s conditional
/// and range negotiation) comes from
/// [`ferrobase_core::events::ResponseSlot::request_snapshot`], not from a
/// second Ferrobase-only trait.
pub trait HookResponseExt: ResponseSlot {
    /// Answers the request with `body` serialized as JSON and `status`.
    ///
    /// PocketBase: `e.JSON` (`tools/router/event.go:191`). The response
    /// carries `Content-Type: application/json`.
    ///
    /// Serialization runs before anything is stored, so a failing
    /// `serde::Serialize` returns the error and leaves the event unanswered —
    /// the handler can then return its own error. This is Go's contract for
    /// `e.JSON`; unlike the router, which has already written the status line
    /// by then, Ferrobase never writes a half response.
    ///
    /// ```
    /// # use axum::http::StatusCode;
    /// # use ferrobase_api::HookResponseExt;
    /// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
    /// event
    ///     .set_json(StatusCode::OK, serde_json::json!({"ok": true}))
    ///     .expect("the payload serializes");
    /// # }
    /// ```
    fn set_json(
        &mut self,
        status: StatusCode,
        body: impl serde::Serialize,
    ) -> Result<(), serde_json::Error>;

    /// Answers the request with `body` as plain text and `status`.
    ///
    /// PocketBase: `e.String` (`tools/router/event.go:166`). The response
    /// carries `Content-Type: text/plain; charset=utf-8`.
    ///
    /// ```
    /// # use axum::http::StatusCode;
    /// # use ferrobase_api::HookResponseExt;
    /// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
    /// event.set_text(StatusCode::BAD_REQUEST, "nope");
    /// # }
    /// ```
    fn set_text(&mut self, status: StatusCode, body: impl Into<String>);

    /// Answers the request with `html` and `status`.
    ///
    /// PocketBase: `e.HTML` (`tools/router/event.go:174`). The response
    /// carries `Content-Type: text/html; charset=utf-8`.
    ///
    /// ```
    /// # use axum::http::StatusCode;
    /// # use ferrobase_api::HookResponseExt;
    /// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
    /// event.set_html(StatusCode::OK, "<h1>hi</h1>");
    /// # }
    /// ```
    fn set_html(&mut self, status: StatusCode, html: impl Into<String>);

    /// Answers the request with `value` serialized as XML and `status`.
    ///
    /// PocketBase: `e.XML` (`tools/router/event.go:221-227`). The response
    /// carries `Content-Type: application/xml; charset=utf-8` and starts with
    /// Go's `xml.Header` (`<?xml version="1.0" encoding="UTF-8"?>\n`), then the
    /// element tree [`crate::hook_xml::to_xml`] builds with Go's
    /// `encoding/xml` byte semantics: struct fields become child elements,
    /// `@`-prefixed field names become attributes of the enclosing element,
    /// `Option::None` is omitted (Go's `omitempty`), sequences repeat the
    /// element, map keys are sorted, and text/numbers/bools use Go's escaping
    /// and spelling.
    ///
    /// `root` names the root element. Go takes that name from the marshaled
    /// type's name; Rust has no type-name reflection, so it is an explicit
    /// argument. That is the single difference from a Go `xml.Marshal` of an
    /// equivalent struct.
    ///
    /// The payload is serialized before anything is stored, so a failing
    /// `serde::Serialize` — or a non-scalar value behind an `@`-prefixed
    /// field — returns the error and leaves the event unanswered.
    ///
    /// ```
    /// # use axum::http::StatusCode;
    /// # use ferrobase_api::HookResponseExt;
    /// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
    /// event
    ///     .set_xml(StatusCode::OK, "response", &serde_json::json!({"ok": true}))
    ///     .expect("the payload serializes");
    /// # }
    /// ```
    fn set_xml(
        &mut self,
        status: StatusCode,
        root: &str,
        value: &impl serde::Serialize,
    ) -> Result<(), crate::hook_xml::XmlError>;

    /// Answers the request with an opaque `bytes` payload and `status`.
    ///
    /// PocketBase: `e.Blob` (`tools/router/event.go:239`). `content_type` is
    /// used verbatim, matching `e.Blob`.
    ///
    /// ```
    /// # use axum::http::StatusCode;
    /// # use ferrobase_api::HookResponseExt;
    /// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
    /// event.set_blob(StatusCode::OK, "image/png", b"\x89PNG\r\n".to_vec());
    /// # }
    /// ```
    fn set_blob(
        &mut self,
        status: StatusCode,
        content_type: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    );

    /// Answers the request by streaming `body` with `status`.
    ///
    /// PocketBase: `e.Stream(status, contentType, reader)` copies an
    /// `io.Reader` into the response (`tools/router/event.go:231`).
    /// `content_type` is used verbatim, matching `e.Stream`'s
    /// `Header().Set`.
    ///
    /// The body source is any [`StreamBody`]: an `AsyncRead` wrapped in
    /// [`ReaderBody`] (Go's `io.Reader`), or a
    /// [`futures_util::Stream`] of `Result<Bytes, E>` chunks passed directly.
    /// This is the single Ferrobase entry point for `e.Stream`
    /// (the former `set_stream_stream` split has been removed).
    ///
    /// ```
    /// # use axum::http::StatusCode;
    /// # use ferrobase_api::HookResponseExt;
    /// # use ferrobase_api::hook_response::ReaderBody;
    /// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
    /// // An `AsyncRead` source: a file, a socket, an in-memory reader, ...
    /// event.set_stream(StatusCode::OK, "text/plain", ReaderBody::new(&b"hello"[..]));
    ///
    /// // A caller that already owns a chunk stream passes it directly.
    /// let chunks = futures_util::stream::iter([
    ///     Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"hello ")),
    ///     Ok(axum::body::Bytes::from_static(b"world")),
    /// ]);
    /// event.set_stream(StatusCode::OK, "text/plain", chunks);
    /// # }
    /// ```
    fn set_stream(
        &mut self,
        status: StatusCode,
        content_type: impl Into<String>,
        body: impl StreamBody,
    );

    /// Answers the request with the file at `path`.
    ///
    /// PocketBase: `e.FileFS` (`tools/router/event.go:249`), the helper a
    /// handler uses to serve a file from a filesystem. Like the Go signature,
    /// this takes **no status**: `http.ServeContent` answers `200 OK` for a
    /// full representation (and the negotiated `206`/`304`/`412`/`416` for
    /// conditional, range and error outcomes). Use
    /// [`set_file_with_status`](HookResponseExt::set_file_with_status) only if
    /// you want Ferrobase's status extension.
    ///
    /// `e.FileFS` opens the file (a directory falls back to its `index.html`)
    /// and hands it to `http.ServeContent`; this helper runs the same
    /// negotiation through `crate::files::plan_content` — the plan the
    /// `/api/files` handler uses — against the event's request snapshot
    /// (PocketBase's `e.Request`):
    ///
    /// * `If-Match`/`If-Unmodified-Since` answer `412`, `If-None-Match: *`/
    ///   `If-Modified-Since` answer `304` (`Last-Modified` kept, no
    ///   `Content-Type`/`Content-Length`),
    /// * `Range` answers `206 Partial Content` with `Content-Range`, multiple
    ///   ranges answer `multipart/byteranges`, an unsatisfiable range answers
    ///   `416` and `If-Range` is honored; every successful response carries
    ///   `Accept-Ranges: bytes`,
    /// * `Content-Type` is the extension's mime type (text types get Go's
    ///   `; charset=utf-8` suffix) or, for an unknown extension, Go's
    ///   `detect_content_type` heuristic over the first 512 bytes,
    /// * `Content-Length` and `Last-Modified` describe the served bytes,
    /// * the response keeps the PocketBase-style `Content-Disposition`
    ///   (`inline` for the serve-inline media types, `attachment` otherwise),
    /// * a missing file — or a directory without an `index.html` — stores
    ///   PocketBase's `ErrFileNotFound` answer (`404` `File not found.`),
    ///   skipping the handler's default logic just as PocketBase's returned
    ///   error does.
    ///
    /// The file is read synchronously and in full (this helper is meant for
    /// small assets). An I/O error other than "not found" leaves the event
    /// unanswered, so the handler can return its own error. Unlike the stored
    /// file handler, no `Cache-Control`/CSP header is added: `e.FileFS` does
    /// not send them.
    ///
    /// ```
    /// # use ferrobase_api::HookResponseExt;
    /// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
    /// event
    ///     .set_file("/etc/hostname")
    ///     .expect("the file is readable");
    /// # }
    /// ```
    fn set_file(&mut self, path: impl AsRef<Path>) -> std::io::Result<()>;

    /// Answers the request with the file at `path` and a caller-chosen
    /// `status`.
    ///
    /// # Ferrobase extension
    ///
    /// PocketBase's `e.FileFS` (`tools/router/event.go:249`) has **no** status
    /// parameter: the handler serves the file and `http.ServeContent` decides
    /// the status (`200` for a full representation). This helper is a
    /// Ferrobase-only extension for the cases the Go API cannot express; use
    /// [`set_file`](HookResponseExt::set_file) for parity. The status applies
    /// only to the full-representation outcome — a `Range` still answers
    /// `206`, a precondition still answers `304`/`412`, and an unsatisfiable
    /// range still answers `416`, because those statuses are what
    /// `http.ServeContent` negotiates.
    ///
    /// Everything else is identical to [`set_file`](HookResponseExt::set_file).
    fn set_file_with_status(
        &mut self,
        status: StatusCode,
        path: impl AsRef<Path>,
    ) -> std::io::Result<()>;

    /// Answers the request with `status` and no body.
    ///
    /// PocketBase: `e.NoContent` (`tools/router/event.go:287`). No
    /// `Content-Type` is set, matching `e.NoContent`, which only writes the
    /// status line.
    ///
    /// ```
    /// # use axum::http::StatusCode;
    /// # use ferrobase_api::HookResponseExt;
    /// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
    /// event.set_no_content(StatusCode::NO_CONTENT);
    /// # }
    /// ```
    fn set_no_content(&mut self, status: StatusCode);

    /// Answers the request with a redirect to `location`.
    ///
    /// PocketBase: `e.Redirect` (`tools/router/event.go:294`). The status must
    /// be in the `300`–`399` range; the body is empty and only `Location` is
    /// set. An out-of-range status or an invalid header value returns
    /// [`InvalidRedirect`] and leaves the event unanswered.
    ///
    /// ```
    /// # use axum::http::StatusCode;
    /// # use ferrobase_api::HookResponseExt;
    /// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
    /// event
    ///     .set_redirect(StatusCode::FOUND, "/login")
    ///     .expect("302 is a redirect");
    /// # }
    /// ```
    fn set_redirect(
        &mut self,
        status: StatusCode,
        location: impl Into<String>,
    ) -> Result<(), InvalidRedirect>;
}

/// Read-only access to a response a hook handler already wrote.
///
/// PocketBase's `e.Written()` tells a handler that the response is already on
/// the wire, and the embedded `http.ResponseWriter` lets it read the status and
/// headers back. Ferrobase's core keeps the response in an opaque slot (see
/// [`ferrobase_core::events::HookResponse`]) because it cannot name an axum
/// type, so the read accessors live here, in the API layer that owns the
/// concrete `axum::response::Response`.
///
/// The trait is implemented for [`HookResponse`] itself, so a handler writes:
///
/// ```no_run
/// use axum::http::StatusCode;
/// use ferrobase_api::HookResponseExt;
/// use ferrobase_api::hook_response::HookResponseRead;
/// use ferrobase_core::events::ResponseSlot;
///
/// # fn answer(event: &mut ferrobase_core::RecordRequestEvent) {
/// event.set_text(StatusCode::IM_A_TEAPOT, "written");
/// assert!(event.written());
/// let response = event.response().expect("just written");
/// assert_eq!(response.status(), Some(StatusCode::IM_A_TEAPOT));
/// assert_eq!(response.body_bytes().as_deref(), Some(&b"written"[..]));
/// # }
/// ```
///
/// # Reading does not consume
///
/// [`ResponseSlot::response`] (and therefore this trait) only borrows the slot.
/// The endpoint still takes the response out after the chain returns and
/// returns it, so a handler that inspects its own answer does not change what
/// the client receives.
///
/// # `None` means "not an API response"
///
/// The slot is an `Any`, so a plugin may store a value that is not an
/// `axum::response::Response` through an event's inherent `set_response`. All
/// accessors then return `None` (and [`view`](Self::view) too) instead of
/// panicking — the same "ignore the malformed slot" choice the consuming
/// `response_override` helper makes. In normal use the slot only holds a
/// response the API itself wrote, so `Some` is the documented result.
pub trait HookResponseRead {
    /// The status of the written response (PocketBase's `e.Status()`,
    /// `tools/router/event.go:60`).
    #[must_use]
    fn status(&self) -> Option<StatusCode>;

    /// A copy of the response headers, repeated values included.
    ///
    /// Use [`view`](Self::view) to borrow the `HeaderMap` instead of cloning
    /// it.
    #[must_use]
    fn headers(&self) -> Option<HeaderMap>;

    /// The buffered response body, when the writer kept a copy.
    ///
    /// Buffered writers — [`HookResponseExt::set_json`],
    /// [`HookResponseExt::set_text`], [`HookResponseExt::set_html`],
    /// [`HookResponseExt::set_xml`], [`HookResponseExt::set_blob`],
    /// [`HookResponseExt::set_no_content`] and
    /// [`HookResponseExt::set_redirect`] — keep their bytes, so this returns
    /// them. Streaming writers ([`HookResponseExt::set_stream`],
    /// [`HookResponseExt::set_file`]) hand the body to axum as a stream and
    /// cannot be read back, so this returns `None`. A response stored by hand
    /// through an event's inherent `set_response` returns `None` for the same
    /// reason: only its status and headers are readable.
    ///
    /// `Bytes` is cheap to clone (refcounted), so a handler may keep the
    /// snapshot after the response is consumed.
    #[must_use]
    fn body_bytes(&self) -> Option<Bytes>;

    /// Borrows the whole response under its lock.
    ///
    /// The guard dereferences to [`axum::response::Response`], so exact
    /// references (`view.headers()`, `view.status()`) do not pay for a clone.
    /// The lock is held for the guard's lifetime; the consuming path takes the
    /// same lock once, after the chain returns.
    #[must_use]
    fn view(&self) -> Option<HookResponseView<'_>>;
}

/// The locked borrow returned by [`HookResponseRead::view`].
///
/// Dereferences to [`axum::response::Response`], so the response's own
/// `status`/`headers`/`body` accessors are available through it.
pub struct HookResponseView<'a> {
    guard: std::sync::MutexGuard<'a, Response>,
}

impl std::ops::Deref for HookResponseView<'_> {
    type Target = Response;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

/// The buffered copy of a response body, stored in the response's extensions.
///
/// The response keeps its real (possibly streamed) body; this extension only
/// answers [`HookResponseRead::body_bytes`] for the writers that build the body
/// from bytes. The consuming [`crate::hook_errors::response_override`] returns
/// the response with the extension untouched, so the extension costs nothing on
/// the response path.
#[derive(Clone)]
struct BufferedBody(Bytes);

impl HookResponseRead for HookResponse {
    fn status(&self) -> Option<StatusCode> {
        self.view().map(|view| view.status())
    }

    fn headers(&self) -> Option<HeaderMap> {
        self.view().map(|view| view.headers().clone())
    }

    fn body_bytes(&self) -> Option<Bytes> {
        let view = self.view()?;
        view.extensions()
            .get::<BufferedBody>()
            .map(|body| body.0.clone())
    }

    fn view(&self) -> Option<HookResponseView<'_>> {
        // The slot always holds `Mutex<axum::response::Response>` for values the
        // API wrote; the wrapping is documented on `store` and unwrapped by
        // `hook_errors::response_override`.
        let slot = self.downcast_ref::<std::sync::Mutex<Response>>()?;
        let guard = slot.lock().ok()?;
        Some(HookResponseView { guard })
    }
}

/// Builds a response with an explicit content type.
///
/// `content_type` is caller-supplied (a constant for the fixed writers, the
/// helper argument for the blob/stream/file writers) and `status` is already
/// validated by its constructor, so a failure here is an internal invariant
/// violation, not handler input.
fn response(status: StatusCode, content_type: impl AsRef<str>, body: impl Into<Body>) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type.as_ref())
        .body(body.into())
        .expect("a StatusCode and a valid content type always build a valid response")
}

/// The file `e.FileFS` serves for a directory (`tools/router/event.go:26`).
const INDEX_PAGE: &str = "index.html";

/// The request headers of the event's request snapshot, in axum's shape.
///
/// Every captured header line is appended, so a repeated header keeps Go's
/// `http.Header` shape (`map[string][]string`) instead of only the first value.
/// The negotiation reads the first value per name, exactly like Go's
/// `Header.Get`, so the extra lines never change a decision.
fn request_headers(request: Option<&RequestContext>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let Some(request) = request else {
        return headers;
    };
    for name in request.headers().keys() {
        for value in request.header_values(name) {
            let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) else {
                continue;
            };
            headers.append(name, value);
        }
    }
    headers
}

/// Rebuilds the request shape [`plan_content`] reads (method and headers) from
/// an event's request snapshot.
///
/// The plan only looks at the method (`HEAD` gating) and the headers
/// (`If-*`/`Range`), so an empty body is enough; the snapshot never carries the
/// raw axum request.
fn snapshot_request(request: Option<&RequestContext>) -> HttpRequest {
    let method = request
        .and_then(|request| Method::from_bytes(request.method().as_bytes()).ok())
        .unwrap_or(Method::GET);
    let mut snapshot = HttpRequest::new(Body::empty());
    *snapshot.method_mut() = method;
    *snapshot.headers_mut() = request_headers(request);
    snapshot
}

/// Serves `path` the way `e.FileFS` + `http.ServeContent` does
/// (`tools/router/event.go:249-282`).
///
/// `base_status` is the caller's status for a full (non-ranged) response;
/// conditional, range and error outcomes keep the status Go's negotiation
/// produces. A missing file, or a directory without an `index.html`, answers
/// `ErrFileNotFound`'s HTTP rendering (`404` `File not found.`); any other I/O
/// error is returned so the handler can decide.
///
/// The negotiation itself is [`plan_content`] — the same function the
/// `/api/files` and backup handlers use — so the two response paths cannot
/// drift. Only the file-specific parts live here: resolving the path, reading
/// the bytes and sniffing the content type.
fn serve_file(
    base_status: StatusCode,
    path: &Path,
    request: Option<&RequestContext>,
) -> std::io::Result<Response> {
    let Some((path, metadata)) = resolve_file(path)? else {
        return Ok(ApiError::file_not_found().into_response());
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(ApiError::file_not_found().into_response());
        }
        Err(error) => return Err(error),
    };
    let content_type = file_content_type(&path, &bytes[..bytes.len().min(SNIFF_LEN)]);
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let content = ServedContent {
        size: bytes.len() as u64,
        content_disposition: ferrobase_files::mime::content_disposition(
            &filename,
            false,
            &content_type,
        ),
        content_type,
        modified: metadata.modified().ok().map(DateTime::<Utc>::from),
    };
    let request = snapshot_request(request);
    let plan = plan_content(&request, content);
    let body = plan
        .needs_body()
        .then(|| ServedBody::Bytes(Bytes::from(bytes)));
    let mut response = plan.finish(body);

    // `plan_content` is shared with PocketBase's stored-file handler, whose
    // `Serve` sets these before `http.ServeContent`. `e.FileFS` does not, so
    // strip them to keep the helper's header set identical to Go's.
    response.headers_mut().remove(header::CACHE_CONTROL);
    response
        .headers_mut()
        .remove(HeaderName::from_static("content-security-policy"));

    // `plan_content` answers a full representation with `200 OK`; the
    // (Ferrobase-only) custom status replaces exactly that outcome. Ranged and
    // conditional responses keep the statuses Go negotiates.
    if response.status() == StatusCode::OK {
        *response.status_mut() = base_status;
    }
    Ok(response)
}

/// Resolves `path` like `e.FileFS`: a directory is replaced by its
/// `index.html`, and a missing path answers `None` (`ErrFileNotFound`).
fn resolve_file(path: &Path) -> std::io::Result<Option<(std::path::PathBuf, std::fs::Metadata)>> {
    let index = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => path.join(INDEX_PAGE),
        Ok(metadata) => return Ok(Some((path.to_path_buf(), metadata))),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match std::fs::metadata(&index) {
        Ok(metadata) => Ok(Some((index, metadata))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Guesses a file's content type the way Go's `http.ServeContent` does for
/// `e.FileFS`: the extension's mime type, with a `charset=utf-8` suffix for
/// text types; when the extension is unknown, Go's [`detect_content_type`]
/// heuristic over `sniff` (the first 512 bytes) decides.
fn file_content_type(path: &Path, sniff: &[u8]) -> String {
    if let Some(content_type) = mime_guess::from_path(path).first_raw() {
        if content_type.starts_with("text/") && !content_type.contains("charset") {
            return format!("{content_type}; charset=utf-8");
        }
        return content_type.to_owned();
    }
    detect_content_type(sniff).to_owned()
}

/// The number of leading bytes Go's `DetectContentType` inspects
/// (`net/http/sniff.go`'s `sniffLen`).
const SNIFF_LEN: usize = 512;

/// Go's `net/http.DetectContentType` (`net/http/sniff.go`).
///
/// The WHATWG MIME-sniffing algorithm Go uses: the first matching signature in
/// [`SNIFF_SIGNATURES`] wins, and `application/octet-stream` is the fallback.
/// [`file_content_type`] calls it exactly where Go's `http.ServeContent` does —
/// when the served file's extension has no known mime type — so `set_file`
/// classifies an extensionless or unknown-extension file the same way
/// PocketBase does.
pub(crate) fn detect_content_type(data: &[u8]) -> &'static str {
    let data = &data[..data.len().min(SNIFF_LEN)];

    // Index of the first non-whitespace byte, the anchor several signatures
    // match from.
    let first_non_ws = data
        .iter()
        .position(|byte| !is_whitespace(*byte))
        .unwrap_or(data.len());

    for signature in SNIFF_SIGNATURES {
        if let Some(content_type) = signature.matches(data, first_non_ws) {
            return content_type;
        }
    }
    "application/octet-stream"
}

/// One `sniff.go` signature (`exactSig`, `maskedSig`, `htmlSig`, `mp4Sig` or
/// `textSig`), in Go's table order.
enum SniffSignature {
    /// A byte prefix that must match exactly.
    Exact {
        pattern: &'static [u8],
        content_type: &'static str,
    },
    /// A masked pattern: `data[i] & mask[i] == pattern[i]`.
    Masked {
        mask: &'static [u8],
        pattern: &'static [u8],
        skip_whitespace: bool,
        content_type: &'static str,
    },
    /// A case-insensitive tag prefix, followed by a tag-terminating byte.
    Html(&'static [u8]),
    /// The ISO base media file format's `ftyp` box (`mp4Sig`).
    Mp4,
    /// The final text-vs-binary heuristic (`textSig`).
    Text,
}

impl SniffSignature {
    /// `sniffSig.match`: the mime type when this signature matches `data`.
    fn matches(&self, data: &[u8], first_non_ws: usize) -> Option<&'static str> {
        match self {
            SniffSignature::Exact {
                pattern,
                content_type,
            } => data.starts_with(pattern).then_some(*content_type),
            SniffSignature::Masked {
                mask,
                pattern,
                skip_whitespace,
                content_type,
            } => {
                if mask.len() != pattern.len() {
                    return None;
                }
                let data = if *skip_whitespace {
                    &data[first_non_ws..]
                } else {
                    data
                };
                if data.len() < pattern.len() {
                    return None;
                }
                for (index, (&expected, &mask)) in pattern.iter().zip(mask.iter()).enumerate() {
                    if data[index] & mask != expected {
                        return None;
                    }
                }
                Some(*content_type)
            }
            SniffSignature::Html(prefix) => {
                let data = &data[first_non_ws..];
                if data.len() < prefix.len() + 1 {
                    return None;
                }
                if !data[..prefix.len()].eq_ignore_ascii_case(prefix) {
                    return None;
                }
                // The next byte must be a tag-terminating byte (0xTT).
                is_tag_terminator(data[prefix.len()]).then_some("text/html; charset=utf-8")
            }
            SniffSignature::Mp4 => {
                // https://mimesniff.spec.whatwg.org/#signature-for-mp4
                if data.len() < 12 {
                    return None;
                }
                let box_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
                if data.len() < box_size || !box_size.is_multiple_of(4) {
                    return None;
                }
                if &data[4..8] != b"ftyp" {
                    return None;
                }
                let mut offset = 8;
                while offset < box_size {
                    if offset == 12 {
                        // The version number of the "major brand" is skipped.
                        offset += 4;
                        continue;
                    }
                    if &data[offset..offset + 3] == b"mp4" {
                        return Some("video/mp4");
                    }
                    offset += 4;
                }
                None
            }
            SniffSignature::Text => {
                // Section 5, step 4 of the spec: any C0 control byte other than
                // the whitespace set means binary.
                for &byte in &data[first_non_ws..] {
                    if matches!(
                        byte,
                        0x00..=0x08 | 0x0b | 0x0e..=0x1a | 0x1c..=0x1f
                    ) {
                        return None;
                    }
                }
                Some("text/plain; charset=utf-8")
            }
        }
    }
}

/// Whether `byte` is one of the spec's whitespace bytes (0xWS).
fn is_whitespace(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

/// Whether `byte` is a tag-terminating byte (0xTT).
fn is_tag_terminator(byte: u8) -> bool {
    matches!(byte, b' ' | b'>')
}

/// `sniff.go`'s `sniffSignatures`, in its original order.
///
/// The order is part of the contract: `textSig` must stay last, and the
/// MP4/AVI/WAVE masked signatures must keep the WHATWG-mandated ordering.
const SNIFF_SIGNATURES: &[SniffSignature] = &[
    SniffSignature::Html(b"<!DOCTYPE HTML"),
    SniffSignature::Html(b"<HTML"),
    SniffSignature::Html(b"<HEAD"),
    SniffSignature::Html(b"<SCRIPT"),
    SniffSignature::Html(b"<IFRAME"),
    SniffSignature::Html(b"<H1"),
    SniffSignature::Html(b"<DIV"),
    SniffSignature::Html(b"<FONT"),
    SniffSignature::Html(b"<TABLE"),
    SniffSignature::Html(b"<A"),
    SniffSignature::Html(b"<STYLE"),
    SniffSignature::Html(b"<TITLE"),
    SniffSignature::Html(b"<B"),
    SniffSignature::Html(b"<BODY"),
    SniffSignature::Html(b"<BR"),
    SniffSignature::Html(b"<P"),
    SniffSignature::Html(b"<!--"),
    SniffSignature::Masked {
        mask: b"\xff\xff\xff\xff\xff",
        pattern: b"<?xml",
        skip_whitespace: true,
        content_type: "text/xml; charset=utf-8",
    },
    SniffSignature::Exact {
        pattern: b"%PDF-",
        content_type: "application/pdf",
    },
    SniffSignature::Exact {
        pattern: b"%!PS-Adobe-",
        content_type: "application/postscript",
    },
    // UTF BOMs.
    SniffSignature::Masked {
        mask: b"\xff\xff\x00\x00",
        pattern: b"\xfe\xff\x00\x00",
        skip_whitespace: false,
        content_type: "text/plain; charset=utf-16be",
    },
    SniffSignature::Masked {
        mask: b"\xff\xff\x00\x00",
        pattern: b"\xff\xfe\x00\x00",
        skip_whitespace: false,
        content_type: "text/plain; charset=utf-16le",
    },
    SniffSignature::Masked {
        mask: b"\xff\xff\xff\x00",
        pattern: b"\xef\xbb\xbf\x00",
        skip_whitespace: false,
        content_type: "text/plain; charset=utf-8",
    },
    // Image types.
    SniffSignature::Exact {
        pattern: b"\x00\x00\x01\x00",
        content_type: "image/x-icon",
    },
    SniffSignature::Exact {
        pattern: b"\x00\x00\x02\x00",
        content_type: "image/x-icon",
    },
    SniffSignature::Exact {
        pattern: b"BM",
        content_type: "image/bmp",
    },
    SniffSignature::Exact {
        pattern: b"GIF87a",
        content_type: "image/gif",
    },
    SniffSignature::Exact {
        pattern: b"GIF89a",
        content_type: "image/gif",
    },
    SniffSignature::Masked {
        mask: b"\xff\xff\xff\xff\x00\x00\x00\x00\xff\xff\xff\xff\xff\xff",
        pattern: b"RIFF\x00\x00\x00\x00WEBPVP",
        skip_whitespace: false,
        content_type: "image/webp",
    },
    SniffSignature::Exact {
        pattern: b"\x89PNG\x0d\x0a\x1a\x0a",
        content_type: "image/png",
    },
    SniffSignature::Exact {
        pattern: b"\xff\xd8\xff",
        content_type: "image/jpeg",
    },
    // Audio and video types.
    SniffSignature::Masked {
        mask: b"\xff\xff\xff\xff\x00\x00\x00\x00\xff\xff\xff\xff",
        pattern: b"FORM\x00\x00\x00\x00AIFF",
        skip_whitespace: false,
        content_type: "audio/aiff",
    },
    SniffSignature::Masked {
        mask: b"\xff\xff\xff",
        pattern: b"ID3",
        skip_whitespace: false,
        content_type: "audio/mpeg",
    },
    SniffSignature::Masked {
        mask: b"\xff\xff\xff\xff\xff",
        pattern: b"OggS\x00",
        skip_whitespace: false,
        content_type: "application/ogg",
    },
    SniffSignature::Masked {
        mask: b"\xff\xff\xff\xff\xff\xff\xff\xff",
        pattern: b"MThd\x00\x00\x00\x06",
        skip_whitespace: false,
        content_type: "audio/midi",
    },
    SniffSignature::Masked {
        mask: b"\xff\xff\xff\xff\x00\x00\x00\x00\xff\xff\xff\xff",
        pattern: b"RIFF\x00\x00\x00\x00AVI ",
        skip_whitespace: false,
        content_type: "video/avi",
    },
    SniffSignature::Masked {
        mask: b"\xff\xff\xff\xff\x00\x00\x00\x00\xff\xff\xff\xff",
        pattern: b"RIFF\x00\x00\x00\x00WAVE",
        skip_whitespace: false,
        content_type: "audio/wave",
    },
    SniffSignature::Mp4,
    SniffSignature::Exact {
        pattern: b"\x1a\x45\xdf\xa3",
        content_type: "video/webm",
    },
    // Font types.
    SniffSignature::Masked {
        // 34 NULL bytes followed by "LP".
        pattern: b"\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00LP",
        // 34 NULL bytes followed by two wildcard bytes.
        mask: b"\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xff\xff",
        skip_whitespace: false,
        content_type: "application/vnd.ms-fontobject",
    },
    SniffSignature::Exact {
        pattern: b"\x00\x01\x00\x00",
        content_type: "font/ttf",
    },
    SniffSignature::Exact {
        pattern: b"OTTO",
        content_type: "font/otf",
    },
    SniffSignature::Exact {
        pattern: b"ttcf",
        content_type: "font/collection",
    },
    SniffSignature::Exact {
        pattern: b"wOFF",
        content_type: "font/woff",
    },
    SniffSignature::Exact {
        pattern: b"wOF2",
        content_type: "font/woff2",
    },
    // Archive types.
    SniffSignature::Exact {
        pattern: b"\x1f\x8b\x08",
        content_type: "application/x-gzip",
    },
    SniffSignature::Exact {
        pattern: b"PK\x03\x04",
        content_type: "application/zip",
    },
    // RAR Labs' definition, as in Go (`https://www.rarlab.com/technote.htm`).
    SniffSignature::Exact {
        pattern: b"Rar!\x1a\x07\x00",
        content_type: "application/x-rar-compressed",
    },
    SniffSignature::Exact {
        pattern: b"Rar!\x1a\x07\x01\x00",
        content_type: "application/x-rar-compressed",
    },
    SniffSignature::Exact {
        pattern: b"\x00asm",
        content_type: "application/wasm",
    },
    // Must stay last.
    SniffSignature::Text,
];

/// Stores the built response in an event's opaque slot.
///
/// The slot is [`HookResponse`], which must stay `Send + Sync` even though
/// `axum`'s `Body` is not `Sync`; the response is therefore wrapped in a
/// `Mutex`. [`crate::hook_errors::response_override`] knows that wrapper and
/// downcasts it back, so this function is the single place the wrapping
/// happens.
///
/// `buffered_body` is the copy [`HookResponseRead::body_bytes`] can hand back
/// while the handler still sees the response: `Some` for the writers that build
/// the body from bytes, `None` for the streaming ones. It is stored in the
/// response's extensions, so the response's own body is untouched.
///
/// # A later write appends its body
///
/// This is Go's `net/http` writer, not a replace: the first write commits the
/// status line and the headers, and a later write appends its body after the
/// first one (the request-level equivalent of several `ResponseWriter.Write`
/// calls). So two helpers in one handler, two handlers in one chain, and a
/// handler followed by the endpoint's default body all merge instead of
/// clobbering each other.
///
/// The append needs the first body to be readable bytes: a response written by
/// a streaming helper ([`HookResponseExt::set_stream`],
/// [`HookResponseExt::set_file`]) or stored by hand carries a stream instead of
/// a buffered copy, and streams cannot be concatenated after the fact. In that
/// case the first response — body included — is kept and the later body is
/// dropped (see the module-level "Write semantics" note).
///
/// A first status that forbids a body (`1xx`/`204`/`304`) is the other
/// exception: Go drops the later `Write` bytes, so the first status/headers are
/// kept and the merged body is empty (see [`append_body`]).
fn store<T: ResponseSlot + ?Sized>(
    event: &mut T,
    mut response: Response,
    buffered_body: Option<Bytes>,
) {
    if let Some(body) = buffered_body {
        response.extensions_mut().insert(BufferedBody(body));
    }
    if let Some(existing) = event.response().cloned() {
        let Some(slot) = existing.downcast_ref::<std::sync::Mutex<Response>>() else {
            // A value that is not an API response (a plugin wrote through an
            // event's inherent `set_response`): keep the first write, drop the
            // later body — the same degradation as a streamed first response.
            return;
        };
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Swap the first response out (a placeholder keeps the slot valid while
        // the merge runs) and write the merged one back into the same slot.
        let first = std::mem::replace(&mut *guard, Response::new(Body::empty()));
        *guard = append_body(first, response);
        return;
    }
    let slot: HookResponse = std::sync::Arc::new(std::sync::Mutex::new(response));
    ResponseSlot::set_response(event, slot);
}

/// Combines a response a handler wrote with the endpoint's default-body
/// response, in Go's `net/http` order (first status/headers, appended body).
///
/// Endpoints whose default body writes its answer *after* `e.Next()` (the
/// record/auth chains, the file token/download tails and the realtime tails)
/// call this instead of letting one response replace the other. `None` means
/// that side wrote nothing:
///
/// * both: the handler's status/headers are kept and the default body is
///   appended ([`append_body`]) — unless that status forbids a body (`1xx`,
///   `204`, `304`), in which case both bodies are dropped and the response is
///   body-less, Go's `bodyAllowedForStatus`;
/// * only the handler's: returned unchanged (the default body was skipped);
/// * only the default's: returned unchanged (no handler answered);
/// * neither: `None`, and the caller answers the un-written `200 OK`.
pub(crate) fn merge_default_response(
    hook_response: Option<Response>,
    default_response: Option<Response>,
) -> Option<Response> {
    match (hook_response, default_response) {
        (Some(first), Some(default)) => Some(append_body(first, default)),
        (Some(first), None) => Some(first),
        (None, default) => default,
    }
}

/// Appends `appended`'s body after `first`'s, keeping the first status and
/// headers (Go's `net/http`: one status line per response and later writes are
/// the body).
///
/// `first`'s body must be readable bytes (the writers cache those in
/// [`BufferedBody`]). A streamed or hand-built `first` has no readable body, so
/// it is returned untouched and `appended`'s body is dropped.
///
/// A first status that forbids a body has the stronger rule: Go's
/// `bodyAllowedForStatus` (`net/http/transfer.go:461`) rejects every later
/// `Write`, so neither the first bytes nor the appended body reach the client.
/// The response keeps the first status and the headers Go does not suppress
/// ([`without_body`]).
fn append_body(first: Response, appended: Response) -> Response {
    if !body_allowed_for_status(first.status()) {
        return without_body(first);
    }
    let Some(head) = first
        .extensions()
        .get::<BufferedBody>()
        .map(|body| body.0.clone())
    else {
        return first;
    };
    let appended_bytes = appended
        .extensions()
        .get::<BufferedBody>()
        .map(|body| body.0.clone());
    let (mut parts, _first_body) = first.into_parts();
    parts.extensions.remove::<BufferedBody>();
    // The merged body is not the size the first writer described; a buffer-body
    // `Content-Length` would truncate or over-read, so let it be recomputed.
    parts.headers.remove(header::CONTENT_LENGTH);
    let body = match appended_bytes {
        Some(appended_bytes) => {
            let mut bytes = Vec::with_capacity(head.len() + appended_bytes.len());
            bytes.extend_from_slice(&head);
            bytes.extend_from_slice(&appended_bytes);
            let bytes = Bytes::from(bytes);
            parts.extensions.insert(BufferedBody(bytes.clone()));
            Body::from(bytes)
        }
        // A streamed default body (the file download bytes, the realtime SSE
        // frames) is appended without buffering it first.
        None => chained_body(head, appended.into_body()),
    };
    Response::from_parts(parts, body)
}

/// Go's `net/http` `bodyAllowedForStatus` (`net/http/transfer.go:461`).
///
/// `1xx`, `204` and `304` responses never carry a body; `Write` after such a
/// status returns `ErrBodyNotAllowed` and the bytes are dropped. Ferrobase
/// stores bodies between writes instead of streaming them, so the rule is
/// applied at merge time.
fn body_allowed_for_status(status: StatusCode) -> bool {
    !matches!(status.as_u16(), 100..=199 | 204 | 304)
}

/// Strips the body of a response whose status forbids one, keeping the status
/// line and the headers Go does not suppress for that status.
///
/// Go's `suppressedHeaders` (`net/http/transfer.go:479`): a `304` also drops
/// `Content-Type`; every body-less status drops `Content-Length` and
/// `Transfer-Encoding`. The body is an *unknown-size* empty stream, not
/// `Body::empty()`: axum's route wrapper re-adds `Content-Length` from an exact
/// size hint, and Go sends no `Content-Length` for a body-less status.
fn without_body(mut response: Response) -> Response {
    let status = response.status();
    response.extensions_mut().remove::<BufferedBody>();
    let headers = response.headers_mut();
    if status == StatusCode::NOT_MODIFIED {
        headers.remove(header::CONTENT_TYPE);
    }
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::TRANSFER_ENCODING);
    *response.body_mut() = Body::from_stream(futures_util::stream::empty::<
        Result<Bytes, std::convert::Infallible>,
    >());
    response
}

/// A body that yields `head` and then every frame of `tail`.
fn chained_body(head: Bytes, tail: Body) -> Body {
    let head = futures_util::stream::once(async move { Ok::<Bytes, axum::Error>(head) });
    Body::from_stream(futures_util::StreamExt::chain(
        head,
        tail.into_data_stream(),
    ))
}

impl<T: ResponseSlot + ?Sized> HookResponseExt for T {
    fn set_json(
        &mut self,
        status: StatusCode,
        body: impl serde::Serialize,
    ) -> Result<(), serde_json::Error> {
        let body = Bytes::from(serde_json::to_vec(&body)?);
        store(
            self,
            response(status, JSON_CONTENT_TYPE, body.clone()),
            Some(body),
        );
        Ok(())
    }

    fn set_text(&mut self, status: StatusCode, body: impl Into<String>) {
        let body = Bytes::from(body.into().into_bytes());
        store(
            self,
            response(status, TEXT_CONTENT_TYPE, body.clone()),
            Some(body),
        );
    }

    fn set_html(&mut self, status: StatusCode, html: impl Into<String>) {
        let body = Bytes::from(html.into().into_bytes());
        store(
            self,
            response(status, HTML_CONTENT_TYPE, body.clone()),
            Some(body),
        );
    }

    fn set_xml(
        &mut self,
        status: StatusCode,
        root: &str,
        value: &impl serde::Serialize,
    ) -> Result<(), crate::hook_xml::XmlError> {
        let body = Bytes::from(crate::hook_xml::to_xml(root, value)?.into_bytes());
        store(
            self,
            response(status, XML_CONTENT_TYPE, body.clone()),
            Some(body),
        );
        Ok(())
    }

    fn set_blob(
        &mut self,
        status: StatusCode,
        content_type: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) {
        let content_type = content_type.into();
        let body = Bytes::from(bytes.into());
        store(
            self,
            response(status, &content_type, body.clone()),
            Some(body),
        );
    }

    fn set_stream(
        &mut self,
        status: StatusCode,
        content_type: impl Into<String>,
        body: impl StreamBody,
    ) {
        let content_type = content_type.into();
        store(
            self,
            response(status, &content_type, body.into_body()),
            None,
        );
    }

    fn set_file(&mut self, path: impl AsRef<Path>) -> std::io::Result<()> {
        self.set_file_with_status(StatusCode::OK, path)
    }

    fn set_file_with_status(
        &mut self,
        status: StatusCode,
        path: impl AsRef<Path>,
    ) -> std::io::Result<()> {
        let request = ResponseSlot::request_snapshot(self);
        let response = serve_file(status, path.as_ref(), request)?;
        // `serve_file` streams the bytes (and may answer 206/304/412/416), so
        // there is no single buffered body to expose through `body_bytes`.
        store(self, response, None);
        Ok(())
    }

    fn set_no_content(&mut self, status: StatusCode) {
        let response = Response::builder()
            .status(status)
            .body(Body::empty())
            .expect("a StatusCode always builds a valid empty response");
        store(self, response, Some(Bytes::new()));
    }

    fn set_redirect(
        &mut self,
        status: StatusCode,
        location: impl Into<String>,
    ) -> Result<(), InvalidRedirect> {
        if !(300..=399).contains(&status.as_u16()) {
            return Err(InvalidRedirect::Status(status));
        }
        let location =
            HeaderValue::from_str(&location.into()).map_err(|_| InvalidRedirect::Location)?;
        let response = Response::builder()
            .status(status)
            .header(header::LOCATION, location)
            .body(Body::empty())
            .expect("a validated StatusCode and Location build a valid response");
        store(self, response, Some(Bytes::new()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;
    use ferrobase_record::RequestContext;
    use ferrobase_schema::Collection;

    use super::*;
    use crate::JSON_CONTENT_TYPE;
    use crate::hook_errors::response_override;

    fn record_event() -> ferrobase_core::RecordRequestEvent {
        ferrobase_core::RecordRequestEvent::new(
            Collection::new_base("helpers"),
            None,
            None,
            RequestContext::default(),
        )
    }

    async fn take(event: &mut ferrobase_core::RecordRequestEvent) -> (StatusCode, String, Vec<u8>) {
        let response = response_override(event).expect("a stored response");
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static(""))
            .to_str()
            .expect("ascii content type")
            .to_owned();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        (status, content_type, body.to_vec())
    }

    #[tokio::test]
    async fn set_json_stores_a_json_response() {
        let mut event = record_event();
        event
            .set_json(
                StatusCode::IM_A_TEAPOT,
                serde_json::json!({"error": "teapot"}),
            )
            .expect("json body serializes");

        let (status, content_type, body) = take(&mut event).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(content_type, JSON_CONTENT_TYPE);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json body");
        assert_eq!(payload, serde_json::json!({"error": "teapot"}));
    }

    #[tokio::test]
    async fn set_text_stores_a_plain_text_response() {
        let mut event = record_event();
        event.set_text(StatusCode::PAYMENT_REQUIRED, "pay");

        let (status, content_type, body) = take(&mut event).await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
        assert_eq!(content_type, TEXT_CONTENT_TYPE);
        assert_eq!(&body[..], b"pay");
    }

    /// PocketBase's `e.Written()` / `e.Status()`: a handler can read the
    /// response it wrote and the endpoint still returns that same response.
    #[tokio::test]
    async fn a_written_response_is_readable_without_being_consumed() {
        let mut event = record_event();
        assert!(!event.written(), "nothing is written yet");

        event.set_text(StatusCode::IM_A_TEAPOT, "read me");
        assert!(event.written(), "set_text answers e.Written() with true");

        let response = event.response().expect("the response is borrowable");
        assert_eq!(response.status(), Some(StatusCode::IM_A_TEAPOT));
        assert_eq!(
            response
                .headers()
                .expect("the slot holds an axum response")
                .get(header::CONTENT_TYPE),
            Some(&HeaderValue::from_static(TEXT_CONTENT_TYPE))
        );
        assert_eq!(response.body_bytes().as_deref(), Some(&b"read me"[..]));
        let view = response.view().expect("the slot holds an axum response");
        assert_eq!(view.status(), StatusCode::IM_A_TEAPOT);
        assert_eq!(
            view.headers().get(header::CONTENT_TYPE),
            Some(&HeaderValue::from_static(TEXT_CONTENT_TYPE))
        );
        drop(view);

        // The read did not consume: the endpoint still gets the same response.
        let (status, content_type, body) = take(&mut event).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(content_type, TEXT_CONTENT_TYPE);
        assert_eq!(&body[..], b"read me");
        assert!(!event.written(), "taking the response clears the slot");
    }

    /// A response built by hand through the inherent `set_response` is readable
    /// too; only its body is unavailable because no writer buffered it.
    #[tokio::test]
    async fn a_hand_built_response_is_readable_but_keeps_no_buffered_body() {
        let mut event = record_event();
        event.set_response(
            Response::builder()
                .status(StatusCode::CREATED)
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from("streamed elsewhere"))
                .expect("hook response"),
        );

        let response = event.response().expect("the response is borrowable");
        assert_eq!(response.status(), Some(StatusCode::CREATED));
        assert_eq!(
            response.body_bytes(),
            None,
            "a hand-built response keeps no buffered copy; set_stream/set_file behave the same"
        );
    }

    /// A second write does not replace the first: it appends its body, Go's
    /// `net/http` `Write` semantics (one status line, one header map, N writes).
    #[tokio::test]
    async fn a_second_write_appends_its_body_and_keeps_the_first_status() {
        let mut event = record_event();
        event.set_text(StatusCode::IM_A_TEAPOT, "first ");
        event
            .set_json(StatusCode::CREATED, serde_json::json!({"second": true}))
            .expect("json body serializes");

        let (status, content_type, body) = take(&mut event).await;
        assert_eq!(
            status,
            StatusCode::IM_A_TEAPOT,
            "the first status line wins"
        );
        assert_eq!(
            content_type, TEXT_CONTENT_TYPE,
            "the first headers win; the later JSON content type is ignored"
        );
        assert_eq!(
            &body[..],
            b"first {\"second\":true}",
            "the later body must be appended, not replace the first"
        );
    }

    /// A streamed first response cannot be concatenated: the first response is
    /// kept (body included) and the later body is dropped, the documented
    /// degradation for `set_stream`/`set_file`.
    #[tokio::test]
    async fn a_later_write_cannot_append_to_a_streamed_response() {
        let mut event = record_event();
        event.set_stream(
            StatusCode::OK,
            "text/plain",
            ReaderBody::new(&b"streamed first"[..]),
        );
        assert!(
            event.response().expect("written").body_bytes().is_none(),
            "a streamed body keeps no readable copy"
        );
        event.set_text(StatusCode::BAD_REQUEST, "dropped");

        let (status, content_type, body) = take(&mut event).await;
        assert_eq!(status, StatusCode::OK, "the first response is kept whole");
        assert_eq!(content_type, "text/plain");
        assert_eq!(&body[..], b"streamed first");
    }

    /// A buffered first response followed by a streaming write concatenates
    /// both: the buffered head is emitted, then the stream's frames.
    #[tokio::test]
    async fn a_streaming_second_write_is_appended_after_the_buffered_first() {
        let mut event = record_event();
        event
            .set_json(StatusCode::OK, serde_json::json!({"first": true}))
            .expect("json body serializes");
        event.set_stream(StatusCode::OK, "text/plain", ReaderBody::new(&b" tail"[..]));

        let (status, content_type, body) = take(&mut event).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, JSON_CONTENT_TYPE, "first headers still win");
        assert_eq!(&body[..], br#"{"first":true} tail"#);
    }

    /// Go's `bodyAllowedForStatus`: once the first write commits a `204`, every
    /// later `Write` is rejected, so the later body never reaches the client.
    #[tokio::test]
    async fn a_no_content_first_write_drops_the_later_body() {
        let mut event = record_event();
        event
            .set_json(StatusCode::NO_CONTENT, serde_json::json!({"dropped": true}))
            .expect("json body serializes");
        event.set_text(StatusCode::OK, "default body");

        let (status, _, body) = take(&mut event).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "the first status line wins, and a 204 forbids a body"
        );
        assert!(
            body.is_empty(),
            "neither the first bytes nor the later body may be emitted: {body:?}"
        );
    }

    /// Go's `bodyAllowedForStatus` on the endpoint-default merge: a `204`/
    /// `304`/`1xx` first response answers body-less, whatever the default wrote.
    #[tokio::test]
    async fn merge_default_response_drops_the_default_for_a_bodyless_first_status() {
        for first_status in [
            StatusCode::CONTINUE,
            StatusCode::NO_CONTENT,
            StatusCode::NOT_MODIFIED,
        ] {
            let first = buffered_response(first_status, TEXT_CONTENT_TYPE, "hook");
            let default = buffered_response(StatusCode::OK, JSON_CONTENT_TYPE, "default");
            let merged =
                merge_default_response(Some(first), Some(default)).expect("both sides answered");
            assert_eq!(
                merged.status(),
                first_status,
                "the first status line wins for {first_status}"
            );
            assert!(
                merged.headers().get(header::CONTENT_LENGTH).is_none(),
                "a body-less status must not keep Content-Length ({first_status})"
            );
            if first_status == StatusCode::NOT_MODIFIED {
                assert!(
                    merged.headers().get(header::CONTENT_TYPE).is_none(),
                    "Go suppresses Content-Type for a 304"
                );
            }
            let body = axum::body::to_bytes(merged.into_body(), usize::MAX)
                .await
                .expect("response body");
            assert!(
                body.is_empty(),
                "{first_status} must emit no body, got {body:?}"
            );
        }
    }

    /// The w32 regression guard: a body-allowing first status still appends the
    /// endpoint default's body instead of replacing the handler's answer.
    #[tokio::test]
    async fn merge_default_response_appends_the_default_after_a_200_first_body() {
        let first = buffered_response(StatusCode::CREATED, TEXT_CONTENT_TYPE, "hook ");
        let default = buffered_response(StatusCode::OK, JSON_CONTENT_TYPE, "{\"default\":true}");
        let merged =
            merge_default_response(Some(first), Some(default)).expect("both sides answered");
        assert_eq!(
            merged.status(),
            StatusCode::CREATED,
            "the first status wins"
        );
        assert_eq!(
            merged.headers().get(header::CONTENT_TYPE),
            Some(&HeaderValue::from_static(TEXT_CONTENT_TYPE)),
            "the first headers win"
        );
        let body = axum::body::to_bytes(merged.into_body(), usize::MAX)
            .await
            .expect("response body");
        assert_eq!(&body[..], b"hook {\"default\":true}");
    }

    /// Builds the buffered shape [`HookResponseExt`] writers store: the body is
    /// both the real body and the [`BufferedBody`] read-back copy.
    fn buffered_response(
        status: StatusCode,
        content_type: &'static str,
        body: &'static str,
    ) -> Response {
        let bytes = Bytes::from_static(body.as_bytes());
        let mut response = response(status, content_type, bytes.clone());
        response.extensions_mut().insert(BufferedBody(bytes));
        response
    }

    #[tokio::test]
    async fn set_json_serialization_failure_returns_an_error_and_writes_nothing() {
        struct Unserializable;

        impl serde::Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("on purpose"))
            }
        }

        let mut event = record_event();
        let error = event
            .set_json(StatusCode::OK, Unserializable)
            .expect_err("serialization must fail");
        assert!(error.to_string().contains("on purpose"));
        assert!(
            response_override(&mut event).is_none(),
            "a failed set_json must not store a response"
        );
    }

    #[test]
    fn set_redirect_rejects_a_status_outside_the_redirect_range() {
        let mut event = record_event();
        let error = event
            .set_redirect(StatusCode::OK, "/nowhere")
            .expect_err("200 is not a redirect");
        assert_eq!(error, InvalidRedirect::Status(StatusCode::OK));
        assert!(
            response_override(&mut event).is_none(),
            "a rejected redirect must not store a response"
        );
    }

    /// Every vector comes from Go 1.26.4's `http.DetectContentType`, so the
    /// port is pinned to the oracle byte-for-byte. `sniff.go`'s own table order
    /// is covered: HTML, XML, PDF/PostScript, UTF BOMs, images, audio/video,
    /// fonts, archives, WASM and the final text/binary heuristic.
    #[test]
    fn detect_content_type_matches_go() {
        let cases: &[(&[u8], &str)] = &[
            (b"", "text/plain; charset=utf-8"),
            (b"hello world", "text/plain; charset=utf-8"),
            (b" \t\r\nhello", "text/plain; charset=utf-8"),
            (b"<!DOCTYPE HTML><html></html>", "text/html; charset=utf-8"),
            (
                b"  <html><body>hi</body></html>",
                "text/html; charset=utf-8",
            ),
            (b" \n<?xml version=\"1.0\"?><a/>", "text/xml; charset=utf-8"),
            (b"%PDF-1.7\n...", "application/pdf"),
            (b"%!PS-Adobe-3.0\n", "application/postscript"),
            (&[0xfe, 0xff, 0x00, 0x41], "text/plain; charset=utf-16be"),
            (&[0xff, 0xfe, 0x00, 0x41], "text/plain; charset=utf-16le"),
            (&[0xef, 0xbb, 0xbf, b'h', b'i'], "text/plain; charset=utf-8"),
            (&[0x00, 0x00, 0x01, 0x00, 0x01], "image/x-icon"),
            (b"BM1234", "image/bmp"),
            (b"GIF89a....", "image/gif"),
            (b"RIFF\x24\x00\x00\x00WEBPVP8 ", "image/webp"),
            (
                &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00],
                "image/png",
            ),
            (&[0xff, 0xd8, 0xff, 0xe0], "image/jpeg"),
            (b"FORM\x00\x00\x00\x00AIFF....", "audio/aiff"),
            (b"ID3\x04\x00", "audio/mpeg"),
            (b"OggS\x00\x02", "application/ogg"),
            (b"MThd\x00\x00\x00\x06", "audio/midi"),
            (b"RIFF\x00\x00\x00\x00AVI ", "video/avi"),
            (b"RIFF\x00\x00\x00\x00WAVEfmt ", "audio/wave"),
            (
                &[
                    0x00, 0x00, 0x00, 0x14, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0x00,
                    0x00, 0x00, 0x00, b'm', b'p', b'4', b'2',
                ],
                "video/mp4",
            ),
            (&[0x1a, 0x45, 0xdf, 0xa3, 0x01], "video/webm"),
            (
                &[0x00; 34].iter().copied().chain(*b"LP").collect::<Vec<_>>(),
                "application/vnd.ms-fontobject",
            ),
            (&[0x00, 0x01, 0x00, 0x00, 0x00], "font/ttf"),
            (b"OTTO....", "font/otf"),
            (b"ttcf\x00\x01", "font/collection"),
            (b"wOFF....", "font/woff"),
            (b"wOF2....", "font/woff2"),
            (&[0x1f, 0x8b, 0x08, 0x00], "application/x-gzip"),
            (b"PK\x03\x04....", "application/zip"),
            (b"Rar!\x1a\x07\x00..", "application/x-rar-compressed"),
            (b"Rar!\x1a\x07\x01\x00", "application/x-rar-compressed"),
            (b"\x00asm\x01\x00\x00\x00", "application/wasm"),
            (&[0x00, 0x01, 0x02, 0x03], "application/octet-stream"),
        ];
        for (data, expected) in cases {
            assert_eq!(
                detect_content_type(data),
                *expected,
                "Go's DetectContentType disagrees for {data:?}"
            );
        }
    }

    /// Go clamps the sniff window to 512 bytes and only classifies the prefix.
    #[test]
    fn detect_content_type_only_reads_the_first_512_bytes() {
        let mut data = b"<html><body>".to_vec();
        data.resize(600, b'x');
        assert_eq!(detect_content_type(&data), "text/html; charset=utf-8");

        let mut binary = vec![b'a'; SNIFF_LEN];
        binary.extend_from_slice(&[0x00, 0x01]);
        assert_eq!(
            detect_content_type(&binary),
            "text/plain; charset=utf-8",
            "a control byte after the 512-byte window must not change the decision"
        );
        let mut control_inside = vec![b'a'; SNIFF_LEN - 1];
        control_inside.push(0x00);
        assert_eq!(
            detect_content_type(&control_inside),
            "application/octet-stream",
            "a control byte inside the window makes the payload binary"
        );
    }
}
