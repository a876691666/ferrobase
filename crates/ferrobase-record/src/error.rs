//! Errors returned by the record model and the dynamic proxy.

use ferrobase_schema::FieldType;

/// An error produced while reading or mutating a [`crate::Record`].
///
/// The variants distinguish the three failure classes the model cares about:
/// an unknown schema field ([`RecordError::UnknownField`]), a typed setter
/// applied to the wrong field kind ([`RecordError::TypeMismatch`]) and an
/// invalid value for a typed setter ([`RecordError::InvalidValue`]).
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// A schema-only operation was used with a field that the collection does
    /// not define.
    ///
    /// `Record::set` never returns this error: unknown fields are stored as
    /// custom data. It is returned by [`crate::Record::try_set`] and by the
    /// typed setters, which only accept collection fields.
    #[error("unknown schema field {0:?}")]
    UnknownField(String),

    /// A typed setter was used on a field of an incompatible PocketBase type.
    #[error("field {field:?} is a {actual} field and does not accept the {setter} setter")]
    TypeMismatch {
        /// Field name passed to the setter.
        field: String,
        /// Actual type declared by the collection.
        actual: FieldType,
        /// Human readable setter name (`"string"`, `"bool"`, ...).
        setter: &'static str,
    },

    /// A typed setter received a value that cannot be represented by the
    /// target field (for example an unparsable date).
    #[error("invalid value for field {field:?}: {message}")]
    InvalidValue {
        /// Field name passed to the setter.
        field: String,
        /// Why the value was rejected.
        message: String,
    },

    /// [`crate::Record::from_json`] received a non-object JSON value.
    #[error("record data must be a JSON object")]
    NotAnObject,

    /// A record's `expand` entry was present but was not a JSON object.
    #[error("record `expand` value must be a JSON object")]
    InvalidExpand,

    /// The supplied JSON text could not be parsed.
    #[error("invalid record JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// A database error surfaced through the shared dbx error type.
    ///
    /// The foundational record model does not execute queries yet; the
    /// conversion is wired so the future save/query pipeline can reuse this
    /// error type without a breaking change.
    #[error(transparent)]
    Dbx(#[from] ferrobase_dbx::DbxError),

    /// A filter/rule error surfaced through the shared filter error type.
    ///
    /// Like [`RecordError::Dbx`], this conversion is reserved for the future
    /// save pipeline (validation rules and `@request.*` binding).
    #[error(transparent)]
    Filter(#[from] ferrobase_filter::FilterError),
}

/// An error produced by a [`crate::RecordProxy`] implementation.
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    /// The record belongs to a different table than the proxy was created for.
    ///
    /// This is the error a typed projection should surface when a caller hands
    /// it a record from an unrelated collection.
    #[error("record table {actual:?} does not match proxy table {expected:?}")]
    TableMismatch {
        /// Table name the proxy was created for.
        expected: String,
        /// Table name of the supplied record.
        actual: String,
    },

    /// A record-model operation failed while proxying.
    #[error(transparent)]
    Record(#[from] RecordError),
}
