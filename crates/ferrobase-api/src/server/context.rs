//! PocketBase-style request/response wrappers for custom routes.
//!
//! Embedders write handlers on top of [`RouteContext`]: the context exposes the
//! application handle, the raw request, path parameters and the same body
//! bindings PocketBase's `RequestEvent` offers (`BindBody`, query/form binding,
//! multipart uploads and auth helpers). Every binding failure is rendered as a
//! PocketBase [`ApiError`] envelope — an invalid JSON body can never leak an
//! `axum` plain-text rejection into the API surface.
//!
//! ```ignore
//! async fn create(mut context: RouteContext) -> Result<Response, ApiError> {
//!     let input: CreatePost = context.json().await?;
//!     let auth = context.require_auth()?;
//!     Ok(Response::json_status(StatusCode::CREATED, json!({ "owner": auth.record.id })))
//! }
//! ```
//!
//! # Body semantics
//!
//! Bindings read the body lazily and cache it on the context, so `bytes()`,
//! `text()`, `json()` and `form()` observe the same bytes. The raw request is
//! preserved: [`RouteContext::request`] still exposes the original parts and
//! [`RouteContext::into_request`] restores the cached body.
//!
//! # Multipart
//!
//! [`RouteContext::multipart`] parses `multipart/form-data` with `axum`'s
//! `multer`-backed parser (already enabled by the workspace's `axum` features,
//! no new dependency). Text fields are exposed through [`MultipartForm::field`]
//! and file parts through [`MultipartForm::file`]. `max` bounds the total
//! request body; a route body limit, when configured through
//! [`crate::server::Route::body_limit`], is applied on top. Both `0` and
//! `usize::MAX` mean "no extra cap" (the global PocketBase 32 MiB middleware
//! still runs before the handler).
//!
//! Deviation from Go: `Request.ParseMultipartForm` spills parts above its
//! in-memory threshold to temporary files, while this binding buffers the whole
//! bounded body in memory. That keeps the raw bytes available for the other
//! bindings and avoids filesystem cleanup, at the cost of peak memory equal to
//! the (explicitly bounded) request size. Filenames are also returned verbatim;
//! PocketBase's record handlers apply `filepath.Base` themselves, and embedders
//! that store uploads should do the same.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{
    DefaultBodyLimit, Form, FromRequest, FromRequestParts, Multipart, Path, Query, Request,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::sse::Sse;
use axum::response::{IntoResponse, Response as AxumResponse};
use ferrobase_core::App;
use futures_util::stream::Stream;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::auth::AuthContext;
use crate::error::ApiError;

/// PocketBase's generic `BindBody`/form loading error.
///
/// Mirrors `apis/errors.go`'s `LoadError` text used by the auth, settings, OTP
/// and SQL handlers when a request body cannot be decoded.
pub(crate) const BIND_ERROR: &str = "An error occurred while loading the submitted data.";

/// PocketBase's 413 envelope.
pub(crate) fn payload_too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "Request entity too large",
        json!({}),
    )
}

fn invalid_binding() -> ApiError {
    ApiError::bad_request(BIND_ERROR)
}

/// Per-route body limit attached by the dispatcher.
///
/// `RouteContext` applies it while collecting the body, and the dispatcher
/// rejects a declared oversized `Content-Length` before the handler runs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RouteBodyLimit(pub usize);

/// The wildcard (`{*name}`) parameter of the matched route, if any.
///
/// Captured at build time so [`RouteContext::param`] can resolve PocketBase's
/// `PathValue("*")` spelling.
#[derive(Clone, Debug, Default)]
pub(crate) struct RouteWildcard(pub Option<String>);

/// A parsed `multipart/form-data` body.
///
/// Repeated fields are kept in order: `fields` stores every value for a name
/// and `files` stores every file part. A part with a non-empty filename is a
/// file part (PocketBase's `Request.ParseMultipartForm` behavior); parts with
/// no filename are text fields.
#[derive(Clone, Debug, Default)]
pub struct MultipartForm {
    /// Text fields, preserving repeated values in wire order.
    pub fields: HashMap<String, Vec<String>>,
    /// File parts, preserving repeated parts in wire order.
    pub files: HashMap<String, Vec<MultipartFile>>,
}

impl MultipartForm {
    /// First value of the named text field.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .get(name)
            .and_then(|values| values.first())
            .map(String::as_str)
    }

    /// Every value of the named text field.
    #[must_use]
    pub fn field_values(&self, name: &str) -> &[String] {
        self.fields.get(name).map(Vec::as_slice).unwrap_or_default()
    }

    /// First file part with the given field name.
    #[must_use]
    pub fn file(&self, name: &str) -> Option<&MultipartFile> {
        self.files.get(name).and_then(|files| files.first())
    }

    /// Every file part with the given field name.
    #[must_use]
    pub fn file_values(&self, name: &str) -> &[MultipartFile] {
        self.files.get(name).map(Vec::as_slice).unwrap_or_default()
    }

    /// Returns `true` when no field or file was parsed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.files.is_empty()
    }
}

/// One file part of a [`MultipartForm`].
#[derive(Clone, Debug)]
pub struct MultipartFile {
    /// Form field name.
    pub field: String,
    /// Client supplied filename (as sent; no path normalization is applied by
    /// this binding).
    pub file_name: String,
    /// Optional part `Content-Type`.
    pub content_type: Option<String>,
    /// Raw part bytes.
    pub bytes: Vec<u8>,
}

/// Request context passed to custom route handlers.
///
/// The global middleware chain has already run when the handler receives the
/// context, so [`RouteContext::auth`] reflects the loaded auth record (if any)
/// and the request extensions are intact.
pub struct RouteContext {
    app: Arc<App>,
    request: Request,
    path_params: HashMap<String, String>,
    body: Option<Bytes>,
}

impl RouteContext {
    /// Application handle.
    #[must_use]
    pub fn app(&self) -> &Arc<App> {
        &self.app
    }

    /// Raw axum request.
    ///
    /// The body is present until a binding consumes (and caches) it; after that
    /// use [`RouteContext::bytes`] or [`RouteContext::body_bytes`].
    #[must_use]
    pub fn request(&self) -> &Request {
        &self.request
    }

    /// Consumes the context and returns the raw request.
    ///
    /// A body that was already read is restored, so callers always receive the
    /// original payload.
    #[must_use]
    pub fn into_request(mut self) -> Request {
        if let Some(body) = self.body.take() {
            *self.request.body_mut() = Body::from(body);
        }
        self.request
    }

    /// HTTP method.
    #[must_use]
    pub fn method(&self) -> &Method {
        self.request.method()
    }

    /// Request path.
    #[must_use]
    pub fn path(&self) -> &str {
        self.request.uri().path()
    }

    /// Value of a named path wildcard.
    ///
    /// `"*"` resolves PocketBase's `PathValue("*")` spelling for catch-all
    /// routes (`/files/{*path}`), regardless of the wildcard's Rust name.
    pub fn param(&self, name: &str) -> Result<&str, ApiError> {
        if name == "*" {
            let wildcard = self
                .request
                .extensions()
                .get::<RouteWildcard>()
                .and_then(|wildcard| wildcard.0.as_deref());
            if let Some(value) = wildcard.and_then(|key| self.path_params.get(key)) {
                return Ok(value);
            }
        }
        self.path_params
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| ApiError::internal(format!("Missing route parameter `{name}`.")))
    }

    /// All path parameters captured for this route.
    #[must_use]
    pub fn params(&self) -> &HashMap<String, String> {
        &self.path_params
    }

    /// Value of a named path wildcard, if present.
    #[must_use]
    pub fn path_param(&self, name: &str) -> Option<&str> {
        self.path_params.get(name).map(String::as_str)
    }

    /// All path parameters captured for this route.
    #[must_use]
    pub fn path_params(&self) -> &HashMap<String, String> {
        &self.path_params
    }

    /// Request headers.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        self.request.headers()
    }

    /// Value of a request header as UTF-8, if present.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    }

    /// Raw value of a request header, if present.
    #[must_use]
    pub fn header_value(&self, name: &str) -> Option<&HeaderValue> {
        self.request.headers().get(name)
    }

    /// Request `Content-Type`, if present.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.header(header::CONTENT_TYPE.as_str())
    }

    /// Value of a request cookie by name.
    #[must_use]
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.header(header::COOKIE.as_str())?
            .split(';')
            .filter_map(|pair| pair.split_once('='))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim())
    }

    /// Auth record loaded by the global auth middleware, if any.
    #[must_use]
    pub fn auth(&self) -> Option<&AuthContext> {
        self.request.extensions().get::<AuthContext>()
    }

    /// Marks this request with PocketBase's `SkipSuccessActivityLog` flag.
    ///
    /// A *successful* response is then not written to `_logs`; failures are
    /// still logged. This is a no-op when the activity logger is not installed
    /// (it always is for the routers built by this crate). The declarative
    /// alternative is [`crate::server::Route::skip_success_activity_log`].
    pub fn skip_success_activity_log(&self) {
        if let Some(marker) =
            crate::request_log::SkipSuccessActivityLog::from_request(&self.request)
        {
            marker.mark();
        }
    }

    /// Returns the raw request for middleware-style handling.
    #[must_use]
    pub fn request_mut(&mut self) -> &mut Request {
        &mut self.request
    }

    /// Returns `true` when the request carries a `_superusers` record.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.auth().is_some_and(|auth| auth.record.is_superuser())
    }

    /// Requires any authenticated record (PocketBase `RequireAuth`).
    pub fn require_auth(&self) -> Result<&AuthContext, ApiError> {
        self.auth().ok_or_else(|| {
            ApiError::unauthorized("The request requires valid record authorization token.")
        })
    }

    /// Requires a `_superusers` record (PocketBase `RequireSuperuserAuth`).
    pub fn require_superuser(&self) -> Result<&AuthContext, ApiError> {
        match self.auth() {
            Some(auth) if auth.record.is_superuser() => Ok(auth),
            Some(_) => Err(ApiError::forbidden(
                "The authorized record is not allowed to perform this action.",
            )),
            None => Err(ApiError::unauthorized(
                "The request requires valid record authorization token.",
            )),
        }
    }

    /// Bytes of the request body.
    ///
    /// The first call collects the body and caches it; later calls return the
    /// same bytes. An oversized body is reported with PocketBase's 413
    /// envelope when a route body limit is configured.
    pub async fn bytes(&mut self) -> Result<Bytes, ApiError> {
        self.read_body().await
    }

    /// Alias of [`RouteContext::bytes`].
    pub async fn body(&mut self) -> Result<Bytes, ApiError> {
        self.read_body().await
    }

    /// Cached body bytes, if a binding already read them.
    #[must_use]
    pub fn body_bytes(&self) -> Option<&Bytes> {
        self.body.as_ref()
    }

    /// Request body as UTF-8 text.
    pub async fn text(&mut self) -> Result<String, ApiError> {
        let bytes = self.read_body().await?;
        String::from_utf8(bytes.to_vec()).map_err(|_| invalid_binding())
    }

    /// Deserializes the body as JSON.
    ///
    /// Any decode error (including an empty body) becomes PocketBase's 400
    /// loading envelope; the `axum` rejection is never exposed.
    pub async fn json<T: DeserializeOwned>(&mut self) -> Result<T, ApiError> {
        let bytes = self.read_body().await?;
        serde_json::from_slice(&bytes).map_err(|_| invalid_binding())
    }

    /// Deserializes the URL query string.
    pub fn query<T: DeserializeOwned>(&self) -> Result<T, ApiError> {
        Query::<T>::try_from_uri(self.request.uri())
            .map(|Query(value)| value)
            .map_err(|_| invalid_binding())
    }

    /// Deserializes an `application/x-www-form-urlencoded` body.
    ///
    /// The raw body is cached first, then replayed through `axum`'s `Form`
    /// extractor so repeated keys and nested keys follow the same rules as the
    /// built-in form handlers.
    pub async fn form<T: DeserializeOwned>(&mut self) -> Result<T, ApiError> {
        let body = self.read_body().await?;
        let request = self.replay(body, BodyLimit::Disabled);
        Form::<T>::from_request(request, &())
            .await
            .map(|Form(value)| value)
            .map_err(|_| invalid_binding())
    }

    /// Parses a `multipart/form-data` body.
    ///
    /// `max` bounds the total request body in bytes; `0` means no extra cap.
    /// A configured [`crate::server::Route::body_limit`] is always applied on
    /// top of it. Text fields and file parts are both captured.
    pub async fn multipart(&mut self, max: usize) -> Result<MultipartForm, ApiError> {
        let limit = self.effective_body_limit(max);
        // Bound the initial buffer with `max` as well; otherwise a huge body
        // would be collected before the multipart parser sees the limit.
        let body = self.read_body_with_limit(limit).await?;
        let request = self.replay(body, BodyLimit::Max(limit));
        let mut multipart = Multipart::from_request(request, &())
            .await
            .map_err(|_| invalid_binding())?;

        let mut form = MultipartForm::default();
        while let Some(mut field) = multipart.next_field().await.map_err(map_multipart_error)? {
            let Some(name) = field.name().map(str::to_owned) else {
                continue;
            };
            match field.file_name().map(str::to_owned) {
                Some(file_name) if !file_name.is_empty() => {
                    let content_type = field.content_type().map(str::to_owned);
                    let bytes = crate::request_body::read_multipart_field_bytes(&mut field)
                        .await
                        .map_err(map_multipart_error)?;
                    form.files
                        .entry(name.clone())
                        .or_default()
                        .push(MultipartFile {
                            field: name,
                            file_name,
                            content_type,
                            bytes,
                        });
                }
                _ => {
                    let text = field.text().await.map_err(map_multipart_error)?;
                    form.fields.entry(name).or_default().push(text);
                }
            }
        }
        Ok(form)
    }

    async fn read_body(&mut self) -> Result<Bytes, ApiError> {
        self.read_body_with_limit(self.effective_body_limit(0))
            .await
    }

    async fn read_body_with_limit(&mut self, limit: usize) -> Result<Bytes, ApiError> {
        if let Some(body) = &self.body {
            return Ok(body.clone());
        }

        let body = std::mem::replace(self.request.body_mut(), Body::empty());
        let bytes = axum::body::to_bytes(body, limit).await.map_err(|_| {
            if limit == usize::MAX {
                invalid_binding()
            } else {
                payload_too_large()
            }
        })?;
        self.body = Some(bytes.clone());
        Ok(bytes)
    }

    fn effective_body_limit(&self, max: usize) -> usize {
        let route = self
            .request
            .extensions()
            .get::<RouteBodyLimit>()
            .map_or(usize::MAX, |limit| limit.0);
        let requested = if max == 0 { usize::MAX } else { max };
        route.min(requested)
    }

    fn replay(&self, body: Bytes, limit: BodyLimit) -> Request {
        let mut builder = Request::builder()
            .method(self.request.method().clone())
            .uri(self.request.uri().clone())
            .version(self.request.version());
        *builder.headers_mut().expect("request builder is valid") = self.request.headers().clone();
        let mut request = builder
            .body(Body::from(body))
            .expect("request replay is valid");
        match limit {
            BodyLimit::Disabled => {
                request.extensions_mut().insert(DefaultBodyLimit::disable());
            }
            BodyLimit::Max(limit) if limit == usize::MAX => {
                request.extensions_mut().insert(DefaultBodyLimit::disable());
            }
            BodyLimit::Max(limit) => {
                request
                    .extensions_mut()
                    .insert(DefaultBodyLimit::max(limit));
            }
        }
        request
    }
}

enum BodyLimit {
    Disabled,
    Max(usize),
}

fn map_multipart_error(error: axum::extract::multipart::MultipartError) -> ApiError {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        payload_too_large()
    } else {
        invalid_binding()
    }
}

impl FromRequest<Arc<App>> for RouteContext {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &Arc<App>) -> Result<Self, Self::Rejection> {
        let (mut parts, body) = request.into_parts();
        let path_params = Path::<HashMap<String, String>>::from_request_parts(&mut parts, state)
            .await
            .map(|Path(params)| params)
            .unwrap_or_default();

        Ok(Self {
            app: Arc::clone(state),
            request: Request::from_parts(parts, body),
            path_params,
            body: None,
        })
    }
}

/// PocketBase-compatible response wrapper.
///
/// Handlers can return this directly or convert an [`ApiError`]. The wrapper
/// preserves error-log extensions attached by [`ApiError::into_response`],
/// which the request logger relies on.
pub struct Response {
    inner: AxumResponse,
}

impl Response {
    /// Wraps an axum response.
    #[must_use]
    pub fn from_axum(inner: AxumResponse) -> Self {
        Self { inner }
    }

    /// Returns the underlying axum response.
    #[must_use]
    pub fn into_axum(self) -> AxumResponse {
        self.inner
    }

    /// Borrows the underlying axum response.
    #[must_use]
    pub fn as_axum(&self) -> &AxumResponse {
        &self.inner
    }

    /// Empty response with a status code.
    ///
    /// The router adds `Content-Length: 0` for exactly-sized empty bodies.
    #[must_use]
    pub fn status(status: StatusCode) -> Self {
        Self {
            inner: status.into_response(),
        }
    }

    /// `200 OK` with an empty body.
    #[must_use]
    pub fn empty() -> Self {
        Self::status(StatusCode::OK)
    }

    /// `204 No Content`.
    ///
    /// RFC 9110 forbids `Content-Length` on 204 responses, so the body uses an
    /// unknown size hint (which stops axum's router from synthesizing one).
    #[must_use]
    pub fn no_content() -> Self {
        Self {
            inner: bodyless(StatusCode::NO_CONTENT),
        }
    }

    /// JSON response with `200 OK`.
    pub fn json<T: Serialize>(value: T) -> Self {
        Self {
            inner: (StatusCode::OK, axum::Json(value)).into_response(),
        }
    }

    /// JSON response with an explicit status code.
    pub fn json_status<T: Serialize>(status: StatusCode, value: T) -> Self {
        Self {
            inner: (status, axum::Json(value)).into_response(),
        }
    }

    /// Backwards-compatible alias of [`Response::json_status`].
    pub fn json_with_status<T: Serialize>(status: StatusCode, value: T) -> Self {
        Self::json_status(status, value)
    }

    /// `text/plain; charset=utf-8` response with `200 OK`.
    pub fn text(body: impl Into<String>) -> Self {
        Self::text_status(StatusCode::OK, body)
    }

    /// `text/plain; charset=utf-8` response with an explicit status code.
    pub fn text_status(status: StatusCode, body: impl Into<String>) -> Self {
        let mut response = status.into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        *response.body_mut() = Body::from(body.into());
        Self { inner: response }
    }

    /// Byte response with an explicit status and `Content-Type`.
    ///
    /// An unparsable `content_type` falls back to `application/octet-stream`.
    pub fn bytes(
        status: StatusCode,
        content_type: impl AsRef<str>,
        body: impl AsRef<[u8]>,
    ) -> Self {
        let content_type = HeaderValue::from_str(content_type.as_ref())
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
        let mut response = status.into_response();
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
        *response.body_mut() = Body::from(Bytes::copy_from_slice(body.as_ref()));
        Self { inner: response }
    }

    /// Empty response, with a `Location` header (`302 Found`).
    pub fn redirect(location: impl AsRef<str>) -> Self {
        Self::redirect_status(StatusCode::FOUND, location)
    }

    /// Empty response, with a `Location` header and an explicit status.
    ///
    /// An unparsable location produces PocketBase's 500 envelope instead of
    /// panicking.
    pub fn redirect_status(status: StatusCode, location: impl AsRef<str>) -> Self {
        let Ok(location) = HeaderValue::from_str(location.as_ref()) else {
            return Self::error(ApiError::internal("Invalid redirect location."));
        };
        let mut response = status.into_response();
        response.headers_mut().insert(header::LOCATION, location);
        Self { inner: response }
    }

    /// Server-sent events response.
    ///
    /// The stream must be finite only for in-process tests; a long-running
    /// server streams until the client disconnects. `Content-Length` is
    /// deliberately absent, matching axum's `Sse`.
    pub fn sse<S, E>(stream: S) -> Self
    where
        S: Stream<Item = Result<axum::response::sse::Event, E>> + Send + 'static,
        E: Into<axum::BoxError> + 'static,
    {
        Self {
            inner: Sse::new(stream).into_response(),
        }
    }

    /// Adds or replaces a response header.
    ///
    /// Invalid names/values are ignored (the response is returned unchanged)
    /// so this helper stays infallible at the call site.
    #[must_use]
    pub fn header<N, V>(mut self, name: N, value: V) -> Self
    where
        N: TryInto<HeaderName>,
        V: TryInto<HeaderValue>,
    {
        if let (Ok(name), Ok(value)) = (name.try_into(), value.try_into()) {
            self.inner.headers_mut().insert(name, value);
        }
        self
    }

    /// PocketBase API error envelope.
    #[must_use]
    pub fn error(error: ApiError) -> Self {
        Self {
            inner: error.into_response(),
        }
    }
}

fn bodyless(status: StatusCode) -> AxumResponse {
    let mut response = status.into_response();
    // Replace the empty body with a stream whose size hint is unknown, so
    // axum's top-level `set_content_length` does not add `Content-Length: 0`
    // to a response that must not carry it.
    *response.body_mut() =
        Body::from_stream(futures_util::stream::empty::<Result<Bytes, Infallible>>());
    response
}

impl From<AxumResponse> for Response {
    fn from(inner: AxumResponse) -> Self {
        Self::from_axum(inner)
    }
}

impl From<ApiError> for Response {
    fn from(error: ApiError) -> Self {
        Self::error(error)
    }
}

impl From<StatusCode> for Response {
    fn from(status: StatusCode) -> Self {
        Self::status(status)
    }
}

impl IntoResponse for Response {
    fn into_response(self) -> AxumResponse {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;
    use http_body::Body as _;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn error_uses_pocketbase_envelope_and_log_metadata() {
        let response = Response::error(ApiError::not_found()).into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            crate::JSON_CONTENT_TYPE
        );
        assert!(
            response
                .extensions()
                .get::<crate::error::ErrorLogData>()
                .is_some()
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            body.as_ref(),
            br#"{"data":{},"message":"The requested resource wasn't found.","status":404}"#
        );
    }

    #[tokio::test]
    async fn json_response_is_plain_json() {
        let response = Response::json(serde_json::json!({"ok": true})).into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            crate::JSON_CONTENT_TYPE
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), br#"{"ok":true}"#);
    }

    #[test]
    fn no_content_uses_a_body_without_an_exact_size_hint() {
        let response = Response::no_content().into_response();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(response.headers().get(header::CONTENT_LENGTH).is_none());
        assert!(response.body().size_hint().exact().is_none());
    }

    #[test]
    fn response_header_builder_ignores_invalid_values() {
        let response = Response::text("ok")
            .header(header::HeaderName::from_static("x-test"), "value")
            .header("bad header name", "nope")
            .into_response();
        assert_eq!(response.headers().get("x-test").unwrap(), "value");
    }
}
