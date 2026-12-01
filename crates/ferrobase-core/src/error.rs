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

/// Result alias for core operations.
pub type Result<T> = std::result::Result<T, Error>;
