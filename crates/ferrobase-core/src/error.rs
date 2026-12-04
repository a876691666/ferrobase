//! Process-wide error type.
//!
//! # PocketBase error classes
//!
//! PocketBase handlers return one of three error shapes and the HTTP router
//! (`tools/router/error.go` `ToApiError`) renders them differently:
//!
//! - an `*ApiError` keeps its own status, message and `data`;
//! - a `validation.Errors` tree wrapped with `BadRequestError` keeps the
//!   handler's message and serializes the field tree as `data`;
//! - **any other error** becomes `NewBadRequestError("", err)`: a `400` whose
//!   message falls back to the status default and whose `data` is `{}`, with
//!   the raw error text kept as the logged `details` attribute.
//!
//! This type mirrors that contract:
//!
//! - [`Error::api`] builds the typed envelope (`Error::Api`);
//! - [`Error::validation_field`] builds PocketBase's single-field validation
//!   envelope (a `400` with `{field: {code, message}}` as `data`);
//! - the `From` implementations below are the Rust spelling of
//!   `BadRequestError("", err)` for the error types Ferrobase code most often
//!   holds: a schema [`ferrobase_schema::ValidationError`], a `serde_json`
//!   parse failure and a [`ferrobase_record::RecordError`]. They never lose a
//!   status/message/`data` value; they only add PocketBase's default `400`
//!   envelope around an error that was never an API error.
//!
//! [`Error::Api`] carries no raw-details channel (the logged `details` value is
//! a `ferrobase-api` concern), so these conversions log the source error with
//! `tracing` instead. That keeps the envelope byte-identical to Go's while the
//! operational detail is still available to the process.

use crate::config::ConfigError;

/// PocketBase's default envelope message for `400`/`500`
/// (`router.defaultErrorMessage`).
const DEFAULT_API_MESSAGE: &str = "Something went wrong while processing your request.";

/// PocketBase's validation/envelope status for a bare error.
const BAD_REQUEST: u16 = 400;

/// Core error type.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A typed API error returned by a hook handler.
    ///
    /// PocketBase handlers can reject a request with an exact envelope instead
    /// of a plain error: `e.ForbiddenError()`, `router.NewApiError(404, ...)`,
    /// `router.NewBadRequestError(message, rawData)`. The Rust surface mirrors
    /// that with [`Error::api`]. Every hook trigger point in `ferrobase-api`
    /// renders this variant verbatim (status, message and `data`) before
    /// falling back to its stage envelope, so a plugin can answer with any
    /// status without the API layer rewriting it.
    ///
    /// `status` is the raw HTTP status code so this crate does not depend on an
    /// HTTP stack.
    #[error("api error: {message}")]
    Api {
        /// HTTP status code (for example `403`).
        status: u16,
        /// The envelope's `message`.
        message: String,
        /// The envelope's `data` (field errors or any handler payload).
        data: serde_json::Value,
    },
    /// Filesystem error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Database error.
    #[error(transparent)]
    Db(#[from] ferrobase_db::Error),
    /// Invalid configuration.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Hook or plugin failure.
    #[error("hook error: {0}")]
    Hook(String),
    /// Cross-process `.notify/` watcher failure.
    #[error("notify watcher error: {0}")]
    Notify(String),
    /// Settings load/save failure.
    #[error("settings error: {0}")]
    Settings(String),
    /// Settings encryption/decryption failure.
    #[error("settings encryption error: {0}")]
    SettingsCrypto(String),
    /// Encrypted settings were found but no key is available.
    ///
    /// The message matches PocketBase's `core/settings_query.go` exactly,
    /// including the quoted `--encryptionEnv` variable name (`""` when the
    /// flag was not set).
    #[error("invalid settings db data or missing encryption key \"{0}\"")]
    SettingsEncryptionKeyMissing(String),
    /// Collection schema/model failure.
    #[error("schema error: {0}")]
    Schema(String),
    /// Cron, backup or log primitive failure.
    #[error(transparent)]
    Jobs(#[from] ferrobase_jobs::JobsError),
    /// Record-file storage initialization failure.
    #[error(transparent)]
    Storage(#[from] ferrobase_files::StorageError),
    /// Feature not yet implemented in the current milestone.
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
    /// Collection schema validation failed while persisting a collection
    /// (PocketBase renders these as the nested `data` validation object).
    #[error("validation failed: {0:?}")]
    Validation(Vec<ferrobase_schema::ValidationError>),
    /// A collection delete was blocked by existing relation references.
    ///
    /// Mirrors PocketBase's `onCollectionDeleteExecute` integrity check. The
    /// names are sorted so the API's `Failed to delete collection ...` message
    /// is deterministic (Go iterates a map, whose order is random).
    #[error(
        "[{collection}] failed to delete due to existing relation references: {}",
        references.join(", ")
    )]
    CollectionReferences {
        /// The collection that was about to be deleted.
        collection: String,
        /// Referencing collection names, sorted.
        references: Vec<String>,
    },
}

impl Error {
    /// Builds a typed API error (PocketBase's `router.NewApiError` family).
    ///
    /// The handling hook site renders `status`/`message`/`data` as the whole
    /// response envelope; see [`Error::Api`].
    #[must_use]
    pub fn api(status: u16, message: impl Into<String>, data: serde_json::Value) -> Self {
        Self::Api {
            status,
            message: message.into(),
            data,
        }
    }

    /// Builds a plain hook/plugin failure (PocketBase's `return err`).
    ///
    /// Equivalent to writing the [`Error::Hook`] variant directly, which the
    /// audit found at 30+ call sites. The stage that triggered the hook still
    /// decides the response envelope; this only names the constructor.
    #[must_use]
    pub fn hook(message: impl Into<String>) -> Self {
        Self::Hook(message.into())
    }

    /// Builds PocketBase's single-field validation envelope.
    ///
    /// Go's `router.NewBadRequestError(message, errData)` with
    /// `errData = validation.Errors{"email": validation.Errors{...}}` answers
    /// `400` with the handler's message and a `data` object holding the field
    /// error. The Rust equivalent of `validation.NewError(code, msg)` is
    /// `{"code": code, "message": <sentenized msg>}`, matching
    /// [`ferrobase_schema::ValidationError::to_json`].
    ///
    /// The envelope message is PocketBase's default `400` text because this
    /// constructor has no operation context (a record handler's
    /// `"Failed to create record."` lives at the call site). `Field` is used
    /// verbatim: dotted paths such as `"fields.3.name"` are not nested (the
    /// collection endpoint nests them itself).
    #[must_use]
    pub fn validation_field(
        field: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let message = message.into();
        let leaf = serde_json::json!({
            "code": code.into(),
            "message": ferrobase_schema::error::sentenize(&message),
        });
        let mut data = serde_json::Map::new();
        data.insert(field.into(), leaf);
        Self::Api {
            status: BAD_REQUEST,
            message: DEFAULT_API_MESSAGE.to_owned(),
            data: serde_json::Value::Object(data),
        }
    }
}

impl From<ferrobase_schema::ValidationError> for Error {
    /// Renders one schema validation error as PocketBase's `400` envelope.
    ///
    /// Go's `ToApiError(NewBadRequestError("", err))` keeps the default `400`
    /// message and serializes a wrapped `validation.Errors` tree into `data`.
    /// The `path` is the field key (`""` means "no field": the envelope keeps
    /// `data: {}`, exactly like `safeErrorsData` for an unkeyed error).
    fn from(error: ferrobase_schema::ValidationError) -> Self {
        let mut data = serde_json::Map::new();
        if !error.path.is_empty() {
            data.insert(error.path.clone(), error.to_json());
        }
        Self::Api {
            status: BAD_REQUEST,
            message: DEFAULT_API_MESSAGE.to_owned(),
            data: serde_json::Value::Object(data),
        }
    }
}

impl From<serde_json::Error> for Error {
    /// Renders a JSON parse failure as PocketBase's default `400`.
    ///
    /// Go handlers that return a bare `json.Unmarshal` error reach `ToApiError`
    /// and become `NewBadRequestError("", err)`; the parser detail is not part
    /// of the response, so it is logged here instead of injected into `data`.
    fn from(error: serde_json::Error) -> Self {
        tracing::debug!(%error, "mapping a serde_json error to PocketBase's default 400 envelope");
        Self::Api {
            status: BAD_REQUEST,
            message: DEFAULT_API_MESSAGE.to_owned(),
            data: serde_json::Value::Object(serde_json::Map::new()),
        }
    }
}

impl From<ferrobase_record::RecordError> for Error {
    /// Renders a record-model failure as PocketBase's default `400`.
    ///
    /// `RecordError` covers programming-level mismatches (unknown field, typed
    /// setter on the wrong field kind, invalid value). PocketBase has no
    /// counterpart envelope for those, so a bare error keeps the router's
    /// default `400` with empty `data`; the detail is logged.
    fn from(error: ferrobase_record::RecordError) -> Self {
        tracing::debug!(%error, "mapping a record error to PocketBase's default 400 envelope");
        Self::Api {
            status: BAD_REQUEST,
            message: DEFAULT_API_MESSAGE.to_owned(),
            data: serde_json::Value::Object(serde_json::Map::new()),
        }
    }
}

/// Result alias for core operations.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn api_error_carries_status_message_and_data() {
        let error = Error::api(403, "nope", json!({"reason": "x"}));
        match &error {
            Error::Api {
                status,
                message,
                data,
            } => {
                assert_eq!(*status, 403);
                assert_eq!(message, "nope");
                assert_eq!(data, &json!({"reason": "x"}));
            }
            other => panic!("expected an Error::Api, got {other:?}"),
        }
        assert_eq!(error.to_string(), "api error: nope");
    }

    #[test]
    fn hook_names_the_plain_variant() {
        let error = Error::hook(format!("boom: {}", 1));
        assert!(matches!(error, Error::Hook(message) if message == "boom: 1"));
    }

    #[test]
    fn validation_field_builds_pocketbase_data_leaf() {
        let error = Error::validation_field("email", "validation_invalid_email", "invalid email");
        match error {
            Error::Api {
                status,
                message,
                data,
            } => {
                assert_eq!(status, 400);
                assert_eq!(message, DEFAULT_API_MESSAGE);
                assert_eq!(
                    data,
                    json!({"email": {"code": "validation_invalid_email", "message": "Invalid email."}})
                );
            }
            other => panic!("expected an Error::Api, got {other:?}"),
        }
    }

    #[test]
    fn schema_validation_error_becomes_a_400_validation_envelope() {
        let error = Error::from(
            ferrobase_schema::ValidationError::new("validation_required", "cannot be blank")
                .at("email"),
        );
        match error {
            Error::Api {
                status,
                message,
                data,
            } => {
                assert_eq!(status, 400);
                assert_eq!(message, DEFAULT_API_MESSAGE);
                assert_eq!(
                    data,
                    json!({"email": {"code": "validation_required", "message": "Cannot be blank."}})
                );
            }
            other => panic!("expected an Error::Api, got {other:?}"),
        }

        // An unkeyed validation error keeps `data: {}` like Go's safeErrorsData.
        let error = Error::from(ferrobase_schema::ValidationError::new(
            "validation_required",
            "cannot be blank",
        ));
        assert!(matches!(error, Error::Api { data, .. } if data == json!({})));
    }

    #[test]
    fn bare_errors_keep_the_router_default_400_envelope() {
        let json_error = serde_json::from_str::<serde_json::Value>("{").expect_err("invalid json");
        let error = Error::from(json_error);
        assert!(
            matches!(error, Error::Api { status: 400, message, data } if message == DEFAULT_API_MESSAGE && data == json!({}))
        );

        let record_error = ferrobase_record::RecordError::UnknownField("missing".to_owned());
        let error = Error::from(record_error);
        assert!(
            matches!(error, Error::Api { status: 400, message, data } if message == DEFAULT_API_MESSAGE && data == json!({}))
        );
    }
}
