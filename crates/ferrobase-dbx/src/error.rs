/// Errors produced while building a dbx expression.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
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
}

/// Result type used by the expression builder.
pub type Result<T> = std::result::Result<T, DbxError>;
