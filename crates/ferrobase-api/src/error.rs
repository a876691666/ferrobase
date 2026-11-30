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
    /// Go's `ApiError.RawData()`: the value logged as the `details` attribute.
    /// `None` mirrors a nil raw data (serialized as JSON `null`). Defaults to
    /// the envelope [`Self::data`] when that object is non-empty, which covers
    /// the validation-error constructors.
    pub raw_data: Option<Value>,
}

/// Error metadata attached to every [`ApiError`] response.
///
/// The request logger mirrors PocketBase's `error` / `details` log attributes;
/// attaching the already-prepared values avoids re-reading the response body in
/// the logging middleware.
#[derive(Debug, Clone)]
pub struct ErrorLogData {
    /// The envelope message (Go's `errMsg`).
    pub message: String,
    /// Go's `apiErr.RawData()` rendered for the log entry (`null` when the
    /// envelope `data` object is empty).
    pub details: Value,
}

impl ApiError {
    /// Creates a new error.
    ///
    /// Mirrors Go's `router.NewApiError`: the message is trimmed, an empty
    /// message falls back to the status default and the result is passed
    /// through `inflector.Sentenize` (capitalize and ensure a final
    /// `.`/`?`/`!`).
    #[must_use]
    pub fn new(status: StatusCode, message: impl Into<String>, data: Value) -> Self {
        Self {
            status,
            message: normalize_message(status, message.into()),
            data,
            raw_data: None,
        }
    }

    /// Overrides the value logged as the `details` attribute.
    ///
    /// Go's `New*Error(message, rawErr)` constructors keep the wrapped error as
    /// `RawData` even though the JSON envelope data stays `{}`, e.g. the failed
    /// login's `"invalid login credentials"` detail.
    #[must_use]
    pub fn with_raw_data(mut self, raw_data: Value) -> Self {
        self.raw_data = Some(raw_data);
        self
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
        // Go stores `apiErr.RawData()` as the log `details` attribute; a nil
        // raw data (the common `{}` envelope) serializes as JSON `null`.
        let details = self.raw_data.clone().unwrap_or_else(|| {
            if self
                .data
                .as_object()
                .is_some_and(|object| object.is_empty())
            {
                Value::Null
            } else {
                self.data.clone()
            }
        });
        let log = ErrorLogData {
            message: self.message.clone(),
            details,
        };
        let mut response = (self.status, Json(self.body())).into_response();
        response.extensions_mut().insert(log);
        response
    }
}

/// PocketBase's default message per status (`router.NewApiError`).
fn default_message(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 | 500 => "Something went wrong while processing your request.",
        401 => "Missing or invalid authentication.",
        403 => "You are not allowed to perform this request.",
        404 => "The requested resource wasn't found.",
        429 => "Too Many Requests.",
        _ => "Something went wrong while processing your request.",
    }
}

/// `inflector.Sentenize`: trim, capitalize the first character and terminate
/// with a period when there is no final punctuation.
fn sentenize(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }

    let mut result = String::with_capacity(value.len() + 1);
    let mut chars = value.chars();
    if let Some(first) = chars.next() {
        result.extend(first.to_uppercase());
        result.push_str(chars.as_str());
    }
    if !matches!(result.chars().last(), Some('.' | '?' | '!')) {
        result.push('.');
    }
    result
}

fn normalize_message(status: StatusCode, message: String) -> String {
    if message.trim().is_empty() {
        return default_message(status).to_owned();
    }
    sentenize(&message)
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

    #[test]
    fn empty_message_uses_the_status_default() {
        assert_eq!(
            ApiError::forbidden("").message,
            "You are not allowed to perform this request."
        );
        assert_eq!(
            ApiError::bad_request("").message,
            "Something went wrong while processing your request."
        );
        assert_eq!(
            ApiError::unauthorized("").message,
            "Missing or invalid authentication."
        );
    }

    #[test]
    fn message_is_sentenized_like_go() {
        assert_eq!(
            ApiError::not_found_with("Missing or invalid cron job").message,
            "Missing or invalid cron job."
        );
        assert_eq!(
            ApiError::bad_request("  lower case message!  ").message,
            "Lower case message!"
        );
        assert_eq!(
            ApiError::bad_request("Already terminated?").message,
            "Already terminated?"
        );
    }

    #[test]
    fn empty_data_is_logged_as_null_details() {
        let response = ApiError::not_found().into_response();
        let log = response
            .extensions()
            .get::<ErrorLogData>()
            .expect("log extension");
        assert_eq!(log.message, "The requested resource wasn't found.");
        assert_eq!(log.details, Value::Null);
    }
}
