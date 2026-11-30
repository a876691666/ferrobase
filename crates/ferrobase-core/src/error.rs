//! Process-wide error type.

use crate::config::ConfigError;

/// Core error type.
#[derive(Debug, thiserror::Error)]
pub enum Error {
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
    /// Settings load/save failure.
    #[error("settings error: {0}")]
    Settings(String),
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
}

/// Result alias for core operations.
pub type Result<T> = std::result::Result<T, Error>;
