//! High-level, layout-aware record file storage.
//!
//! The on-disk layout is exactly PocketBase's:
//!
//! ```text
//! <data_dir>/
//!   storage/
//!     <collectionId>/
//!       <recordId>/
//!         <filename>                      # original upload
//!         <filename>.attrs                # blob metadata sidecar
//!         thumbs_<filename>/
//!           100x100_<filename>            # lazily generated thumbnail
//!           100x100_<filename>.attrs
//! ```
//!
//! `collectionId/recordId` is PocketBase's `Record.BaseFilesPath()`, and
//! `thumbs_<filename>/<size>_<filename>` is the path built by
//! `apis/file.go:download`. Because the layout and the `.attrs` sidecars are
//! identical, Ferrobase can serve an existing `pb_data/storage` directory and
//! PocketBase can serve one written by Ferrobase.
//!
//! Thumbnails are *not* generated on upload (PocketBase generates them on the
//! first request that asks for them); call [`Storage::ensure_thumb`] from the
//! download handler.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::error::{Result, StorageError};
use crate::mime;
use crate::name;
use crate::object_store::{
    LocalObjectStore, META_ORIGINAL_FILENAME, ObjectBody, ObjectInfo, ObjectStore, WriteOptions,
};
use crate::thumbs::{self, ThumbOptions, ThumbSize};

/// Maximum number of bytes of the original filename persisted in the
/// `.attrs` sidecar (Go's `UploadFile` truncation).
pub const MAX_STORED_ORIGINAL_NAME_BYTES: usize = 255;

/// The bytes and original filename of a new upload.
///
/// The declared `content_type` is only used as a hint when content detection
/// cannot classify the payload; PocketBase itself ignores the client-declared
/// multipart content type and always uses detection.
#[derive(Debug, Clone)]
pub struct Upload {
    /// Raw uploaded bytes.
    pub bytes: Vec<u8>,
    /// Filename as sent by the client (unsanitized).
    pub original_name: String,
    /// Optional client-declared content type.
    pub content_type: Option<String>,
}

impl Upload {
    /// Creates an upload from bytes and the client-provided filename.
    pub fn new(bytes: impl Into<Vec<u8>>, original_name: impl Into<String>) -> Self {
        Upload {
            bytes: bytes.into(),
            original_name: original_name.into(),
            content_type: None,
        }
    }

    /// Sets the client-declared content type hint.
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }

    /// Size of the upload in bytes.
    pub fn size(&self) -> i64 {
        self.bytes.len() as i64
    }
}

/// Options for [`Storage::save`].
#[derive(Debug, Clone)]
pub struct SaveOptions {
    /// Maximum allowed size in bytes. Defaults to PocketBase's 5 MiB
    /// [`crate::DEFAULT_MAX_FILE_SIZE`]; set to `None` to disable the check.
    pub max_size: Option<i64>,
    /// Allowed mime types (`FileField.MimeTypes`). Empty means "no
    /// restriction".
    pub allowed_mime_types: Vec<String>,
}

impl Default for SaveOptions {
    fn default() -> Self {
        SaveOptions {
            max_size: Some(crate::DEFAULT_MAX_FILE_SIZE),
            allowed_mime_types: Vec::new(),
        }
    }
}

impl SaveOptions {
    /// Options with no size or mime restrictions.
    pub fn unlimited() -> Self {
        SaveOptions {
            max_size: None,
            allowed_mime_types: Vec::new(),
        }
    }

    /// Overrides the maximum allowed size.
    pub fn with_max_size(mut self, max_size: i64) -> Self {
        self.max_size = Some(max_size);
        self
    }

    /// Sets the mime allow-list.
    pub fn with_allowed_mime_types(
        mut self,
        types: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.allowed_mime_types = types.into_iter().map(Into::into).collect();
        self
    }
}

/// Options for [`Storage::local_with_options`].
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalOptions {
    /// Whether written files are `fsync`ed before being renamed into place.
    ///
    /// Defaults to `false`, which is what PocketBase's `fileblob` driver does:
    /// it never calls `Sync`, neither for the blob nor for the `.attrs`
    /// sidecar, and it never fsyncs the parent directory. The
    /// temp-file-plus-rename sequence already guarantees that readers never
    /// observe a partially written file; fsyncing only adds crash durability.
    ///
    /// Set this to `true` to trade upload latency for durability: without it a
    /// machine crash can lose the most recently acknowledged uploads, exactly
    /// like PocketBase.
    pub fsync: bool,
}

/// A file successfully stored for a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    /// Normalized (safe) filename, including the random suffix.
    pub name: String,
    /// Original client filename (truncated to 255 bytes).
    pub original_name: String,
    /// Size in bytes.
    pub size: i64,
    /// Stored content type.
    pub content_type: String,
    /// Flat storage key (`collectionId/recordId/filename`).
    pub key: String,
}

/// Stored file bytes.
#[derive(Debug, Clone)]
pub struct StoredFileData {
    /// Filename (not including the collection/record path).
    pub name: String,
    /// File bytes.
    pub data: Vec<u8>,
    /// Stored content type.
    pub content_type: String,
    /// Size in bytes.
    pub size: i64,
    /// Last modification time when available.
    pub modified: Option<SystemTime>,
    /// Original upload filename from the sidecar, when available.
    pub original_name: Option<String>,
}

/// A stored file opened for streaming instead of being read into memory.
///
/// Returned by [`Storage::open`] / [`Storage::open_thumb`]. The body is a
/// seekable [`ObjectBody`]: for local storage it is a real file handle, so the
/// bytes reach the HTTP response without ever being buffered, and `Range`
/// requests seek and stream just the requested slice.
#[derive(Debug)]
pub struct StoredFileReader {
    /// Filename (not including the collection/record path).
    pub name: String,
    /// Stored content type.
    pub content_type: String,
    /// Size in bytes.
    pub size: i64,
    /// Last modification time when available.
    pub modified: Option<SystemTime>,
    /// Original upload filename from the sidecar, when available.
    pub original_name: Option<String>,
    /// Seekable/streamable body.
    pub body: ObjectBody,
}

impl StoredFileReader {
    /// Size of the body in bytes.
    pub fn len(&self) -> u64 {
        self.body.len()
    }

    /// Returns `true` when the body is empty.
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
    }

    /// Returns `true` when the bytes stream from a local file.
    pub fn is_streaming(&self) -> bool {
        self.body.is_file()
    }
}

/// Metadata of a stored file (no body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFileAttributes {
    /// Filename (not including the collection/record path).
    pub name: String,
    /// Flat storage key.
    pub key: String,
    /// Stored content type.
    pub content_type: String,
    /// Size in bytes.
    pub size: i64,
    /// Last modification time when available.
    pub modified: Option<SystemTime>,
    /// Original upload filename from the sidecar, when available.
    pub original_name: Option<String>,
}

/// A thumbnail that either already existed or was generated on demand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbFileInfo {
    /// Thumbnail filename (`100x100_<original filename>`).
    pub name: String,
    /// Flat storage key of the thumbnail.
    pub key: String,
    /// Thumbnail content type.
    pub content_type: String,
    /// Thumbnail size in bytes.
    pub size: i64,
    /// Last modification time of the stored thumbnail, when available.
    ///
    /// PocketBase serves thumbnails as regular files, so this is the value
    /// `Last-Modified`/`If-Modified-Since` must use for `?thumb=` responses.
    pub modified: Option<SystemTime>,
}

/// Returns the storage root for a PocketBase data directory
/// (`<data_dir>/storage`).
pub fn storage_root(data_dir: impl AsRef<Path>) -> PathBuf {
    data_dir.as_ref().join(crate::STORAGE_DIR_NAME)
}

/// Builds and validates the record directory key `<collectionId>/<recordId>`.
pub fn record_key(collection_id: &str, record_id: &str) -> Result<String> {
    name::validate_component(collection_id)?;
    name::validate_component(record_id)?;
    Ok(format!("{collection_id}/{record_id}"))
}

/// Builds and validates the file key
/// `<collectionId>/<recordId>/<filename>`.
pub fn file_key(collection_id: &str, record_id: &str, filename: &str) -> Result<String> {
    name::validate_filename(filename)?;
    Ok(format!(
        "{}/{}",
        record_key(collection_id, record_id)?,
        filename
    ))
}

/// Builds and validates the thumbnail directory key
/// `<collectionId>/<recordId>/thumbs_<filename>`.
pub fn thumbs_dir_key(collection_id: &str, record_id: &str, filename: &str) -> Result<String> {
    name::validate_filename(filename)?;
    Ok(format!(
        "{}/{}",
        record_key(collection_id, record_id)?,
        thumbs::thumbs_dir_name(filename)
    ))
}

/// Builds and validates the thumbnail key
/// `<collectionId>/<recordId>/thumbs_<filename>/<size>_<filename>`.
pub fn thumb_key(
    collection_id: &str,
    record_id: &str,
    filename: &str,
    size: &ThumbSize,
) -> Result<String> {
    Ok(format!(
        "{}/{}",
        thumbs_dir_key(collection_id, record_id, filename)?,
        thumbs::thumb_filename(size, filename)
    ))
}

/// Record-file storage on top of an [`ObjectStore`].
///
/// The store is shared behind an `Arc`, so this type is cheap to clone and can
/// be shared between the API handlers.
#[derive(Clone)]
pub struct Storage {
    store: Arc<dyn ObjectStore>,
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Storage").finish_non_exhaustive()
    }
}

impl Storage {
    /// Opens local storage rooted at `<data_dir>/storage`, creating it when
    /// missing.
    ///
    /// Written files are written to a temporary file and renamed into place
    /// (never torn) but *not* `fsync`ed, matching PocketBase's `fileblob`
    /// driver; see [`LocalOptions::fsync`] to opt into durability.
    pub fn local(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::local_with_options(data_dir, LocalOptions::default())
    }

    /// Opens local storage with explicit options.
    pub fn local_with_options(data_dir: impl AsRef<Path>, options: LocalOptions) -> Result<Self> {
        let store = LocalObjectStore::with_fsync(storage_root(data_dir), options.fsync)?;
        Ok(Storage {
            store: Arc::new(store),
        })
    }

    /// Wraps an existing object store (used for the future S3 backend and for
    /// tests).
    pub fn with_object_store(store: Arc<dyn ObjectStore>) -> Self {
        Storage { store }
    }

    /// Returns the underlying object store.
    pub fn object_store(&self) -> &dyn ObjectStore {
        self.store.as_ref()
    }

    /// Whether files live in a remote object store (S3).
    ///
    /// A local `open` yields a seekable file handle without reading, whereas a
    /// remote `open` starts a streamed `GET Object`; handlers use this to
    /// decide whether a metadata-only lookup (`HEAD`) comes first or whether
    /// the body-carrying request can resolve the metadata itself.
    pub fn is_remote(&self) -> bool {
        self.store.is_remote()
    }

    /// Stores an upload for a record and returns the normalized file info.
    ///
    /// Steps, mirroring PocketBase:
    ///
    /// 1. reject uploads above [`SaveOptions::max_size`] (zero-byte uploads
    ///    are valid and stored like PocketBase stores them);
    /// 2. detect the content type from the bytes (client hints are ignored
    ///    unless detection is inconclusive);
    /// 3. enforce [`SaveOptions::allowed_mime_types`];
    /// 4. normalize the filename (random suffix, snake_case, safe extension);
    /// 5. write the bytes and the `.attrs` sidecar atomically.
    pub fn save(
        &self,
        collection_id: &str,
        record_id: &str,
        upload: Upload,
        options: &SaveOptions,
    ) -> Result<StoredFile> {
        let size = upload.size();
        if let Some(max_size) = options.max_size
            && size > max_size
        {
            return Err(StorageError::TooLarge {
                size,
                max: max_size,
            });
        }

        let content_type = effective_content_type(&upload);
        if !mime::mime_allowed(&content_type, &options.allowed_mime_types) {
            return Err(StorageError::MimeRejected {
                detected: content_type,
                allowed: options.allowed_mime_types.clone(),
            });
        }

        let original_name = truncate_original_name(&upload.original_name);

        // Like Go's `normalizeName`, the random suffix makes the name unique;
        // there is no pre-flight existence check (which would cost an extra
        // `HEAD` on S3 for every upload and is not what PocketBase does).
        let name = name::normalize_filename_with_content(&upload.original_name, &upload.bytes);
        let key = file_key(collection_id, record_id, &name)?;

        let write_options = WriteOptions::new(content_type.clone())
            .with_metadata(META_ORIGINAL_FILENAME, original_name.clone());
        self.store.write(&key, &upload.bytes, &write_options)?;

        Ok(StoredFile {
            name,
            original_name,
            size,
            content_type,
            key,
        })
    }

    /// Reads a stored record file.
    pub fn read(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
    ) -> Result<StoredFileData> {
        let key = file_key(collection_id, record_id, filename)?;
        let object = self.store.read(&key)?;
        Ok(StoredFileData {
            name: filename.to_string(),
            data: object.data,
            content_type: object.attributes.content_type,
            size: object.attributes.size,
            modified: object.attributes.modified,
            original_name: object
                .attributes
                .metadata
                .get(META_ORIGINAL_FILENAME)
                .cloned(),
        })
    }

    /// Opens a stored record file for streaming.
    ///
    /// Unlike [`Storage::read`] this never buffers the body: local storage
    /// returns a seekable file handle and S3 returns a ranged stream, so a
    /// download (and each `Range` slice) uses bounded memory. Opening does not
    /// transfer bytes for local storage; a remote open starts a `GET Object`
    /// whose body should only be consumed when bytes are actually sent
    /// (`HEAD`/`304`/`412` stay body-free by resolving metadata first).
    pub fn open(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
    ) -> Result<StoredFileReader> {
        self.open_range(collection_id, record_id, filename, 0)
    }

    /// [`Storage::open`] starting at a byte offset.
    ///
    /// For S3 this is a single `GET Object` with `Range: bytes=<offset>-`, so
    /// a range download never pulls (or buffers) the leading bytes.
    pub fn open_range(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
        offset: u64,
    ) -> Result<StoredFileReader> {
        let key = file_key(collection_id, record_id, filename)?;
        self.open_key_range(&key, filename.to_string(), offset)
    }

    fn open_key_range(&self, key: &str, name: String, offset: u64) -> Result<StoredFileReader> {
        let reader = self.store.open_range(key, offset)?;
        Ok(StoredFileReader {
            name,
            content_type: reader.attributes.content_type,
            size: reader.attributes.size,
            modified: reader.attributes.modified,
            original_name: reader
                .attributes
                .metadata
                .get(META_ORIGINAL_FILENAME)
                .cloned(),
            body: reader.body,
        })
    }

    /// Returns metadata for a stored record file without reading its body.
    pub fn attributes(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
    ) -> Result<StoredFileAttributes> {
        let key = file_key(collection_id, record_id, filename)?;
        let attributes = self.store.attributes(&key)?;
        Ok(StoredFileAttributes {
            name: filename.to_string(),
            key,
            content_type: attributes.content_type,
            size: attributes.size,
            modified: attributes.modified,
            original_name: attributes.metadata.get(META_ORIGINAL_FILENAME).cloned(),
        })
    }

    /// Returns `true` when the record file exists.
    pub fn exists(&self, collection_id: &str, record_id: &str, filename: &str) -> Result<bool> {
        let key = file_key(collection_id, record_id, filename)?;
        self.store.exists(&key)
    }

    /// Deletes a record file together with its `.attrs` sidecar and every
    /// generated thumbnail.
    ///
    /// Returns [`StorageError::NotFound`] when the file does not exist; the
    /// record file field implementation in PocketBase ignores that error.
    pub fn delete(&self, collection_id: &str, record_id: &str, filename: &str) -> Result<()> {
        let key = file_key(collection_id, record_id, filename)?;
        self.store.delete(&key)?;

        let thumbs_prefix = format!("{}/", thumbs_dir_key(collection_id, record_id, filename)?);
        if let Err(err) = self.store.delete_prefix(&thumbs_prefix)
            && !err.is_not_found()
        {
            return Err(err);
        }
        Ok(())
    }

    /// Deletes every file stored for a record (`<collectionId>/<recordId>/`).
    ///
    /// Returns the deleted keys. Deleting a record directory that does not
    /// exist succeeds with an empty list, matching PocketBase's
    /// `DeletePrefix` behavior.
    pub fn delete_record_dir(&self, collection_id: &str, record_id: &str) -> Result<Vec<String>> {
        let prefix = format!("{}/", record_key(collection_id, record_id)?);
        self.store.delete_prefix(&prefix)
    }

    /// Deletes every file stored for a collection (`<collectionId>/`).
    ///
    /// This is what PocketBase's `deleteStoragePrefix` does when a collection
    /// is deleted. Returns the deleted keys.
    pub fn delete_collection_dir(&self, collection_id: &str) -> Result<Vec<String>> {
        name::validate_component(collection_id)?;
        self.store.delete_prefix(&format!("{collection_id}/"))
    }

    /// Removes the record directory when it contains no files, like
    /// `FileField.deleteEmptyRecordDir`.
    ///
    /// Returns `true` when a directory was removed.
    pub fn delete_empty_record_dir(&self, collection_id: &str, record_id: &str) -> Result<bool> {
        let key = record_key(collection_id, record_id)?;
        if !self.store.is_empty_dir(&key)? {
            return Ok(false);
        }
        match self.store.delete(&key) {
            Ok(()) => Ok(true),
            Err(err) if err.is_not_found() => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Returns `true` when the record directory has no files.
    pub fn is_empty_record_dir(&self, collection_id: &str, record_id: &str) -> Result<bool> {
        self.store
            .is_empty_dir(&record_key(collection_id, record_id)?)
    }

    /// Lists every object under an arbitrary storage prefix (flat, sorted).
    ///
    /// Prefer [`Storage::list_record_files`] for record file fields, which
    /// excludes thumbnails and sidecars.
    pub fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>> {
        self.store.list(prefix)
    }

    /// Lists the record's original files (excludes `.attrs` sidecars and
    /// `thumbs_*/` thumbnails), sorted by name.
    pub fn list_record_files(
        &self,
        collection_id: &str,
        record_id: &str,
    ) -> Result<Vec<StoredFileAttributes>> {
        let record = record_key(collection_id, record_id)?;
        let prefix = format!("{record}/");
        let mut files = Vec::new();
        for info in self.store.list(&prefix)? {
            let Some(relative) = info.key.strip_prefix(&prefix) else {
                continue;
            };
            // Original files live directly in the record directory.
            if relative.is_empty() || relative.contains('/') {
                continue;
            }
            if relative.starts_with(crate::THUMBS_DIR_PREFIX) {
                continue;
            }
            let attributes = self.store.attributes(&info.key)?;
            files.push(StoredFileAttributes {
                name: relative.to_string(),
                key: info.key,
                content_type: attributes.content_type,
                size: attributes.size,
                modified: attributes.modified,
                original_name: attributes.metadata.get(META_ORIGINAL_FILENAME).cloned(),
            });
        }
        Ok(files)
    }

    /// Returns `true` when the thumbnail already exists on disk.
    pub fn thumb_exists(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
        size: &ThumbSize,
    ) -> Result<bool> {
        self.store
            .exists(&thumb_key(collection_id, record_id, filename, size)?)
    }

    /// Returns the thumbnail for a record file, generating and storing it on
    /// first use (PocketBase's lazily created thumbnails).
    ///
    /// Returns `Ok(None)` when the file is not an image type PocketBase
    /// thumbnails ([`mime::IMAGE_CONTENT_TYPES`]); the download handler then
    /// falls back to the original file. [`StorageError::Thumbnail`] is
    /// returned when decoding/encoding fails.
    pub fn ensure_thumb(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
        size: &ThumbSize,
        options: &ThumbOptions,
    ) -> Result<Option<ThumbFileInfo>> {
        self.ensure_thumb_with_source(collection_id, record_id, filename, size, options, None)
    }

    /// [`Storage::ensure_thumb`] with the original file's content type already
    /// resolved by the caller.
    ///
    /// The download handler always looks the original up first (it needs the
    /// attributes to decide whether the `thumb` query value is servable), so
    /// passing that content type avoids a second `HEAD Object` on S3 while
    /// preserving the same decisions.
    pub fn ensure_thumb_with_source(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
        size: &ThumbSize,
        options: &ThumbOptions,
        original_content_type: Option<&str>,
    ) -> Result<Option<ThumbFileInfo>> {
        let original_key = file_key(collection_id, record_id, filename)?;
        let original_content_type = match original_content_type {
            Some(content_type) => content_type.to_owned(),
            None => self.store.attributes(&original_key)?.content_type,
        };
        if !mime::is_image_content_type(&original_content_type) {
            return Ok(None);
        }

        let key = thumb_key(collection_id, record_id, filename, size)?;
        let name = thumbs::thumb_filename(size, filename);

        // One metadata lookup decides both existence and mtime. Go's
        // `Exists` + reader attributes would be two calls; the attributes
        // call carries the same information (and a missing object is just as
        // conclusive).
        match self.store.attributes(&key) {
            Ok(attributes) => {
                return Ok(Some(ThumbFileInfo {
                    name,
                    key,
                    content_type: attributes.content_type,
                    size: attributes.size,
                    modified: attributes.modified,
                }));
            }
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error),
        }

        let source = self.store.read(&original_key)?;
        let thumbnail =
            thumbs::generate_thumbnail(&source.data, &original_content_type, size, options)?;
        self.store.write(
            &key,
            &thumbnail.data,
            &WriteOptions::new(thumbnail.content_type.clone()),
        )?;

        // Re-read the stored object so the returned metadata (and, notably,
        // the mtime used by HTTP validators) is the one of the bytes now on
        // disk, exactly like a subsequent `read_thumb`.
        let attributes = self.store.attributes(&key)?;
        Ok(Some(ThumbFileInfo {
            name,
            key,
            content_type: attributes.content_type,
            size: attributes.size,
            modified: attributes.modified,
        }))
    }

    /// Reads an already generated thumbnail.
    ///
    /// Thumbnails are created lazily by [`Storage::ensure_thumb`]; this method
    /// only fetches the stored object, so it returns [`StorageError::NotFound`]
    /// when the thumbnail has not been generated yet. It is the read half used
    /// by the download handler after `ensure_thumb` reported `Some`.
    pub fn read_thumb(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
        size: &ThumbSize,
    ) -> Result<StoredFileData> {
        let key = thumb_key(collection_id, record_id, filename, size)?;
        let name = thumbs::thumb_filename(size, filename);
        let object = self.store.read(&key)?;
        Ok(StoredFileData {
            name,
            data: object.data,
            content_type: object.attributes.content_type,
            size: object.attributes.size,
            modified: object.attributes.modified,
            original_name: object
                .attributes
                .metadata
                .get(META_ORIGINAL_FILENAME)
                .cloned(),
        })
    }

    /// Opens an already generated thumbnail for streaming.
    ///
    /// The streaming counterpart of [`Storage::read_thumb`]; see
    /// [`Storage::open`].
    pub fn open_thumb(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
        size: &ThumbSize,
    ) -> Result<StoredFileReader> {
        self.open_thumb_range(collection_id, record_id, filename, size, 0)
    }

    /// [`Storage::open_thumb`] starting at a byte offset.
    pub fn open_thumb_range(
        &self,
        collection_id: &str,
        record_id: &str,
        filename: &str,
        size: &ThumbSize,
        offset: u64,
    ) -> Result<StoredFileReader> {
        let key = thumb_key(collection_id, record_id, filename, size)?;
        let name = thumbs::thumb_filename(size, filename);
        self.open_key_range(&key, name, offset)
    }

    /// Copies a stored object, preserving content type and metadata.
    pub fn copy(&self, source_key: &str, dest_key: &str) -> Result<()> {
        self.store.copy(source_key, dest_key)
    }
}

/// Chooses the content type stored for an upload.
///
/// Detection always wins; the client-declared type is only used when the bytes
/// are unrecognizable (so a legacy client that uploads e.g. a proprietary
/// format can still declare its type).
///
/// PocketBase stores the `mimetype` library's detection result verbatim, which
/// means:
///
/// - a zero-byte upload is stored as plain `text/plain` (the library's
///   fallback for empty input, regardless of the client-declared type);
/// - textual detection results carry an explicit `charset=utf-8` parameter
///   (`text/plain; charset=utf-8`, `text/html; charset=utf-8`, ...).
///
/// Keeping those exact values in the `.attrs` sidecar makes Ferrobase-written
/// data directories byte-compatible with PocketBase-written ones (and keeps
/// the S3 object `Content-Type` identical).
pub fn effective_content_type(upload: &Upload) -> String {
    if upload.bytes.is_empty() {
        return mime::TEXT_PLAIN.to_string();
    }
    let detected = mime::detect_content_type_with_name(&upload.bytes, &upload.original_name);
    let content_type = if detected != mime::OCTET_STREAM {
        detected
    } else {
        match upload.content_type.as_deref() {
            Some(declared) if !declared.trim().is_empty() => mime::normalize_mime(declared),
            _ => detected,
        }
    };
    if content_type.starts_with("text/") && !content_type.contains("charset=") {
        return format!("{content_type}; charset=utf-8");
    }
    content_type
}

/// Truncates the original filename to [`MAX_STORED_ORIGINAL_NAME_BYTES`]
/// without splitting a UTF-8 code point.
fn truncate_original_name(original_name: &str) -> String {
    if original_name.len() <= MAX_STORED_ORIGINAL_NAME_BYTES {
        return original_name.to_string();
    }
    let mut end = MAX_STORED_ORIGINAL_NAME_BYTES;
    while end > 0 && !original_name.is_char_boundary(end) {
        end -= 1;
    }
    original_name[..end].to_string()
}
