//! Typed errors for schema models, validation and physical table synchronization.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value;

/// A single PocketBase-style validation error.
///
/// The `path` is a dotted path into the offending model (`"name"`,
/// `"fields.3.name"`, `"options.authToken.duration"`, ...), `code` matches the
/// error code PocketBase returns in `data.<field>.code` and `message` matches
/// its user facing text. `params` carries Go's `SafeErrorParamsResolver`
/// values (e.g. `{"min": 0}` for `validation_min_number_constraint`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ValidationError {
    /// Dotted path of the invalid value.
    #[serde(default)]
    pub path: String,
    /// PocketBase-compatible error code (e.g. `validation_required`).
    pub code: String,
    /// User facing error message.
    pub message: String,
    /// Optional template parameters PocketBase exposes in `data.<field>.params`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, Value>,
    /// Go's raw `validation.Error.Error()` text when it cannot be derived by
    /// inverse-sentenizing [`Self::message`] (e.g. the password field's
    /// `"Must be at least 8 character(s)"`, which is capitalized but has no
    /// trailing period). `None` falls back to the regular inverse transform.
    #[serde(default, skip_serializing)]
    pub raw_message: Option<String>,
}

impl ValidationError {
    /// Creates a new validation error with an empty path.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: String::new(),
            code: code.into(),
            message: message.into(),
            params: BTreeMap::new(),
            raw_message: None,
        }
    }

    /// Overrides the text logged as the request log's `details` leaf.
    ///
    /// Go stores the raw `validation.Error.Error()` value, which is not always
    /// the sentenized API message with its first letter lowercased (the
    /// password field's length errors are capitalized and have no period).
    #[must_use]
    pub fn with_raw_message(mut self, raw_message: impl Into<String>) -> Self {
        self.raw_message = Some(raw_message.into());
        self
    }

    /// Returns Go's raw error text for the request log.
    ///
    /// Falls back to `None` when the caller should use the generic
    /// inverse-sentenize transform.
    #[must_use]
    pub fn go_raw_message(&self) -> Option<&str> {
        self.raw_message.as_deref()
    }

    /// Attaches Go's `SetParams` map, exposed as `data.<field>.params`.
    #[must_use]
    pub fn with_params<K, V>(mut self, params: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<Value>,
    {
        self.params = params
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
        self
    }

    /// Returns a copy of the error with the given path.
    pub fn at(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// Shorthand for a `validation_required` error.
    pub fn required(path: impl Into<String>) -> Self {
        Self::new("validation_required", "Cannot be blank.").at(path)
    }

    /// Renders the error as PocketBase's `{"code": ..., "message": ...}` object.
    ///
    /// Go's `resolveSafeErrorItem` sentenizes the rendered message and only
    /// adds `params` when the error exposes a non-empty parameter map.
    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("code".to_owned(), Value::String(self.code.clone()));
        object.insert(
            "message".to_owned(),
            Value::String(sentenize(&self.message)),
        );
        if !self.params.is_empty() {
            object.insert(
                "params".to_owned(),
                Value::Object(self.params.clone().into_iter().collect()),
            );
        }
        Value::Object(object)
    }
}

/// Applies PocketBase's `inflector.Sentenize`: trim, capitalize the first
/// character and terminate with `.`/`?`/`!` when there is no final punctuation.
#[must_use]
pub fn sentenize(value: &str) -> String {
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

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            write!(f, "{}: {}", self.code, self.message)
        } else {
            write!(f, "{}: {}: {}", self.path, self.code, self.message)
        }
    }
}

impl std::error::Error for ValidationError {}

/// Errors emitted by the schema crate.
#[derive(Debug, thiserror::Error)]
pub enum SchemaError {
    /// A single validation failure.
    #[error(transparent)]
    Validation(#[from] ValidationError),

    /// Multiple validation failures collected while validating a collection.
    #[error("validation failed with {} error(s)", .0.len())]
    ValidationErrors(Vec<ValidationError>),

    /// JSON (de)serialization failure.
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// SQLite failure.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// A field JSON object carried an unknown or missing `type`.
    #[error("unknown or missing field type: {0}")]
    UnknownFieldType(String),

    /// A collection JSON object carried an unknown or missing `type`.
    #[error("unknown or missing collection type: {0}")]
    UnknownCollectionType(String),

    /// An index expression could not be parsed into a valid `CREATE INDEX`.
    #[error("invalid index expression: {0}")]
    InvalidIndex(String),

    /// A view query is missing or references multiple statements.
    #[error("invalid view query: {0}")]
    InvalidViewQuery(String),

    /// A SQL identifier is not usable as a table/column name.
    #[error("invalid SQL identifier: {0}")]
    InvalidIdentifier(String),

    /// A field type does not support the requested operation.
    #[error("invalid field type: {0}")]
    InvalidFieldType(String),

    /// A collection JSON value has an invalid shape.
    #[error("invalid collection value: {0}")]
    InvalidCollection(String),
}

impl SchemaError {
    /// Returns all collected validation errors, if the error is a validation error.
    pub fn validation_errors(&self) -> Vec<ValidationError> {
        match self {
            SchemaError::Validation(err) => vec![err.clone()],
            SchemaError::ValidationErrors(errs) => errs.clone(),
            _ => Vec::new(),
        }
    }

    /// Returns `true` if the error is a validation failure.
    pub fn is_validation(&self) -> bool {
        matches!(
            self,
            SchemaError::Validation(_) | SchemaError::ValidationErrors(_)
        )
    }
}

impl From<Vec<ValidationError>> for SchemaError {
    fn from(errors: Vec<ValidationError>) -> Self {
        match errors.len() {
            0 => {
                SchemaError::Validation(ValidationError::new("validation_unknown", "Unknown error"))
            }
            1 => match errors.into_iter().next() {
                Some(err) => SchemaError::Validation(err),
                None => SchemaError::Validation(ValidationError::new(
                    "validation_unknown",
                    "Unknown error",
                )),
            },
            _ => SchemaError::ValidationErrors(errors),
        }
    }
}

impl From<SchemaError> for Vec<ValidationError> {
    fn from(err: SchemaError) -> Self {
        err.validation_errors()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn to_json_matches_go_safe_error_item() {
        // Go-observed record validation envelopes (`POST .../records`):
        // `{"code":"validation_min_number_constraint",
        //   "message":"Must be greater or equal than 0.","params":{"min":0}}`
        // and `{"code":"validation_invalid_value",
        //   "message":"Invalid value nope.","params":{"value":"nope"}}`.
        let number = ValidationError::new(
            "validation_min_number_constraint",
            "Must be greater or equal than 0",
        )
        .with_params([("min", json!(0))]);
        assert_eq!(
            number.to_json(),
            json!({
                "code": "validation_min_number_constraint",
                "message": "Must be greater or equal than 0.",
                "params": {"min": 0},
            })
        );

        let select = ValidationError::new("validation_invalid_value", "Invalid value nope")
            .with_params([("value", json!("nope"))]);
        assert_eq!(
            select.to_json(),
            json!({
                "code": "validation_invalid_value",
                "message": "Invalid value nope.",
                "params": {"value": "nope"},
            })
        );

        // Errors without params keep the two-key shape.
        assert_eq!(
            ValidationError::required("title").to_json(),
            json!({"code": "validation_required", "message": "Cannot be blank."})
        );
    }

    #[test]
    fn sentenize_matches_go_inflector() {
        assert_eq!(sentenize("  lower case message!  "), "Lower case message!");
        assert_eq!(sentenize("Already terminated?"), "Already terminated?");
        assert_eq!(
            sentenize("must be a valid email address"),
            "Must be a valid email address."
        );
        assert_eq!(sentenize(""), "");
    }
}
