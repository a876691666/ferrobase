//! Typed errors shared by the storage, thumbnail, content-type and token layers.

/// Errors returned by the file storage layer.
///
/// The variants are intentionally narrow so that the API layer can map them to
/// PocketBase's error envelopes without string matching:
///
/// | Variant | PocketBase equivalent |
/// | --- | --- |
/// | [`StorageError::NotFound`] | `404 File not found.` |
/// | [`StorageError::InvalidName`] | `400` validation error |
/// | [`StorageError::TooLarge`] | `validation_file_size_limit` |
/// | [`StorageError::MimeRejected`] | `validation_invalid_mime_type` |
/// | [`StorageError::EmptyFile`] | not returned by `Storage::save` (PocketBase accepts empty uploads) |
/// | [`StorageError::InvalidThumbSize`] | `400` invalid `thumb` query value |
/// | [`StorageError::Backend`] | `500` (upstream object-store failure) |
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    /// The requested file does not exist.
    #[error("file not found: {0}")]
    NotFound(String),

    /// A record/collection id, file name or storage key is not a safe relative
    /// path (path traversal, absolute path, control characters, reserved name).
    #[error("invalid file name or path: {0}")]
    InvalidName(String),

    /// The upload exceeds the configured maximum size in bytes.
    #[error("file is too large: {size} bytes exceeds the maximum allowed {max} bytes")]
    TooLarge {
        /// Actual size in bytes.
        size: i64,
        /// Configured maximum size in bytes.
        max: i64,
    },

    /// The detected mime type is not part of the configured allow-list.
    #[error("file type {detected:?} is not allowed (allowed: {allowed:?})")]
    MimeRejected {
        /// The effective (detected) mime type.
        detected: String,
        /// The allow-list that rejected it.
        allowed: Vec<String>,
    },

    /// An empty byte slice was supplied to a caller that requires content.
    ///
    /// [`crate::Storage::save`] no longer returns this: PocketBase stores and
    /// serves zero-byte uploads, so empty uploads are accepted there. The
    /// variant is kept for explicit emptiness checks (and API stability).
    #[error("cannot store an empty file")]
    EmptyFile,

    /// A thumbnail size string is malformed or has no dimensions.
    #[error("invalid thumbnail size: {0}")]
    InvalidThumbSize(String),

    /// Thumbnail decoding/scaling/encoding failed.
    #[error("thumbnail generation failed: {0}")]
    Thumbnail(String),

    /// A remote/object-store backend request failed.
    ///
    /// The message is already shaped like the backend's own error (for S3 it
    /// mirrors Go's `s3.ResponseError`, e.g.
    /// `"403 AccessDenied: ...\n(RAW: ...)"`), so API handlers can surface it
    /// without rewriting it.
    #[error("{0}")]
    Backend(String),

    /// An underlying filesystem operation failed.
    ///
    /// `std::io::ErrorKind::NotFound` is mapped to [`StorageError::NotFound`]
    /// by all storage entry points, so this variant means a real IO failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// The `.attrs` sidecar could not be parsed or serialized.
    #[error("invalid blob attributes: {0}")]
    Attrs(String),

    /// A blocking task could not be joined (async wrapper only).
    #[error("background task failed: {0}")]
    TaskJoin(String),
}

impl StorageError {
    /// Returns `true` for [`StorageError::NotFound`].
    pub fn is_not_found(&self) -> bool {
        matches!(self, StorageError::NotFound(_))
    }

    /// Maps `std::io::ErrorKind::NotFound` to [`StorageError::NotFound`],
    /// keeping every other IO error as [`StorageError::Io`].
    pub(crate) fn from_io(key: &str, err: std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::NotFound {
            StorageError::NotFound(key.to_string())
        } else {
            StorageError::Io(err)
        }
    }
}

/// Convenience alias used across the crate.
pub type Result<T> = std::result::Result<T, StorageError>;
