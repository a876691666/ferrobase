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

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::ATTRS_EXT;
use crate::error::{Result, StorageError};
use crate::name;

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
/// The only production implementation is [`LocalObjectStore`]; [`S3ObjectStore`]
/// is an explicit skeleton that returns [`StorageError::NotImplemented`].
pub trait ObjectStore: Send + Sync {
    /// Returns `true` when `key` exists and is a regular object.
    fn exists(&self, key: &str) -> Result<bool>;

    /// Returns attributes for `key` without reading the object body.
    fn attributes(&self, key: &str) -> Result<ObjectAttributes>;

    /// Reads the object body and attributes.
    fn read(&self, key: &str) -> Result<ObjectData>;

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
    fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>>;

    /// Copies `source_key` to `dest_key`, preserving content type and
    /// metadata. Overwrites the destination.
    fn copy(&self, source_key: &str, dest_key: &str) -> Result<()>;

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
    /// `fsync` defaults to `true`; see [`LocalObjectStore::with_fsync`].
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        Self::with_fsync(root, true)
    }

    /// Opens a store and controls whether written files are `fsync`ed before
    /// the rename.
    ///
    /// Disabling `fsync` is faster but a crash may lose the most recent
    /// uploads (the rename is still atomic, so files are never torn).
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
        name::validate_key(directory)?;

        let mut deleted = Vec::new();
        for info in self.list(prefix)? {
            self.delete(&info.key)?;
            deleted.push(info.key);
        }

        let start = self.root.join(directory);
        if start.is_dir() {
            remove_empty_dirs(&start, &self.root);
        }
        if !deleted.is_empty() && self.fsync {
            sync_dir(&self.root);
        }
        Ok(deleted)
    }

    fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>> {
        let mut objects = Vec::new();
        collect_objects(&self.root, &self.root, prefix, &mut objects)?;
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

fn collect_objects(
    root: &Path,
    directory: &Path,
    prefix: &str,
    objects: &mut Vec<ObjectInfo>,
) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(StorageError::Io(err)),
    };

    for entry in entries {
        let entry = entry.map_err(StorageError::Io)?;
        let file_type = entry.file_type().map_err(StorageError::Io)?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_objects(root, &path, prefix, objects)?;
            continue;
        }

        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name.ends_with(ATTRS_EXT) || file_name.starts_with(TEMP_FILE_PREFIX) {
            continue;
        }

        let key = relative_key(root, &path)?;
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

fn relative_key(root: &Path, path: &Path) -> Result<String> {
    let relative = path.strip_prefix(root).map_err(|_| {
        StorageError::InvalidName(format!("path {} is outside the store", path.display()))
    })?;
    let mut key = String::new();
    for component in relative.components() {
        let part = component.as_os_str().to_string_lossy();
        if part.is_empty() {
            continue;
        }
        if !key.is_empty() {
            key.push('/');
        }
        key.push_str(&part);
    }
    Ok(key)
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
/// `tools/filesystem/internal/fileblob/attrs.go`. Ferrobase does not compute
/// MD5 digests, so the field is omitted; Go tolerates a missing `md5`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct BlobAttrs {
    #[serde(
        rename = "user.cache_control",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    cache_control: String,
    #[serde(
        rename = "user.content_disposition",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    content_disposition: String,
    #[serde(
        rename = "user.content_encoding",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    content_encoding: String,
    #[serde(
        rename = "user.content_language",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    content_language: String,
    #[serde(rename = "user.content_type", default)]
    content_type: String,
    #[serde(
        rename = "user.metadata",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    metadata: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    md5: Option<String>,
}

/// Configuration for the (unimplemented) S3 backend.
#[derive(Debug, Clone, Default)]
pub struct S3Config {
    /// Bucket name.
    pub bucket: String,
    /// AWS region.
    pub region: String,
    /// Custom endpoint (empty for AWS).
    pub endpoint: String,
    /// Access key id.
    pub access_key: String,
    /// Secret access key.
    pub secret_key: String,
    /// Whether to use path-style requests.
    pub force_path_style: bool,
}

/// S3 object store skeleton.
///
/// Construction succeeds so configuration can be validated and wired up, but
/// every operation returns [`StorageError::NotImplemented`]. No request is
/// ever silently swallowed and no partial behavior is faked; implement the
/// four HTTP verbs (PUT/GET/DELETE/LIST) with SigV4 signing to complete it.
pub struct S3ObjectStore {
    config: S3Config,
}

impl S3ObjectStore {
    /// Creates the skeleton with the given configuration.
    pub fn new(config: S3Config) -> Self {
        S3ObjectStore { config }
    }

    /// Returns the configuration the store was created with.
    pub fn config(&self) -> &S3Config {
        &self.config
    }

    fn unavailable<T>(&self) -> Result<T> {
        Err(StorageError::NotImplemented(
            "S3 storage is not implemented yet (local storage is the only backend)",
        ))
    }
}

impl ObjectStore for S3ObjectStore {
    fn exists(&self, _key: &str) -> Result<bool> {
        self.unavailable()
    }

    fn attributes(&self, _key: &str) -> Result<ObjectAttributes> {
        self.unavailable()
    }

    fn read(&self, _key: &str) -> Result<ObjectData> {
        self.unavailable()
    }

    fn write(&self, _key: &str, _data: &[u8], _options: &WriteOptions) -> Result<()> {
        self.unavailable()
    }

    fn delete(&self, _key: &str) -> Result<()> {
        self.unavailable()
    }

    fn delete_prefix(&self, _prefix: &str) -> Result<Vec<String>> {
        self.unavailable()
    }

    fn list(&self, _prefix: &str) -> Result<Vec<ObjectInfo>> {
        self.unavailable()
    }

    fn copy(&self, _source_key: &str, _dest_key: &str) -> Result<()> {
        self.unavailable()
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
        let attrs: serde_json::Value =
            serde_json::from_slice(&fs::read(&attrs_path).unwrap()).unwrap();
        assert_eq!(attrs["user.content_type"], "text/plain");
        assert_eq!(
            attrs["user.metadata"]["original-filename"],
            "hello world.txt"
        );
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
    fn s3_skeleton_is_explicitly_unimplemented() {
        let store = S3ObjectStore::new(S3Config::default());
        let err = store.exists("a/b").unwrap_err();
        assert!(matches!(err, StorageError::NotImplemented(_)));
        assert!(err.to_string().contains("not implemented"));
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
}
