//! PocketBase-style request/response wrappers for custom routes.
//!
//! P0 provides the smallest useful surface: a handler can take a
//! [`RouteContext`] to reach the app, the raw request and path parameters, and
//! return a [`Response`] that wraps an axum response or renders PocketBase's
//! API error envelope. Bind helpers (`BindBody`, `BindQuery`, ...) can be added
//! later without changing the handler signature.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{FromRequest, FromRequestParts, Path, Request};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response as AxumResponse};
use ferrobase_core::App;
use serde::Serialize;

use crate::auth::AuthContext;
use crate::error::ApiError;

/// Request context passed to custom route handlers.
///
/// The global middleware chain has already run when the handler receives the
/// context, so [`RouteContext::auth`] reflects the loaded auth record (if any)
/// and the request extensions are intact.
pub struct RouteContext {
    app: Arc<App>,
    request: Request,
    path_params: HashMap<String, String>,
}

impl RouteContext {
    /// Application handle.
    #[must_use]
    pub fn app(&self) -> &Arc<App> {
        &self.app
    }

    /// Raw axum request.
    #[must_use]
    pub fn request(&self) -> &Request {
        &self.request
    }

    /// Consumes the context and returns the raw request.
    #[must_use]
    pub fn into_request(self) -> Request {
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
    #[must_use]
    pub fn path_param(&self, name: &str) -> Option<&str> {
        self.path_params.get(name).map(String::as_str)
    }

    /// All path parameters captured for this route.
    #[must_use]
    pub fn path_params(&self) -> &HashMap<String, String> {
        &self.path_params
    }

    /// Auth record loaded by the global auth middleware, if any.
    #[must_use]
    pub fn auth(&self) -> Option<&AuthContext> {
        self.request.extensions().get::<AuthContext>()
    }

    /// Returns `true` when the request carries a `_superusers` record.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.auth().is_some_and(|auth| auth.record.is_superuser())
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
    #[must_use]
    pub fn status(status: StatusCode) -> Self {
        Self {
            inner: status.into_response(),
        }
    }

    /// JSON response with `200 OK`.
    pub fn json<T: Serialize>(value: T) -> Self {
        Self {
            inner: (StatusCode::OK, Json(value)).into_response(),
        }
    }

    /// JSON response with an explicit status code.
    pub fn json_with_status<T: Serialize>(status: StatusCode, value: T) -> Self {
        Self {
            inner: (status, Json(value)).into_response(),
        }
    }

    /// PocketBase API error envelope.
    #[must_use]
    pub fn error(error: ApiError) -> Self {
        Self {
            inner: error.into_response(),
        }
    }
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
}
