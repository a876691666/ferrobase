//! Typed errors for schema models, validation and physical table synchronization.

use std::fmt;

/// A single PocketBase-style validation error.
///
/// The `path` is a dotted path into the offending model (`"name"`,
/// `"fields.3.name"`, `"options.authToken.duration"`, ...), `code` matches the
/// error code PocketBase returns in `data.<field>.code` and `message` matches
/// its user facing text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ValidationError {
    /// Dotted path of the invalid value.
    #[serde(default)]
    pub path: String,
    /// PocketBase-compatible error code (e.g. `validation_required`).
    pub code: String,
    /// User facing error message.
    pub message: String,
    /// Optional PocketBase `params` object (`invalidFiles`, `maxSelect`,
    /// `maxSize`, ...). It is emitted next to `code`/`message` when present,
    /// exactly like PocketBase's `SafeErrorParamsResolver`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Map<String, serde_json::Value>>,
}

impl ValidationError {
    /// Creates a new validation error with an empty path.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: String::new(),
            code: code.into(),
            message: message.into(),
            params: None,
        }
    }

    /// Attaches PocketBase's `params` object to the error.
    pub fn with_params(
        mut self,
        params: impl IntoIterator<Item = (impl Into<String>, serde_json::Value)>,
    ) -> Self {
        self.params = Some(
            params
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        );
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
    /// `params` is only included when the error carries non-empty params.
    pub fn to_json(&self) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert("code".to_owned(), serde_json::json!(self.code));
        object.insert("message".to_owned(), serde_json::json!(self.message));
        if let Some(params) = &self.params
            && !params.is_empty()
        {
            object.insert(
                "params".to_owned(),
                serde_json::Value::Object(params.clone()),
            );
        }
        serde_json::Value::Object(object)
    }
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
