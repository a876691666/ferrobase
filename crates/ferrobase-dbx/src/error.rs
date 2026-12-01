/// Errors produced while building an expression or executing a query.
///
/// The variants are intentionally small and comparable: tests and callers can
/// match on the failure kind without depending on `rusqlite` error internals.
/// Database failures keep their message only, so the same value is usable from
/// synchronous builders and asynchronous execution.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum DbxError {
    /// A `{:name}` placeholder had no matching entry in [`crate::Params`].
    #[error("missing dbx parameter `{0}`")]
    MissingParam(String),
    /// A `{:` placeholder was opened but never closed with `}`.
    #[error("unterminated dbx placeholder in expression")]
    UnterminatedPlaceholder,
    /// A placeholder such as `{:}` did not contain a parameter name.
    #[error("empty dbx parameter name")]
    EmptyParamName,
    /// A placeholder name was empty after trimming.
    #[error("invalid dbx parameter name `{0}`")]
    InvalidParamName(String),
    /// SQLite cannot express a requested schema change with `ALTER TABLE`.
    #[error("unsupported SQLite DDL: {0}")]
    UnsupportedDdl(String),
    /// A DDL definition was structurally invalid (empty or conflicting names,
    /// an empty column list, ...).
    #[error("invalid DDL: {0}")]
    InvalidDdl(String),
    /// A database operation failed; the message comes from `ferrobase-db`.
    #[error("database error: {0}")]
    Database(String),
    /// A query was interrupted because its cancellation token fired.
    ///
    /// This is caller-initiated and is checked inside SQLite's progress
    /// handler, so it also covers CPU-bound statements that never yield.
    #[error("query cancelled")]
    Cancelled,
    /// SQLite reported `SQLITE_BUSY` or `SQLITE_LOCKED`.
    ///
    /// The lock-wait budget is [`ferrobase_db::Database::busy_timeout`]; this
    /// variant tells callers they can retry instead of treating the failure as
    /// a generic database error.
    #[error("database is busy or locked")]
    Busy,
    /// A read exceeded PocketBase's `--queryTimeout` budget.
    #[error("query exceeded the {timeout:?} deadline")]
    QueryTimeout {
        /// The configured per-query budget that expired.
        timeout: std::time::Duration,
    },
    /// A query was expected to return one row but the result set was empty.
    #[error("query returned no rows")]
    NoRows,
    /// A SELECT had no table name; call [`crate::SelectQuery::from_table`].
    #[error("select query has no table; call `from_table` first")]
    MissingTable,
    /// A rendered query had no SQL text.
    #[error("SQL statement is empty")]
    EmptySql,
    /// An INSERT or UPDATE was built without any columns.
    #[error("at least one column value is required")]
    EmptyParams,
    /// An UPSERT was built with a conflict target that is not in the columns.
    ///
    /// SQLite requires the conflict target to reference an inserted column, so
    /// this cannot be rendered as `ON CONFLICT (...) DO UPDATE`.
    #[error("upsert conflict target `{0}` is not one of the inserted columns")]
    UnknownConflictTarget(String),
    /// An ORDER BY term contained more than a column and an optional direction.
    #[error("invalid ORDER BY term `{0}`; expected \"column\", \"column ASC\" or \"column DESC\"")]
    InvalidOrderBy(String),
    /// A selected row had no column with this name.
    #[error("row has no column `{0}`")]
    MissingColumn(String),
    /// A row index was outside the returned columns.
    #[error("row index {0} is out of bounds")]
    IndexOutOfBounds(usize),
    /// A value could not be converted to the requested Rust type.
    #[error("cannot convert {actual} value to {expected}")]
    InvalidValue {
        /// The Rust type or shape the caller asked for.
        expected: &'static str,
        /// The SQLite/JSON value that was actually returned.
        actual: &'static str,
    },
    /// A raw expression used explicit `?N` placeholders, which cannot be
    /// safely rebased when the fragment is composed into a larger statement.
    #[error("raw expressions must use anonymous `?` placeholders, not `?N`")]
    ExplicitRawPlaceholder,
    /// A raw expression had a different number of `?` placeholders and values.
    #[error("raw expression has {placeholders} `?` placeholders but {params} values")]
    RawParamCountMismatch {
        /// Number of anonymous `?` placeholders in the SQL text.
        placeholders: usize,
        /// Number of values supplied.
        params: usize,
    },
    /// A JSON field value could not be serialized or parsed.
    ///
    /// Produced by [`crate::Json`] when `serde_json` rejects a value (for
    /// example a map with non-string keys on export, or malformed JSON text on
    /// load).
    #[error("invalid JSON field value: {0}")]
    InvalidJson(String),
}

impl From<ferrobase_db::Error> for DbxError {
    fn from(error: ferrobase_db::Error) -> Self {
        // Map the typed `ferrobase_db` variants before falling back to the
        // display string: busy, timeout and cancellation must stay matchable
        // without parsing messages.
        match error {
            ferrobase_db::Error::Cancelled => Self::Cancelled,
            ferrobase_db::Error::QueryTimeout { timeout } => Self::QueryTimeout { timeout },
            ferrobase_db::Error::Sqlite(rusqlite::Error::SqliteFailure(inner, _))
                if matches!(
                    inner.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                Self::Busy
            }
            other => Self::Database(other.to_string()),
        }
    }
}

/// Result type used by the expression builders, queries and row scanning.
pub type Result<T> = std::result::Result<T, DbxError>;
