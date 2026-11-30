//! PocketBase-compatible API error envelope.
//!
//! PocketBase error responses use `status` (not `code`):
//! `{"status":404,"message":"...","data":{}}`.
//! The health endpoint is the exception: it intentionally returns `code`.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// A JSON API error.
#[derive(Debug, Clone)]
pub struct ApiError {
    /// HTTP status code, also serialized as `status`.
    pub status: StatusCode,
    /// Human readable, already-prepared message.
    pub message: String,
    /// Field-level error details (empty object for generic errors).
    pub data: Value,
}

impl ApiError {
    /// Creates a new error.
    #[must_use]
    pub fn new(status: StatusCode, message: impl Into<String>, data: Value) -> Self {
        Self {
            status,
            message: message.into(),
            data,
        }
    }

    /// PocketBase's 404 payload with a custom message.
    #[must_use]
    pub fn not_found_with(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message, json!({}))
    }

    /// PocketBase's default 404 payload for resource lookups.
    #[must_use]
    pub fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "The requested resource wasn't found.",
            json!({}),
        )
    }

    /// PocketBase's catch-all 404 payload (`ErrFileNotFound`).
    #[must_use]
    pub fn file_not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "File not found.", json!({}))
    }

    /// PocketBase's default 400 payload.
    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message, json!({}))
    }

    /// PocketBase's default 401 payload.
    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message, json!({}))
    }

    /// PocketBase's default 403 payload.
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message, json!({}))
    }

    /// PocketBase's default 500 payload.
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message, json!({}))
    }

    /// PocketBase's default 429 payload (`TooManyRequestsError`).
    ///
    /// Go's `NewTooManyRequestsError("", ...)` normalizes the empty message to
    /// `"Too Many Requests."` and serializes `data` as `{}` because the wrapped
    /// error is not a validation error.
    #[must_use]
    pub fn too_many_requests() -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too Many Requests.",
            json!({}),
        )
    }

    /// Serializes the envelope.
    #[must_use]
    pub fn body(&self) -> Value {
        json!({
            "status": self.status.as_u16(),
            "message": self.message,
            "data": self.data,
        })
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body())).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_pocketbase_not_found_shape() {
        assert_eq!(
            ApiError::not_found().body(),
            json!({
                "status": 404,
                "message": "The requested resource wasn't found.",
                "data": {},
            })
        );
    }
}
