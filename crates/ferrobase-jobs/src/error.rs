//! Error type shared by every Ferrobase jobs primitive.
//!
//! The variants are deliberately coarse: the API layer maps them onto
//! PocketBase's `{"status":..,"message":..,"data":{}}` envelope and the
//! `Display` strings are the raw error text that PocketBase appends to its
//! messages (e.g. `"Failed to create backup. Raw error: ..."`).

use thiserror::Error;

/// Convenient alias for results produced by this crate.
pub type Result<T> = std::result::Result<T, JobsError>;

/// Errors returned by the cron, backup, mailer and logs primitives.
#[derive(Debug, Error)]
pub enum JobsError {
    /// A cron expression could not be parsed or a job could not be registered.
    #[error("invalid cron expression: {0}")]
    Cron(String),

    /// No cron job is registered under the requested id.
    #[error("missing or invalid cron job {0:?}")]
    JobNotFound(String),

    /// The scheduler ticker was requested outside of a tokio runtime.
    #[error("no tokio runtime available to start the cron scheduler")]
    NoRuntime,

    /// A backup name is not a safe basename (path separators, `..`, ...).
    #[error("invalid backup name {0:?}: {1}")]
    InvalidBackupName(String, String),

    /// The requested backup file does not exist.
    #[error("missing or invalid backup file {0:?}")]
    BackupNotFound(String),

    /// Another backup or restore operation is already in progress.
    #[error("try again later - another backup/restore operation has already been started: {0}")]
    Busy(String),

    /// The archive is not a usable PocketBase backup (missing `data.db`, ...).
    #[error("invalid backup archive {0:?}: {1}")]
    InvalidArchive(String, String),

    /// The backups filesystem (local directory or S3 bucket) failed.
    #[error("backup storage error: {0}")]
    BackupStorage(String),

    /// A zip entry tried to escape the extraction directory (zip slip).
    #[error("path traversal detected in archive entry {0:?}")]
    PathTraversal(String),

    /// Building or sending a mail message failed.
    #[error("mail error: {0}")]
    Mail(String),

    /// Reading or writing the `_logs` table failed.
    #[error("log storage error: {0}")]
    Logs(String),

    /// Filesystem failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Zip archive failure.
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),

    /// SQLite failure (`_logs` helpers and live database snapshots).
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// JSON (de)serialization failure.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl JobsError {
    /// Returns a short, stable machine-readable kind used for API error
    /// mapping and logs.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Cron(_) => "cron",
            Self::JobNotFound(_) => "cron_not_found",
            Self::NoRuntime => "no_runtime",
            Self::InvalidBackupName(_, _) => "backup_name",
            Self::BackupNotFound(_) => "backup_not_found",
            Self::Busy(_) => "busy",
            Self::InvalidArchive(_, _) => "backup_archive",
            Self::BackupStorage(_) => "backup_storage",
            Self::PathTraversal(_) => "path_traversal",
            Self::Mail(_) => "mail",
            Self::Logs(_) => "logs",
            Self::Io(_) => "io",
            Self::Zip(_) => "zip",
            Self::Sqlite(_) => "sqlite",
            Self::Json(_) => "json",
        }
    }

    /// Wraps an arbitrary error into [`JobsError::BackupStorage`].
    pub fn storage(err: impl std::fmt::Display) -> Self {
        Self::BackupStorage(err.to_string())
    }

    /// Wraps an arbitrary error into [`JobsError::Mail`].
    pub fn mail(err: impl std::fmt::Display) -> Self {
        Self::Mail(err.to_string())
    }

    /// Wraps an arbitrary error into [`JobsError::Logs`].
    pub fn logs(err: impl std::fmt::Display) -> Self {
        Self::Logs(err.to_string())
    }

    /// Wraps an arbitrary error into [`JobsError::InvalidArchive`].
    pub fn archive(name: impl Into<String>, err: impl std::fmt::Display) -> Self {
        Self::InvalidArchive(name.into(), err.to_string())
    }
}
