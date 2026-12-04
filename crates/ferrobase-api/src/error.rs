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

    /// PocketBase's 404 for a failed row lookup (`sql.ErrNoRows`).
    ///
    /// Go wraps the driver error in `NotFoundError("", err)`, so the response
    /// envelope is the generic one but the request log records the raw
    /// `sql: no rows in result set` detail.
    #[must_use]
    pub fn not_found_row() -> Self {
        Self::not_found().with_raw_data(json!("sql: no rows in result set"))
    }

    /// PocketBase's catch-all 404 payload (`ErrFileNotFound`).
    #[must_use]
    pub fn file_not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "File not found.", json!({}))
    }

    /// Go's router fallback for an unregistered method on a known path.
    ///
    /// GET/HEAD miss the API route table and reach the static-file catch-all
    /// (`ErrFileNotFound` -> 404 `File not found.`); every other method gets
    /// the router's generic resource 404 envelope.
    #[must_use]
    pub fn unsupported_method(method: &axum::http::Method) -> Self {
        if matches!(*method, axum::http::Method::GET | axum::http::Method::HEAD) {
            Self::file_not_found()
        } else {
            Self::not_found()
        }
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
        // Go stores `apiErr.RawData()` as the log `details` attribute. A nil
        // raw data serializes as JSON `null`; a wrapped `validation.Errors`
        // tree is flattened to `{field: "message"}` strings, exactly like
        // PocketBase's `logger.normalizeLogAttrValue`.
        let details = self.raw_data.clone().unwrap_or_else(|| {
            if self
                .data
                .as_object()
                .is_some_and(|object| object.is_empty())
            {
                Value::Null
            } else {
                flatten_validation_details(&self.data)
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

impl From<ApiError> for ferrobase_core::Error {
    /// Lifts an HTTP API error into the hook/plugin error type.
    ///
    /// A hook handler returns [`ferrobase_core::Error`], but most helpers it
    /// calls (the [`crate::record_service`] facade, record helpers) report the
    /// exact PocketBase envelope as an [`ApiError`]. PocketBase's typed
    /// `*ApiError` reaches the router unchanged, so this conversion keeps
    /// `status`, `message` and `data` verbatim; the handler can then write
    /// `helper(...).await?` instead of a hand-written
    /// `.map_err(|error| Error::api(...))`.
    ///
    /// `raw_data` is not part of [`ferrobase_core::Error::Api`]: it only feeds
    /// the request log's `details` attribute, which the API layer derives from
    /// `data` when the typed error is rendered again.
    fn from(error: ApiError) -> Self {
        Self::Api {
            status: error.status.as_u16(),
            message: error.message,
            data: error.data,
        }
    }
}

/// Flattens an API-error `data` tree into the shape Go writes to the request
/// log's `details` attribute.
///
/// Go's validation leaves are `validation.Error` values (not JSON marshalers),
/// so `serializeLogError` falls back to `err.Error()`: the *raw*, unsentenized
/// message (`"cannot be blank"`, not `"Cannot be blank."`). Nested maps stay
/// nested (`{"meta":{"appName":"cannot be blank"}}`).
pub(crate) fn flatten_validation_details(data: &Value) -> Value {
    match data {
        Value::Object(map) => {
            if map.contains_key("code") && map.contains_key("message") {
                // `validation_values_mismatch` is the one PocketBase message
                // whose *raw* text is already sentenized ("Values don't
                // match."); Go logs `validation.Error.Error()` verbatim.
                if map.get("code").and_then(Value::as_str) == Some("validation_values_mismatch") {
                    return map
                        .get("message")
                        .cloned()
                        .unwrap_or(Value::String("Values don't match.".to_owned()));
                }
                return match map.get("message").and_then(Value::as_str) {
                    Some(message) => Value::String(raw_validation_message(message)),
                    None => Value::Null,
                };
            }
            Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), flatten_validation_details(value)))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// Inverse of [`normalize_message`]'s `inflector.Sentenize` step.
///
/// `inflector.Sentenize` capitalizes the first character and appends a period
/// when the message has no final punctuation. Go's raw validation messages are
/// lowercase without a trailing period (`"cannot be blank"`), which is what the
/// request log shows.
fn raw_validation_message(message: &str) -> String {
    let mut raw = message.trim().to_owned();
    if raw.ends_with('.') {
        raw.pop();
    }
    if let Some(first) = raw.chars().next() {
        let lowered: String = first.to_lowercase().collect();
        if lowered != first.to_string() {
            raw.replace_range(0..first.len_utf8(), &lowered);
        }
    }
    raw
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
    fn raw_data_wins_for_the_logged_details() {
        // Go's `NewBadRequestError("", errors.New("invalid login credentials"))`
        // logs the raw error string, not the empty envelope data.
        let response = ApiError::bad_request("Failed to authenticate.")
            .with_raw_data(json!("invalid login credentials"))
            .into_response();
        let log = response.extensions().get::<ErrorLogData>().unwrap();
        assert_eq!(log.details, json!("invalid login credentials"));
    }

    #[test]
    fn validation_data_is_flattened_to_raw_messages() {
        // `PATCH /api/collections` with a blank name logs Go's flattened raw
        // `validation.Errors` tree: `{"name":"cannot be blank"}`.
        let error = ApiError::new(
            StatusCode::BAD_REQUEST,
            "Failed to create collection.",
            json!({"name": {"code": "validation_required", "message": "Cannot be blank."}}),
        );
        let response = error.into_response();
        let log = response.extensions().get::<ErrorLogData>().unwrap();
        assert_eq!(log.details, json!({"name": "cannot be blank"}));

        // Nested fields stay nested and drop the `code`/`params` metadata.
        let error = ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while saving the new settings.",
            json!({
                "meta": {
                    "appName": {"code": "validation_required", "message": "Cannot be blank."},
                    "accentColor": {
                        "code": "validation_length_invalid",
                        "message": "The length must be exactly 7.",
                        "params": {"min": 7, "max": 7},
                    },
                }
            }),
        );
        let response = error.into_response();
        let log = response.extensions().get::<ErrorLogData>().unwrap();
        assert_eq!(
            log.details,
            json!({
                "meta": {
                    "appName": "cannot be blank",
                    "accentColor": "the length must be exactly 7",
                }
            })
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

    #[test]
    fn missing_row_not_found_logs_the_driver_error() {
        let response = ApiError::not_found_row().into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let log = response
            .extensions()
            .get::<ErrorLogData>()
            .expect("log extension");
        assert_eq!(log.message, "The requested resource wasn't found.");
        assert_eq!(log.details, json!("sql: no rows in result set"));
    }

    #[test]
    fn values_mismatch_keeps_go_raw_message_casing() {
        // Go's `validation_values_mismatch` raw text is already sentenized
        // ("Values don't match."); the generic inverse-sentenize transformation
        // must not lowercase it.
        let error = ApiError::new(
            StatusCode::BAD_REQUEST,
            "Failed to create record.",
            json!({
                "passwordConfirm": {
                    "code": "validation_values_mismatch",
                    "message": "Values don't match.",
                }
            }),
        );
        let response = error.into_response();
        let log = response.extensions().get::<ErrorLogData>().unwrap();
        assert_eq!(
            log.details,
            json!({"passwordConfirm": "Values don't match."})
        );
    }

    #[test]
    fn api_errors_lift_into_the_hook_error_verbatim() {
        let api = ApiError::new(
            StatusCode::FORBIDDEN,
            "nope",
            json!({"reason": "x", "field": "title"}),
        );
        let error = ferrobase_core::Error::from(api);
        match error {
            ferrobase_core::Error::Api {
                status,
                message,
                data,
            } => {
                assert_eq!(status, 403);
                // `ApiError::new` normalizes the message at construction time;
                // the conversion must not touch it again.
                assert_eq!(message, "Nope.");
                assert_eq!(data, json!({"reason": "x", "field": "title"}));
            }
            other => panic!("expected an Error::Api, got {other:?}"),
        }
    }
}
