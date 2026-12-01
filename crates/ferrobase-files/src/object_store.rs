//! Object-store abstraction and its local filesystem implementation.
//!
//! The abstraction mirrors PocketBase's `tools/filesystem/blob` package: a
//! store maps flat `/`-separated keys to byte blobs with a content type and
//! free-form metadata. The local implementation additionally persists that
//! metadata in `<filename>.attrs` sidecar files, byte-compatible with Go's
//! `fileblob` driver, so that a `pb_data/storage` directory can be shared with
//! PocketBase in both directions.
//!
//! Object keys never reach the filesystem without validation: every component
//! is checked by [`crate::name::validate_component`], symlinks anywhere along
//! the key are refused, and the resolved parent directory must stay inside the
//! store root.
//!
//! [`S3ObjectStore`] provides the same abstraction on top of an S3-compatible
//! bucket; see [`crate::s3`] for the SigV4 client it is built on.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use base64::Engine as _;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder, Runtime};

use crate::ATTRS_EXT;
use crate::error::{Result, StorageError};
use crate::name;
use crate::s3::{S3Client, S3Error, S3PutOptions};

/// Metadata key holding the original upload filename (Go's
/// `filesystem.MetadataOriginalName`).
pub const META_ORIGINAL_FILENAME: &str = "original-filename";

/// Prefix used for in-directory temporary files created by atomic writes.
///
/// Such files are never returned by [`ObjectStore::list`]; they are renamed to
/// their final name before the write completes.
pub const TEMP_FILE_PREFIX: &str = ".ferrobase-tmp-";

/// Options for [`ObjectStore::write`].
#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    /// Content type stored alongside the object (`application/octet-stream`
    /// when empty).
    pub content_type: String,
    /// Free-form metadata (PocketBase stores `original-filename` here).
    pub metadata: BTreeMap<String, String>,
}

impl WriteOptions {
    /// Creates write options with the given content type and no metadata.
    pub fn new(content_type: impl Into<String>) -> Self {
        WriteOptions {
            content_type: content_type.into(),
            metadata: BTreeMap::new(),
        }
    }

    /// Adds (or replaces) a metadata entry.
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }
}

/// Attributes of a stored object.
#[derive(Debug, Clone)]
pub struct ObjectAttributes {
    /// Flat `/`-separated key relative to the store root.
    pub key: String,
    /// Stored content type (never empty).
    pub content_type: String,
    /// Size in bytes.
    pub size: i64,
    /// Last modification time when the backend exposes one.
    pub modified: Option<SystemTime>,
    /// Free-form metadata.
    pub metadata: BTreeMap<String, String>,
}

/// Content plus attributes of a stored object.
#[derive(Debug, Clone)]
pub struct ObjectData {
    /// Raw bytes.
    pub data: Vec<u8>,
    /// Attributes recorded at read time.
    pub attributes: ObjectAttributes,
}

impl ObjectData {
    /// Convenience accessor for the stored content type.
    pub fn content_type(&self) -> &str {
        &self.attributes.content_type
    }

    /// Convenience accessor for the original upload filename, when recorded.
    pub fn original_filename(&self) -> Option<&str> {
        self.attributes
            .metadata
            .get(META_ORIGINAL_FILENAME)
            .map(String::as_str)
    }
}

/// An object body handed out by [`ObjectStore::open`].
///
/// The local backend returns [`ObjectBody::File`]: a seekable handle that
/// streams the bytes on demand, so serving a 50 MiB file never buffers it.
/// The S3 backend returns [`ObjectBody::Remote`]: a seekable body that pulls
/// bounded chunks from a `GET Object` (a `Range` request when the caller
/// opened at an offset) and issues a new ranged request if the body is seeked
/// backwards. [`ObjectBody::Buffered`] remains for in-memory callers.
#[derive(Debug)]
pub enum ObjectBody {
    /// A real file on disk, seekable without reading it into memory.
    File(fs::File),
    /// An in-memory body used by backends without a seekable stream.
    Buffered(Cursor<Vec<u8>>),
    /// A seekable body streamed from a remote object store (S3).
    Remote(RemoteObject),
}

impl ObjectBody {
    /// Returns `true` when the body streams from disk instead of memory.
    pub fn is_file(&self) -> bool {
        matches!(self, ObjectBody::File(_))
    }

    /// Returns `true` when the body is streamed (locally or remotely) instead
    /// of being fully resident in memory.
    pub fn is_streaming(&self) -> bool {
        matches!(self, ObjectBody::File(_) | ObjectBody::Remote(_))
    }

    /// Total number of bytes in the body.
    pub fn len(&self) -> u64 {
        match self {
            ObjectBody::File(file) => file.metadata().map(|metadata| metadata.len()).unwrap_or(0),
            ObjectBody::Buffered(cursor) => cursor.get_ref().len() as u64,
            ObjectBody::Remote(remote) => remote.len(),
        }
    }

    /// Returns `true` when the body is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Consumes the body, returning the underlying file when it is seekable.
    pub fn into_file(self) -> Option<fs::File> {
        match self {
            ObjectBody::File(file) => Some(file),
            ObjectBody::Buffered(_) | ObjectBody::Remote(_) => None,
        }
    }

    /// Consumes the body, returning the buffered bytes when it is not a file.
    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            ObjectBody::File(_) | ObjectBody::Remote(_) => None,
            ObjectBody::Buffered(cursor) => Some(cursor.into_inner()),
        }
    }
}

impl Read for ObjectBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            ObjectBody::File(file) => file.read(buf),
            ObjectBody::Buffered(cursor) => cursor.read(buf),
            ObjectBody::Remote(remote) => remote.read(buf),
        }
    }
}

impl Seek for ObjectBody {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        match self {
            ObjectBody::File(file) => file.seek(position),
            ObjectBody::Buffered(cursor) => cursor.seek(position),
            ObjectBody::Remote(remote) => remote.seek(position),
        }
    }
}

/// Buffered number of chunks held ahead of the consumer of a remote body.
const REMOTE_STREAM_BUFFER: usize = crate::s3::OBJECT_STREAM_BUFFER;

/// A seekable object body streamed from S3.
///
/// The object is never buffered in memory: reads pull bounded chunks from a
/// `GET Object` (with a `Range: bytes=<offset>-` header when the body was
/// opened at an offset, see [`ObjectStore::open_range`]). Seeking discards the
/// active stream; the next read starts a fresh ranged request at the new
/// position, so backwards seeks re-fetch only the bytes they need. Dropping
/// the body stops the transfer.
pub struct RemoteObject {
    client: Arc<S3Client>,
    key: String,
    size: u64,
    position: u64,
    stream: Option<RemoteStream>,
    pending: Option<PendingChunk>,
}

struct RemoteStream {
    receiver: tokio::sync::mpsc::Receiver<std::result::Result<Vec<u8>, S3Error>>,
}

struct PendingChunk {
    data: Vec<u8>,
    consumed: usize,
}

impl std::fmt::Debug for RemoteObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteObject")
            .field("key", &self.key)
            .field("size", &self.size)
            .field("position", &self.position)
            .field("streaming", &self.stream.is_some())
            .finish()
    }
}

impl RemoteObject {
    fn new(
        client: Arc<S3Client>,
        key: String,
        size: u64,
        offset: u64,
        receiver: tokio::sync::mpsc::Receiver<std::result::Result<Vec<u8>, S3Error>>,
    ) -> Self {
        RemoteObject {
            client,
            key,
            size,
            position: offset,
            stream: Some(RemoteStream { receiver }),
            pending: None,
        }
    }

    fn len(&self) -> u64 {
        self.size
    }

    /// Starts a new `GET Object` stream at [`RemoteObject::position`].
    fn start_stream(&mut self) -> std::io::Result<()> {
        let (sender, receiver) = tokio::sync::mpsc::channel(REMOTE_STREAM_BUFFER);
        let client = Arc::clone(&self.client);
        let key = self.key.clone();
        let offset = self.position;
        s3_runtime().spawn(async move {
            match client.stream_object(&key, offset, &sender).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    let _ = sender
                        .send(Err(S3Error::Transport(
                            "the S3 object disappeared while it was being read".to_owned(),
                        )))
                        .await;
                }
                Err(error) => {
                    let _ = sender.send(Err(error)).await;
                }
            }
        });
        self.stream = Some(RemoteStream { receiver });
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(pending) = self.pending.as_mut() {
                let available = pending.data.len() - pending.consumed;
                let take = available.min(buf.len());
                buf[..take]
                    .copy_from_slice(&pending.data[pending.consumed..pending.consumed + take]);
                pending.consumed += take;
                if pending.consumed == pending.data.len() {
                    self.pending = None;
                }
                self.position += take as u64;
                return Ok(take);
            }
            if self.position >= self.size {
                return Ok(0);
            }
            if self.stream.is_none() {
                self.start_stream()?;
            }
            let receiver = &mut self
                .stream
                .as_mut()
                .expect("the remote stream was just started")
                .receiver;
            // `read` is only reached from blocking contexts (the API layer
            // pumps bodies in `spawn_blocking`); `blocking_recv` keeps the
            // consumer's thread parked instead of busy-spinning.
            match receiver.blocking_recv() {
                Some(Ok(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    self.pending = Some(PendingChunk {
                        data: chunk,
                        consumed: 0,
                    });
                }
                Some(Err(error)) => {
                    self.stream = None;
                    return Err(std::io::Error::other(error.to_string()));
                }
                None => {
                    self.stream = None;
                    if self.position >= self.size {
                        return Ok(0);
                    }
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "the remote object ended before the promised size",
                    ));
                }
            }
        }
    }

    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        let target = match position {
            std::io::SeekFrom::Start(offset) => i64::try_from(offset).unwrap_or(i64::MAX),
            std::io::SeekFrom::Current(delta) => i64::try_from(self.position)
                .unwrap_or(i64::MAX)
                .saturating_add(delta),
            std::io::SeekFrom::End(delta) => i64::try_from(self.size)
                .unwrap_or(i64::MAX)
                .saturating_add(delta),
        };
        if target < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot seek before the start of the object",
            ));
        }
        // Like Go's blob.Reader, seeking past the end clamps to EOF; the next
        // read then returns 0 instead of issuing a doomed ranged request.
        let target = u64::try_from(target).unwrap_or(u64::MAX).min(self.size);
        if target != self.position {
            self.stream = None;
            self.pending = None;
        }
        self.position = target;
        Ok(self.position)
    }
}

/// An object body plus the attributes captured when it was opened.
#[derive(Debug)]
pub struct ObjectReader {
    /// Attributes recorded at open time.
    pub attributes: ObjectAttributes,
    /// Seekable/streamable body.
    pub body: ObjectBody,
}

impl ObjectReader {
    /// Size of the body in bytes.
    pub fn len(&self) -> u64 {
        self.body.len()
    }

    /// Returns `true` when the body is empty.
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
    }
}

/// Listing entry returned by [`ObjectStore::list`].
#[derive(Debug, Clone)]
pub struct ObjectInfo {
    /// Flat `/`-separated key relative to the store root.
    pub key: String,
    /// Size in bytes.
    pub size: i64,
    /// Last modification time when the backend exposes one.
    pub modified: Option<SystemTime>,
}

/// A blob store keyed by flat `/`-separated paths.
///
/// Implementations must:
///
/// - reject keys that are not relative, contain `..`, empty components,
///   control characters or trailing separators;
/// - never follow symlinks outside the store root;
/// - return [`StorageError::NotFound`] for missing objects.
///
/// Production implementations are [`LocalObjectStore`] (the default) and
/// [`S3ObjectStore`] (used when `settings.s3.enabled` is set).
pub trait ObjectStore: Send + Sync {
    /// Returns `true` when `key` exists and is a regular object.
    fn exists(&self, key: &str) -> Result<bool>;

    /// Returns attributes for `key` without reading the object body.
    fn attributes(&self, key: &str) -> Result<ObjectAttributes>;

    /// Reads the object body and attributes.
    fn read(&self, key: &str) -> Result<ObjectData>;

    /// Opens the object for streaming and returns a seekable body plus its
    /// attributes.
    ///
    /// Unlike [`ObjectStore::read`] this must not force the whole object into
    /// memory when the backend can stream it: [`LocalObjectStore`] returns a
    /// real file handle and [`S3ObjectStore`] returns a ranged stream, so a
    /// download of an arbitrarily large object uses bounded memory and range
    /// requests read only the requested slice.
    ///
    /// The trait has no async variant; the S3 backend starts its transfer on
    /// the dedicated S3 runtime and hands back a streaming body. Callers
    /// should only call `open` when the bytes are actually going to be sent
    /// (never for `HEAD`, `304` or `412` responses).
    fn open(&self, key: &str) -> Result<ObjectReader>;

    /// Opens the object for streaming starting at `offset`.
    ///
    /// This is [`ObjectStore::open`] with a byte offset: the local backend
    /// seeks the file handle without reading, and the S3 backend issues a
    /// single `GET Object` with `Range: bytes=<offset>-` so a `Range` download
    /// transfers only the requested tail. The returned attributes always
    /// describe the **whole** object (size, content type, metadata).
    ///
    /// The default implementation opens and seeks, which is exact for body
    /// types that can seek without a transfer.
    fn open_range(&self, key: &str, offset: u64) -> Result<ObjectReader> {
        let mut reader = self.open(key)?;
        if offset > 0 {
            reader.body.seek(SeekFrom::Start(offset))?;
        }
        Ok(reader)
    }

    /// Atomically writes `data`, replacing any existing object.
    fn write(&self, key: &str, data: &[u8], options: &WriteOptions) -> Result<()>;

    /// Deletes `key`; returns [`StorageError::NotFound`] when it is missing.
    fn delete(&self, key: &str) -> Result<()>;

    /// Deletes every object whose key starts with `prefix`.
    ///
    /// Returns the keys that were deleted. An empty prefix is rejected so a
    /// bug cannot wipe the whole store by accident.
    fn delete_prefix(&self, prefix: &str) -> Result<Vec<String>>;

    /// Lists every object whose key starts with `prefix` (recursively),
    /// sorted lexicographically. An empty prefix lists the whole store.
    ///
    /// [`LocalObjectStore`] resolves and validates the prefix's directory like
    /// a storage key, so absolute and `..` prefixes are rejected instead of
    /// escaping the store.
    fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>>;

    /// Copies `source_key` to `dest_key`, preserving content type and
    /// metadata. Overwrites the destination.
    fn copy(&self, source_key: &str, dest_key: &str) -> Result<()>;

    /// Whether the backend is remote (S3) rather than the local filesystem.
    ///
    /// Callers use this to decide between metadata-only lookups and opening
    /// the body: opening a local file is free (a handle, no read) while
    /// opening a remote body buffers it until the backend can stream.
    fn is_remote(&self) -> bool {
        false
    }

    /// Returns `true` when no objects exist under the `dir` prefix.
    ///
    /// A trailing `/` is implied, matching PocketBase's `IsEmptyDir`.
    fn is_empty_dir(&self, dir: &str) -> Result<bool> {
        let prefix = if dir.is_empty() || dir.ends_with('/') {
            dir.to_string()
        } else {
            format!("{dir}/")
        };
        Ok(self.list(&prefix)?.is_empty())
    }
}

/// Local filesystem object store rooted at a single directory.
///
/// The root is canonicalized on construction and every operation verifies that
/// the resolved path stays below it. Writes go to a temporary file in the
/// destination directory, are optionally `fsync`ed, and are then renamed into
/// place so readers never observe a partially written file.
pub struct LocalObjectStore {
    root: PathBuf,
    fsync: bool,
}

impl LocalObjectStore {
    /// Opens (and creates when missing) a store rooted at `root`.
    ///
    /// `fsync` defaults to `false` (PocketBase's `fileblob` never fsyncs); see
    /// [`LocalObjectStore::with_fsync`].
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        Self::with_fsync(root, false)
    }

    /// Opens a store and controls whether written files are `fsync`ed before
    /// the rename.
    ///
    /// Disabling `fsync` is faster but a crash may lose the most recent
    /// uploads (the rename is still atomic, so files are never torn).
    /// `false` matches PocketBase's `fileblob` driver, which never fsyncs.
    pub fn with_fsync(root: impl AsRef<Path>, fsync: bool) -> Result<Self> {
        let root = root.as_ref();
        fs::create_dir_all(root).map_err(StorageError::Io)?;
        let root = fs::canonicalize(root).map_err(StorageError::Io)?;
        Ok(LocalObjectStore { root, fsync })
    }

    /// Returns the canonical store root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns whether writes are `fsync`ed.
    pub fn fsync_enabled(&self) -> bool {
        self.fsync
    }

    /// Returns the absolute path for `key`, refusing unsafe keys and symlinked
    /// path components.
    pub fn path_for_key(&self, key: &str) -> Result<PathBuf> {
        name::validate_key(key)?;
        self.refuse_symlinked_components(key)?;
        Ok(self.root.join(key))
    }

    fn refuse_symlinked_components(&self, key: &str) -> Result<()> {
        let mut current = self.root.clone();
        for component in key.split('/') {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(StorageError::InvalidName(format!(
                        "storage key {key:?} traverses a symbolic link"
                    )));
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(err) => return Err(StorageError::Io(err)),
            }
        }
        Ok(())
    }

    fn ensure_contained(&self, path: &Path) -> Result<()> {
        let canonical = fs::canonicalize(path).map_err(StorageError::Io)?;
        if !canonical.starts_with(&self.root) {
            return Err(StorageError::InvalidName(format!(
                "path {} escapes the storage root",
                path.display()
            )));
        }
        Ok(())
    }

    fn attrs_path(path: &Path) -> PathBuf {
        let mut raw = path.as_os_str().to_owned();
        raw.push(ATTRS_EXT);
        PathBuf::from(raw)
    }

    fn read_attrs(path: &Path) -> Result<BlobAttrs> {
        match fs::read(Self::attrs_path(path)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|err| StorageError::Attrs(format!("{}: {err}", path.display()))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BlobAttrs::default()),
            Err(err) => Err(StorageError::Io(err)),
        }
    }

    fn content_type_for(key: &str, attrs: &BlobAttrs) -> String {
        if !attrs.content_type.trim().is_empty() {
            return attrs.content_type.clone();
        }
        // PocketBase returns "application/octet-stream" when the sidecar is
        // missing; deriving the type from the extension is a deliberate
        // superset that only differs for stores written by other tools.
        mime_guess::from_path(key)
            .first_raw()
            .unwrap_or(crate::mime::OCTET_STREAM)
            .to_string()
    }

    fn write_inner(&self, key: &str, data: &[u8], options: &WriteOptions) -> Result<()> {
        let path = self.path_for_key(key)?;
        let parent = path
            .parent()
            .ok_or_else(|| StorageError::InvalidName(format!("key {key:?} has no parent")))?;
        fs::create_dir_all(parent).map_err(StorageError::Io)?;
        self.ensure_contained(parent)?;

        let temp_path = parent.join(format!("{TEMP_FILE_PREFIX}{}", name::random_string(16)));
        let attrs_temp = parent.join(format!("{TEMP_FILE_PREFIX}{}", name::random_string(16)));
        let attrs_target = Self::attrs_path(&path);

        let result = (|| -> Result<()> {
            {
                let mut file = fs::File::create(&temp_path).map_err(StorageError::Io)?;
                file.write_all(data).map_err(StorageError::Io)?;
                file.flush().map_err(StorageError::Io)?;
                if self.fsync {
                    file.sync_all().map_err(StorageError::Io)?;
                }
            }

            let attrs = BlobAttrs {
                content_type: if options.content_type.trim().is_empty() {
                    crate::mime::OCTET_STREAM.to_string()
                } else {
                    options.content_type.clone()
                },
                metadata: if options.metadata.is_empty() {
                    None
                } else {
                    Some(options.metadata.clone())
                },
                md5: base64::engine::general_purpose::STANDARD.encode(Md5::digest(data)),
                ..BlobAttrs::default()
            };
            {
                let encoded = serde_json::to_vec(&attrs)
                    .map_err(|err| StorageError::Attrs(err.to_string()))?;
                let mut file = fs::File::create(&attrs_temp).map_err(StorageError::Io)?;
                file.write_all(&encoded).map_err(StorageError::Io)?;
                file.flush().map_err(StorageError::Io)?;
                if self.fsync {
                    file.sync_all().map_err(StorageError::Io)?;
                }
            }

            fs::rename(&temp_path, &path).map_err(StorageError::Io)?;
            fs::rename(&attrs_temp, &attrs_target).map_err(StorageError::Io)?;

            if self.fsync {
                sync_dir(parent);
            }
            Ok(())
        })();

        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
            let _ = fs::remove_file(&attrs_temp);
        }
        result
    }
}

/// Syncs a directory entry so a rename survives a crash. Ignored on platforms
/// where directories cannot be opened as files.
fn sync_dir(path: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = fs::File::open(path) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

impl ObjectStore for LocalObjectStore {
    fn exists(&self, key: &str) -> Result<bool> {
        let path = self.path_for_key(key)?;
        match fs::metadata(&path) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(StorageError::Io(err)),
        }
    }

    fn attributes(&self, key: &str) -> Result<ObjectAttributes> {
        let path = self.path_for_key(key)?;
        let metadata = fs::metadata(&path).map_err(|err| StorageError::from_io(key, err))?;
        if !metadata.is_file() {
            return Err(StorageError::NotFound(key.to_string()));
        }
        let attrs = Self::read_attrs(&path)?;
        Ok(ObjectAttributes {
            key: key.to_string(),
            content_type: Self::content_type_for(key, &attrs),
            size: metadata.len() as i64,
            modified: metadata.modified().ok(),
            metadata: attrs.metadata.unwrap_or_default(),
        })
    }

    fn read(&self, key: &str) -> Result<ObjectData> {
        let path = self.path_for_key(key)?;
        let data = fs::read(&path).map_err(|err| StorageError::from_io(key, err))?;
        let attributes = self.attributes(key)?;
        Ok(ObjectData { data, attributes })
    }

    fn open(&self, key: &str) -> Result<ObjectReader> {
        let path = self.path_for_key(key)?;
        let file = fs::File::open(&path).map_err(|err| StorageError::from_io(key, err))?;
        let metadata = file.metadata().map_err(StorageError::Io)?;
        if !metadata.is_file() {
            return Err(StorageError::NotFound(key.to_string()));
        }
        let attrs = Self::read_attrs(&path)?;
        Ok(ObjectReader {
            attributes: ObjectAttributes {
                key: key.to_string(),
                content_type: Self::content_type_for(key, &attrs),
                size: metadata.len() as i64,
                modified: metadata.modified().ok(),
                metadata: attrs.metadata.unwrap_or_default(),
            },
            body: ObjectBody::File(file),
        })
    }

    fn write(&self, key: &str, data: &[u8], options: &WriteOptions) -> Result<()> {
        self.write_inner(key, data, options)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let path = self.path_for_key(key)?;
        let metadata =
            fs::symlink_metadata(&path).map_err(|err| StorageError::from_io(key, err))?;
        if metadata.is_dir() {
            // Go's `os.Remove` also deletes empty directories; object stores
            // use a directory key as the "delete empty record dir" operation.
            fs::remove_dir(&path).map_err(StorageError::Io)?;
            return Ok(());
        }
        fs::remove_file(&path).map_err(|err| StorageError::from_io(key, err))?;
        match fs::remove_file(Self::attrs_path(&path)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(StorageError::Io(err)),
        }
        if self.fsync
            && let Some(parent) = path.parent()
        {
            sync_dir(parent);
        }
        Ok(())
    }

    fn delete_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        if prefix.is_empty() {
            return Err(StorageError::InvalidName(
                "delete prefix must not be empty".into(),
            ));
        }
        let directory = prefix.trim_end_matches('/');
        // Resolve the directory up front so a symlinked or traversing prefix
        // is refused before anything under it is listed or removed.
        let start = self.path_for_key(directory)?;

        let mut deleted = Vec::new();
        for info in self.list(prefix)? {
            self.delete(&info.key)?;
            deleted.push(info.key);
        }

        if start.is_dir() {
            remove_empty_dirs(&start, &self.root);
        }
        if !deleted.is_empty() && self.fsync {
            sync_dir(&self.root);
        }
        Ok(deleted)
    }

    fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>> {
        let (start, directory_key) = self.list_scope(prefix)?;
        let mut objects = Vec::new();
        collect_objects(&start, &directory_key, prefix, &mut objects)?;
        objects.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(objects)
    }

    fn copy(&self, source_key: &str, dest_key: &str) -> Result<()> {
        let source = self.read(source_key)?;
        let options = WriteOptions {
            content_type: source.attributes.content_type,
            metadata: source.attributes.metadata,
        };
        self.write(dest_key, &source.data, &options)
    }
}

impl LocalObjectStore {
    /// Resolves the directory that can contain every key starting with
    /// `prefix`, plus that directory's store-relative key (empty for the store
    /// root, otherwise ending with `/`).
    ///
    /// `prefix` is a flat key prefix, not necessarily a full key: a listing
    /// for `coll/rec/` starts in `<root>/coll/rec`, so it never walks the rest
    /// of the store, while `coll/rec/th` starts in `<root>/coll/rec` and still
    /// matches filenames that only share the partial component.
    ///
    /// The directory part is validated like any other storage key (relative,
    /// no `.`/`..` components, no symlinks), so a listing prefix cannot be
    /// used to traverse outside the store root.
    fn list_scope(&self, prefix: &str) -> Result<(PathBuf, String)> {
        if prefix.starts_with('/') {
            return Err(StorageError::InvalidName(format!(
                "storage prefix {prefix:?} must be relative"
            )));
        }
        for component in prefix.split('/') {
            if component == "." || component == ".." {
                return Err(StorageError::InvalidName(format!(
                    "storage prefix {prefix:?} contains a {component:?} path component"
                )));
            }
        }

        let directory = match prefix.rfind('/') {
            Some(index) => &prefix[..index],
            None => "",
        };
        if directory.is_empty() {
            return Ok((self.root.clone(), String::new()));
        }

        name::validate_key(directory)?;
        self.refuse_symlinked_components(directory)?;
        Ok((self.root.join(directory), format!("{directory}/")))
    }
}

/// Collects the objects below `directory` whose keys start with `prefix`.
///
/// `directory_key` is the store-relative key of `directory` (empty at the
/// root, otherwise ending with `/`). Subdirectories are only entered when they
/// can still contribute a matching key, which is what makes a listing scoped
/// to one prefix cheap regardless of how many unrelated files the store holds.
fn collect_objects(
    directory: &Path,
    directory_key: &str,
    prefix: &str,
    objects: &mut Vec<ObjectInfo>,
) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        // A prefix can point at a path whose parent is a file; like a missing
        // directory it simply has no objects below it.
        Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => return Ok(()),
        Err(err) => return Err(StorageError::Io(err)),
    };

    for entry in entries {
        let entry = entry.map_err(StorageError::Io)?;
        let file_type = entry.file_type().map_err(StorageError::Io)?;
        if file_type.is_symlink() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let key = format!("{directory_key}{file_name}");
        if file_type.is_dir() {
            let child_key = format!("{key}/");
            // Every key below this directory starts with `child_key`, so only
            // a directory whose key is a prefix of `prefix` (or extends it)
            // can contain a match.
            if child_key.starts_with(prefix) || prefix.starts_with(&child_key) {
                collect_objects(&entry.path(), &child_key, prefix, objects)?;
            }
            continue;
        }

        if file_name.ends_with(ATTRS_EXT) || file_name.starts_with(TEMP_FILE_PREFIX) {
            continue;
        }
        if !key.starts_with(prefix) {
            continue;
        }
        let metadata = entry.metadata().map_err(StorageError::Io)?;
        objects.push(ObjectInfo {
            key,
            size: metadata.len() as i64,
            modified: metadata.modified().ok(),
        });
    }
    Ok(())
}

fn remove_empty_dirs(directory: &Path, root: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            remove_empty_dirs(&entry.path(), root);
        }
    }
    if directory != root {
        let _ = fs::remove_dir(directory);
    }
}

/// Sidecar attributes stored in `<filename>.attrs`.
///
/// The JSON shape (including the `user.` field prefixes and the base64 `md5`
/// field) is the one written by Go's
/// `tools/filesystem/internal/fileblob/attrs.go`: every field is serialized,
/// empty `user.*` strings included, and `user.metadata` is `{}` (not `null`)
/// when the write carried no metadata.
#[derive(Debug, Default, Serialize, Deserialize)]
struct BlobAttrs {
    #[serde(rename = "user.cache_control", default)]
    cache_control: String,
    #[serde(rename = "user.content_disposition", default)]
    content_disposition: String,
    #[serde(rename = "user.content_encoding", default)]
    content_encoding: String,
    #[serde(rename = "user.content_language", default)]
    content_language: String,
    #[serde(rename = "user.content_type", default)]
    content_type: String,
    #[serde(
        rename = "user.metadata",
        default,
        serialize_with = "serialize_attrs_metadata"
    )]
    metadata: Option<BTreeMap<String, String>>,
    #[serde(default)]
    md5: String,
}

/// Serializes missing metadata as an empty JSON object, like Go's
/// `encoding/json/v2` does for a nil `map[string]string` in `fileblob.xattrs`.
fn serialize_attrs_metadata<S>(
    metadata: &Option<BTreeMap<String, String>>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match metadata {
        Some(metadata) => metadata.serialize(serializer),
        None => BTreeMap::<String, String>::new().serialize(serializer),
    }
}

/// Configuration for the S3 backend.
#[derive(Clone, Default)]
pub struct S3Config {
    /// Bucket name.
    pub bucket: String,
    /// AWS region.
    pub region: String,
    /// Custom endpoint (with or without a scheme; empty for the AWS regional
    /// host).
    pub endpoint: String,
    /// Access key id.
    pub access_key: String,
    /// Secret access key.
    pub secret_key: String,
    /// Whether to use path-style requests (`/bucket/key`) instead of
    /// virtual-hosted requests (`bucket.host/key`).
    pub force_path_style: bool,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the secret: this type is embedded in settings snapshots
        // that are occasionally logged.
        f.debug_struct("S3Config")
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("endpoint", &self.endpoint)
            .field("access_key", &self.access_key)
            .field("secret_key", &"<redacted>")
            .field("force_path_style", &self.force_path_style)
            .finish()
    }
}

/// S3-compatible object store.
///
/// Operations are performed with the async [`crate::s3::S3Client`]; the
/// blocking [`ObjectStore`] methods hand the future to a dedicated Tokio
/// runtime (one shared worker per process) and wait for the result. That keeps
/// the calls safe from synchronous code as well as from inside an async axum
/// handler, where creating or blocking on a new runtime would panic.
///
/// Semantics worth knowing:
///
/// - `attributes`/`read` return [`StorageError::NotFound`] for `404` /
///   `NoSuchKey` responses;
/// - `delete` follows S3's idempotent `DELETE`: a key that does not exist is
///   not an error (unlike [`LocalObjectStore`]);
/// - `delete_prefix` lists the bucket and deletes every returned key, matching
///   `filesystem.System.DeletePrefix`;
/// - user metadata is escaped on write and unescaped on read exactly like
///   PocketBase's `s3blob` driver, so a bucket shared with PocketBase keeps its
///   `original-filename` metadata;
/// - `open`/`open_range` stream the object into a seekable body
///   ([`ObjectBody::Remote`]) instead of buffering it: a download (or a
///   `Range` slice) keeps a few hundred KiB resident and transfers only the
///   bytes from the requested offset. `read` remains the buffered path for
///   callers that genuinely need the whole object in memory (thumbnail
///   decoding, restore pre-checks);
/// - multipart uploads are sent with up to five concurrent `UploadPart`
///   requests, like Go's `s3.Uploader`.
#[derive(Debug)]
pub struct S3ObjectStore {
    client: Arc<S3Client>,
}

impl S3ObjectStore {
    /// Creates a store from S3 credentials.
    pub fn new(config: S3Config) -> Result<Self> {
        let client =
            S3Client::new(config).map_err(|error| StorageError::Backend(error.to_string()))?;
        Ok(S3ObjectStore {
            client: Arc::new(client),
        })
    }

    /// Creates a store from an already constructed client (used by the API
    /// layer to share the connection pool and by tests).
    pub fn from_client(client: Arc<S3Client>) -> Self {
        S3ObjectStore { client }
    }

    /// Returns the underlying client.
    pub fn client(&self) -> &S3Client {
        self.client.as_ref()
    }

    /// Streams `key` into `writer` without buffering the object in memory.
    ///
    /// Returns the object attributes. A missing key is
    /// [`StorageError::NotFound`]. The transfer is aborted with a backend
    /// error as soon as it would exceed `max_bytes`; the writer then holds at
    /// most `max_bytes` of partial data, which the caller must remove when
    /// `writer` is a file.
    pub fn read_to_writer<W>(
        &self,
        key: &str,
        writer: W,
        max_bytes: u64,
    ) -> Result<ObjectAttributes>
    where
        W: std::io::Write + Send + 'static,
    {
        name::validate_key(key)?;
        let client = Arc::clone(&self.client);
        let request_key = key.to_owned();
        match Self::run(async move {
            client
                .get_object_to_writer(&request_key, writer, max_bytes)
                .await
        }) {
            Ok(Some(head)) => Ok(ObjectAttributes {
                content_type: effective_content_type(&head.content_type),
                key: key.to_owned(),
                size: head.size,
                modified: head.modified,
                metadata: head.metadata,
            }),
            Ok(None) => Err(StorageError::NotFound(key.to_owned())),
            Err(error) if error.is_not_found() => Err(StorageError::NotFound(key.to_owned())),
            Err(error) => Err(backend_error_with_key(key, error)),
        }
    }

    fn run<T, F>(future: F) -> std::result::Result<T, S3Error>
    where
        T: Send + 'static,
        F: std::future::Future<Output = std::result::Result<T, S3Error>> + Send + 'static,
    {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        s3_runtime().spawn(async move {
            let _ = sender.send(future.await);
        });
        receiver.recv().map_err(|_| {
            S3Error::Internal("the S3 worker thread stopped unexpectedly".to_owned())
        })?
    }
}

fn s3_runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ferrobase-s3")
            .enable_all()
            .build()
            .expect("failed to build the S3 runtime")
    })
}

fn backend_error(error: S3Error) -> StorageError {
    StorageError::Backend(error.to_string())
}

/// Wraps a per-object S3 failure with Go's `[key: <object>]` prefix.
///
/// PocketBase's `blob.Bucket.wrapError` (`tools/filesystem/blob/bucket.go`)
/// adds the key to every read/attrs/delete error; the settings S3 probe and
/// the backup restore log surface that text verbatim. List/prefix-level
/// failures stay unwrapped, exactly like Go.
fn backend_error_with_key(key: &str, error: S3Error) -> StorageError {
    StorageError::Backend(format!("[key: {key}] {error}"))
}

fn effective_content_type(content_type: &str) -> String {
    if content_type.trim().is_empty() {
        crate::mime::OCTET_STREAM.to_string()
    } else {
        content_type.to_owned()
    }
}

impl ObjectStore for S3ObjectStore {
    fn is_remote(&self) -> bool {
        true
    }

    fn exists(&self, key: &str) -> Result<bool> {
        name::validate_key(key)?;
        let client = Arc::clone(&self.client);
        let request_key = key.to_owned();
        match Self::run(async move { client.head_object(&request_key).await }) {
            Ok(object) => Ok(object.is_some()),
            Err(error) if error.is_not_found() => Ok(false),
            Err(error) => Err(backend_error_with_key(key, error)),
        }
    }

    fn attributes(&self, key: &str) -> Result<ObjectAttributes> {
        name::validate_key(key)?;
        let client = Arc::clone(&self.client);
        let request_key = key.to_owned();
        match Self::run(async move { client.head_object(&request_key).await }) {
            Ok(Some(head)) => Ok(ObjectAttributes {
                content_type: effective_content_type(&head.content_type),
                key: key.to_owned(),
                size: head.size,
                modified: head.modified,
                metadata: head.metadata,
            }),
            Ok(None) => Err(StorageError::NotFound(key.to_owned())),
            Err(error) if error.is_not_found() => Err(StorageError::NotFound(key.to_owned())),
            Err(error) => Err(backend_error_with_key(key, error)),
        }
    }

    fn read(&self, key: &str) -> Result<ObjectData> {
        name::validate_key(key)?;
        let client = Arc::clone(&self.client);
        let request_key = key.to_owned();
        match Self::run(async move { client.get_object(&request_key).await }) {
            Ok(Some(object)) => Ok(ObjectData {
                data: object.data,
                attributes: ObjectAttributes {
                    content_type: effective_content_type(&object.attributes.content_type),
                    key: key.to_owned(),
                    size: object.attributes.size,
                    modified: object.attributes.modified,
                    metadata: object.attributes.metadata,
                },
            }),
            Ok(None) => Err(StorageError::NotFound(key.to_owned())),
            Err(error) if error.is_not_found() => Err(StorageError::NotFound(key.to_owned())),
            Err(error) => Err(backend_error_with_key(key, error)),
        }
    }

    fn open(&self, key: &str) -> Result<ObjectReader> {
        self.open_range(key, 0)
    }

    fn open_range(&self, key: &str, offset: u64) -> Result<ObjectReader> {
        name::validate_key(key)?;
        let client = Arc::clone(&self.client);
        let request_key = key.to_owned();
        let (sender, receiver) = tokio::sync::mpsc::channel(REMOTE_STREAM_BUFFER);
        let outcome =
            Self::run(async move { client.stream_object(&request_key, offset, &sender).await });
        match outcome {
            Ok(Some(head)) => {
                let size = u64::try_from(head.size.max(0)).unwrap_or(0);
                Ok(ObjectReader {
                    attributes: ObjectAttributes {
                        content_type: effective_content_type(&head.content_type),
                        key: key.to_owned(),
                        size: head.size,
                        modified: head.modified,
                        metadata: head.metadata,
                    },
                    body: ObjectBody::Remote(RemoteObject::new(
                        Arc::clone(&self.client),
                        key.to_owned(),
                        size,
                        offset,
                        receiver,
                    )),
                })
            }
            Ok(None) => Err(StorageError::NotFound(key.to_owned())),
            Err(error) if error.is_not_found() => Err(StorageError::NotFound(key.to_owned())),
            // A `416` (the offset is past the end) is reported as a backend
            // error: the caller resolves the size with `attributes` first, so
            // it can still answer Go's `416` envelope. Like every per-object
            // read failure it carries Go's `[key: <object>]` prefix.
            Err(error) => Err(backend_error_with_key(key, error)),
        }
    }

    fn write(&self, key: &str, data: &[u8], options: &WriteOptions) -> Result<()> {
        name::validate_key(key)?;
        let metadata = options
            .metadata
            .iter()
            .map(|(key, value)| {
                (
                    crate::s3::escape_metadata_key(key),
                    crate::s3::escape_metadata_value(value),
                )
            })
            .collect();
        let put_options = S3PutOptions {
            content_type: effective_content_type(&options.content_type),
            metadata,
            checksum_sha256: false,
            content_md5: None,
        };

        let client = Arc::clone(&self.client);
        let key = key.to_owned();
        let data = data.to_vec();
        Self::run(async move { client.put_object(&key, &data, &put_options).await })
            .map_err(backend_error)
    }

    fn delete(&self, key: &str) -> Result<()> {
        name::validate_key(key)?;
        let client = Arc::clone(&self.client);
        let request_key = key.to_owned();
        match Self::run(async move { client.delete_object(&request_key).await }) {
            Ok(()) => Ok(()),
            // S3 DELETE is idempotent; providers that return 404 for a missing
            // key still leave the caller with the desired state.
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(backend_error_with_key(key, error)),
        }
    }

    fn delete_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        if prefix.is_empty() {
            return Err(StorageError::InvalidName(
                "delete prefix must not be empty".into(),
            ));
        }
        name::validate_key(prefix.trim_end_matches('/'))?;

        let client = Arc::clone(&self.client);
        let prefix = prefix.to_owned();
        Self::run(async move { client.delete_prefix(&prefix).await }).map_err(backend_error)
    }

    fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>> {
        let client = Arc::clone(&self.client);
        let prefix = prefix.to_owned();
        let mut objects: Vec<ObjectInfo> =
            Self::run(async move { client.list_objects(&prefix).await })
                .map_err(backend_error)?
                .into_iter()
                .map(|object| ObjectInfo {
                    key: object.key,
                    size: object.size,
                    modified: object.modified,
                })
                .collect();
        objects.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(objects)
    }

    fn copy(&self, source_key: &str, dest_key: &str) -> Result<()> {
        name::validate_key(source_key)?;
        name::validate_key(dest_key)?;
        let client = Arc::clone(&self.client);
        let source_key = source_key.to_owned();
        let dest_key = dest_key.to_owned();
        Self::run(async move { client.copy_object(&source_key, &dest_key).await })
            .map_err(backend_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, LocalObjectStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalObjectStore::new(dir.path()).unwrap();
        (dir, store)
    }

    #[test]
    fn writes_reads_and_lists_objects_with_attrs() {
        let (_dir, store) = store();
        let options = WriteOptions::new("text/plain")
            .with_metadata(META_ORIGINAL_FILENAME, "hello world.txt");
        store
            .write("coll/rec/hello_ab12cd34ef.txt", b"hello", &options)
            .unwrap();

        assert!(store.exists("coll/rec/hello_ab12cd34ef.txt").unwrap());
        let data = store.read("coll/rec/hello_ab12cd34ef.txt").unwrap();
        assert_eq!(data.data, b"hello");
        assert_eq!(data.content_type(), "text/plain");
        assert_eq!(data.original_filename(), Some("hello world.txt"));

        let listed = store.list("coll/").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "coll/rec/hello_ab12cd34ef.txt");

        // The sidecar is written but never listed.
        let attrs_path = store.root().join("coll/rec/hello_ab12cd34ef.txt.attrs");
        assert!(attrs_path.exists());
        // Byte-for-byte the JSON Go's `fileblob.xattrs` writes: every `user.*`
        // key (even the empty ones), `{}` metadata and the base64 MD5 digest.
        assert_eq!(
            fs::read_to_string(&attrs_path).unwrap(),
            concat!(
                r#"{"user.cache_control":"","user.content_disposition":"","#,
                r#""user.content_encoding":"","user.content_language":"","#,
                r#""user.content_type":"text/plain","#,
                r#""user.metadata":{"original-filename":"hello world.txt"},"#,
                r#""md5":"XUFAKrxLKna5cZ2REBfFkg=="}"#
            )
        );
    }

    #[test]
    fn writes_empty_metadata_as_an_object_and_hashes_the_bytes() {
        let (_dir, store) = store();
        store
            .write("c/r/thumb.png", b"", &WriteOptions::new("image/png"))
            .unwrap();

        let attrs: serde_json::Value =
            serde_json::from_slice(&fs::read(store.root().join("c/r/thumb.png.attrs")).unwrap())
                .unwrap();
        // Go writes `"user.metadata":{}` (never `null`) when the upload carried
        // no metadata, e.g. server-generated thumbnails.
        assert_eq!(attrs["user.metadata"], serde_json::json!({}));
        assert_eq!(attrs["md5"], "1B2M2Y8AsgTpgAmY7PhCfg==");
        assert_eq!(attrs["user.cache_control"], "");
        assert_eq!(attrs["user.content_disposition"], "");
        assert_eq!(attrs["user.content_encoding"], "");
        assert_eq!(attrs["user.content_language"], "");
    }

    #[test]
    fn reads_attrs_written_by_pocketbase_with_null_metadata() {
        let (_dir, store) = store();
        let path = store.path_for_key("c/r/legacy.txt").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"legacy").unwrap();
        fs::write(
            store.root().join("c/r/legacy.txt.attrs"),
            r#"{"user.cache_control":"","user.content_disposition":"","user.content_encoding":"","user.content_language":"","user.content_type":"text/plain; charset=utf-8","user.metadata":null}"#,
        )
        .unwrap();

        let attributes = store.attributes("c/r/legacy.txt").unwrap();
        assert_eq!(attributes.content_type, "text/plain; charset=utf-8");
        assert!(attributes.metadata.is_empty());
    }

    #[test]
    fn no_temporary_files_remain_after_write() {
        let (_dir, store) = store();
        store
            .write("c/r/file.png", b"data", &WriteOptions::new("image/png"))
            .unwrap();
        let entries: Vec<_> = fs::read_dir(store.root().join("c/r"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            entries
                .iter()
                .all(|name| !name.starts_with(TEMP_FILE_PREFIX))
        );
        assert_eq!(entries.len(), 2, "file + attrs sidecar: {entries:?}");
    }

    #[test]
    fn overwrites_existing_objects() {
        let (_dir, store) = store();
        store
            .write("c/r/a.txt", b"one", &WriteOptions::new("text/plain"))
            .unwrap();
        store
            .write("c/r/a.txt", b"two", &WriteOptions::new("text/plain"))
            .unwrap();
        assert_eq!(store.read("c/r/a.txt").unwrap().data, b"two");
    }

    #[test]
    fn open_returns_a_seekable_file_body() {
        use std::io::{Read as _, Seek as _, SeekFrom};

        let (_dir, store) = store();
        let data: Vec<u8> = (0..4096).map(|index| (index % 251) as u8).collect();
        store
            .write(
                "c/r/blob.bin",
                &data,
                &WriteOptions::new("application/octet-stream"),
            )
            .unwrap();

        let mut reader = store.open("c/r/blob.bin").unwrap();
        assert!(reader.body.is_file(), "local open must hand out a File");
        assert_eq!(reader.attributes.size, data.len() as i64);
        assert_eq!(reader.len(), data.len() as u64);

        // Seeking reads only the requested slice, exactly what the HTTP layer
        // does for a single Range request.
        reader.body.seek(SeekFrom::Start(4000)).unwrap();
        let mut tail = [0u8; 96];
        reader.body.read_exact(&mut tail).unwrap();
        assert_eq!(&tail[..], &data[4000..]);

        assert!(store.open("c/r/missing.bin").unwrap_err().is_not_found());
    }

    #[test]
    fn open_does_not_duplicate_the_body_for_buffered_stores() {
        // The S3 fallback wraps an in-memory body; `open` must still expose it
        // through the same seekable interface.
        let mut body = Cursor::new(vec![1u8, 2, 3, 4]);
        body.set_position(2);
        let mut reader = ObjectBody::Buffered(body);
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, vec![3, 4]);
        assert!(!reader.is_file());
        assert_eq!(reader.len(), 4);
    }

    #[test]
    fn delete_removes_attrs_and_reports_not_found() {
        let (_dir, store) = store();
        store
            .write("c/r/a.txt", b"x", &WriteOptions::new("text/plain"))
            .unwrap();
        store.delete("c/r/a.txt").unwrap();
        assert!(!store.exists("c/r/a.txt").unwrap());
        assert!(!store.root().join("c/r/a.txt.attrs").exists());
        assert!(store.delete("c/r/a.txt").unwrap_err().is_not_found());
    }

    #[test]
    fn delete_prefix_cleans_up_empty_directories() {
        let (_dir, store) = store();
        for name in ["a.txt", "b.txt"] {
            store
                .write(
                    &format!("c/r/{name}"),
                    b"x",
                    &WriteOptions::new("text/plain"),
                )
                .unwrap();
        }
        let deleted = store.delete_prefix("c/r/").unwrap();
        assert_eq!(deleted.len(), 2);
        assert!(!store.root().join("c/r").exists());
        assert!(store.root().join("c").exists());
        assert!(store.delete_prefix("").is_err());
    }

    #[test]
    fn refuses_path_traversal_and_absolute_keys() {
        let (_dir, store) = store();
        for key in ["../etc/passwd", "/etc/passwd", "c/../../x", "c//x", "c/r/"] {
            assert!(
                store.exists(key).is_err(),
                "key {key:?} should have been rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_escape() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"secret").unwrap();

        let store = LocalObjectStore::new(dir.path()).unwrap();
        symlink(outside.path(), dir.path().join("evil")).unwrap();

        let err = store.read("evil/secret.txt").unwrap_err();
        assert!(matches!(err, StorageError::InvalidName(_)));
        // `exists` must fail closed as well rather than reporting "no file".
        let err = store.exists("evil/secret.txt").unwrap_err();
        assert!(matches!(err, StorageError::InvalidName(_)));
    }

    #[test]
    fn s3_store_requires_complete_configuration() {
        let err = S3ObjectStore::new(S3Config::default()).unwrap_err();
        assert!(matches!(err, StorageError::Backend(_)));
        assert!(err.to_string().contains("missing bucket name"));
    }

    #[test]
    fn is_empty_dir_matches_pocketbase_semantics() {
        let (_dir, store) = store();
        assert!(store.is_empty_dir("c/r").unwrap());
        store
            .write("c/r/a.txt", b"x", &WriteOptions::new("text/plain"))
            .unwrap();
        assert!(!store.is_empty_dir("c/r").unwrap());
        assert!(!store.is_empty_dir("c/r/").unwrap());
        assert!(store.is_empty_dir("c/other").unwrap());
    }

    #[test]
    fn list_is_scoped_to_the_prefix_and_keeps_flat_semantics() {
        let (_dir, store) = store();
        let write = |key: &str, data: &[u8]| {
            store
                .write(key, data, &WriteOptions::new("application/octet-stream"))
                .unwrap();
        };
        write("coll/rec-a/one.txt", b"1");
        write("coll/rec-a/thumbs_one.txt/100x100_one.txt", b"2");
        write("coll/rec-b/two.txt", b"3");
        write("other/rec-a/three.txt", b"4");
        // Temporary files and `.attrs` sidecars are still never listed.
        fs::write(
            store.root().join("coll/rec-a/.ferrobase-tmp-leftover"),
            b"t",
        )
        .unwrap();
        fs::write(store.root().join("coll/rec-a/one.txt.attrs"), b"{}").unwrap();

        let keys = |listed: Vec<ObjectInfo>| -> Vec<String> {
            listed.into_iter().map(|info| info.key).collect()
        };
        assert_eq!(
            keys(store.list("coll/rec-a/").unwrap()),
            vec![
                "coll/rec-a/one.txt",
                "coll/rec-a/thumbs_one.txt/100x100_one.txt"
            ]
        );
        // A prefix without the trailing slash still selects the same directory.
        assert_eq!(keys(store.list("coll/rec-a").unwrap()).len(), 2);
        // Partial components keep Go's flat prefix semantics: the `thumbs_`
        // directory also matches the `coll/rec-a/thumbs` string prefix.
        assert_eq!(
            keys(store.list("coll/rec-a/thumbs").unwrap()),
            vec!["coll/rec-a/thumbs_one.txt/100x100_one.txt"]
        );
        assert_eq!(
            keys(store.list("coll/").unwrap()),
            vec![
                "coll/rec-a/one.txt",
                "coll/rec-a/thumbs_one.txt/100x100_one.txt",
                "coll/rec-b/two.txt"
            ]
        );
        assert_eq!(keys(store.list("").unwrap()).len(), 4);
    }

    /// The scoped listing must not even open directories that cannot contain a
    /// key with the requested prefix. A directory without read permission makes
    /// that observable: the old whole-root walk failed on it, the scoped walk
    /// never touches it.
    #[cfg(unix)]
    #[test]
    fn list_does_not_visit_unrelated_directories() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, store) = store();
        store
            .write("coll/rec/a.txt", b"x", &WriteOptions::new("text/plain"))
            .unwrap();
        let unrelated = store.root().join("unrelated");
        fs::create_dir_all(unrelated.join("rec")).unwrap();
        fs::write(unrelated.join("rec/other.txt"), b"x").unwrap();

        let original = fs::metadata(&unrelated).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_mode(0o000);
        fs::set_permissions(&unrelated, locked).unwrap();
        // Root ignores permission bits; the test only proves something when
        // the process is unprivileged.
        if fs::read_dir(&unrelated).is_ok() {
            fs::set_permissions(&unrelated, original).unwrap();
            return;
        }

        let listed = store.list("coll/rec/").unwrap();
        fs::set_permissions(&unrelated, original).unwrap();

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "coll/rec/a.txt");
        // The whole-store listing (backup/archive path) still sees everything.
        assert_eq!(store.list("").unwrap().len(), 2);
    }

    #[test]
    fn delete_prefix_removes_only_the_record_subtree() {
        let (_dir, store) = store();
        store
            .write(
                "coll/rec-a/file.txt",
                b"x",
                &WriteOptions::new("text/plain"),
            )
            .unwrap();
        store
            .write(
                "coll/rec-a/thumbs_file.txt/100x100_file.txt",
                b"thumb",
                &WriteOptions::new("image/png"),
            )
            .unwrap();
        store
            .write(
                "coll/rec-b/keep.txt",
                b"keep",
                &WriteOptions::new("text/plain"),
            )
            .unwrap();
        store
            .write(
                "other/rec-a/keep.txt",
                b"keep",
                &WriteOptions::new("text/plain"),
            )
            .unwrap();

        let deleted = store.delete_prefix("coll/rec-a/").unwrap();
        assert_eq!(
            deleted,
            vec![
                "coll/rec-a/file.txt",
                "coll/rec-a/thumbs_file.txt/100x100_file.txt"
            ]
        );

        assert!(!store.root().join("coll/rec-a").exists());
        assert!(!store.root().join("coll/rec-a/file.txt.attrs").exists());
        assert!(store.exists("coll/rec-b/keep.txt").unwrap());
        assert!(store.exists("other/rec-a/keep.txt").unwrap());
        assert_eq!(store.list("coll/rec-a/").unwrap().len(), 0);
    }

    #[test]
    fn list_and_delete_prefix_are_empty_for_a_missing_prefix() {
        let (_dir, store) = store();
        store
            .write("coll/rec/a.txt", b"x", &WriteOptions::new("text/plain"))
            .unwrap();

        assert!(store.list("missing/record/").unwrap().is_empty());
        assert!(store.list("missing/record").unwrap().is_empty());
        assert!(store.delete_prefix("missing/record/").unwrap().is_empty());
        assert!(store.delete_prefix("missing/record").unwrap().is_empty());
        assert!(store.is_empty_dir("missing/record").unwrap());
        // The existing record is untouched by the missing-prefix deletes.
        assert!(store.exists("coll/rec/a.txt").unwrap());
    }

    #[test]
    fn refuses_traversing_and_absolute_list_prefixes() {
        let (_dir, store) = store();
        store
            .write("coll/rec/a.txt", b"x", &WriteOptions::new("text/plain"))
            .unwrap();

        for prefix in [
            "/etc",
            "../etc",
            "coll/../../etc",
            "coll/../",
            "coll/./rec",
            "coll//rec",
            "..",
        ] {
            let err = store.list(prefix).unwrap_err();
            assert!(
                matches!(err, StorageError::InvalidName(_)),
                "prefix {prefix:?} returned {err:?}"
            );
        }
        assert!(store.delete_prefix("../etc").is_err());
        assert!(store.delete_prefix("/etc").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_list_and_delete_prefixes() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"secret").unwrap();

        let store = LocalObjectStore::new(dir.path()).unwrap();
        symlink(outside.path(), dir.path().join("evil")).unwrap();

        let err = store.list("evil/").unwrap_err();
        assert!(matches!(err, StorageError::InvalidName(_)));
        let err = store.delete_prefix("evil/").unwrap_err();
        assert!(matches!(err, StorageError::InvalidName(_)));
        assert!(outside.path().join("secret.txt").exists());

        // A symlink deeper below the store root is refused as well.
        fs::create_dir_all(store.root().join("coll")).unwrap();
        symlink(outside.path(), store.root().join("coll/evil")).unwrap();
        let err = store.list("coll/evil/").unwrap_err();
        assert!(matches!(err, StorageError::InvalidName(_)));
    }

    /// Microbenchmark for the W5 fix: listing/deleting one record prefix must
    /// not pay for the rest of the store.
    ///
    /// Run with:
    ///
    /// ```text
    /// cargo test -p ferrobase-files --release \
    ///   object_store::tests::microbench -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "microbenchmark; expensive store setup"]
    fn microbench_scoped_prefix_operations_with_many_unrelated_files() {
        use std::time::{Duration, Instant};

        const RECORDS: usize = 5_000;
        const FILES: usize = 3;
        const ITERATIONS: usize = 25;
        const TARGET: usize = RECORDS / 2;

        fn median(mut samples: Vec<Duration>) -> Duration {
            samples.sort();
            samples[samples.len() / 2]
        }

        let dir = tempfile::tempdir().unwrap();
        let store = LocalObjectStore::new(dir.path()).unwrap();
        let root = store.root().to_path_buf();
        for index in 0..RECORDS {
            let record = root.join(format!("bench/record-{index:05}"));
            std::fs::create_dir_all(record.join("thumbs_100x100")).unwrap();
            for file in 0..FILES {
                std::fs::write(record.join(format!("file{file}.txt")), b"payload").unwrap();
            }
            std::fs::write(record.join("thumbs_100x100/thumb.png"), b"thumb").unwrap();
        }
        let prefix = format!("bench/record-{TARGET:05}/");
        let target = root.join(format!("bench/record-{TARGET:05}"));

        let mut list_samples = Vec::with_capacity(ITERATIONS);
        for _ in 0..ITERATIONS {
            let started = Instant::now();
            let listed = store.list(&prefix).unwrap();
            list_samples.push(started.elapsed());
            assert_eq!(listed.len(), FILES + 1, "only the target record's files");
        }
        let list_median = median(list_samples);
        println!(
            "list({prefix}) with {RECORDS} unrelated record dirs: {list_median:?}/op ({:.0} ops/s)",
            1.0 / list_median.as_secs_f64()
        );

        let mut delete_samples = Vec::with_capacity(ITERATIONS);
        for _ in 0..ITERATIONS {
            std::fs::create_dir_all(target.join("thumbs_100x100")).unwrap();
            for file in 0..FILES {
                std::fs::write(target.join(format!("file{file}.txt")), b"payload").unwrap();
            }
            std::fs::write(target.join("thumbs_100x100/thumb.png"), b"thumb").unwrap();
            let started = Instant::now();
            let deleted = store.delete_prefix(&prefix).unwrap();
            delete_samples.push(started.elapsed());
            assert_eq!(deleted.len(), FILES + 1, "record file + thumbnail");
        }
        let delete_median = median(delete_samples);
        println!(
            "delete_prefix({prefix}) with {RECORDS} unrelated record dirs: {delete_median:?}/op ({:.0} ops/s)",
            1.0 / delete_median.as_secs_f64()
        );

        // The scoped implementation is orders of magnitude faster; this bound
        // only catches an accidental return to a whole-store walk.
        assert!(
            list_median < Duration::from_millis(10),
            "scoped list visited the whole store: {list_median:?}"
        );
    }
}
