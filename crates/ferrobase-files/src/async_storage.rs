//! Async wrappers around the blocking [`Storage`] API.
//!
//! Filesystem operations are synchronous; axum handlers must not block the
//! runtime thread on them. [`AsyncStorage`] simply moves every call to
//! `tokio::task::spawn_blocking` and is cheap to clone, so the API layer can
//! keep one instance in its state and `await` storage calls directly.

use std::sync::Arc;

use crate::error::{Result, StorageError};
use crate::object_store::ObjectInfo;
use crate::storage::ThumbFileInfo;
use crate::storage::{
    SaveOptions, Storage, StoredFile, StoredFileAttributes, StoredFileData, StoredFileReader,
    Upload,
};
use crate::thumbs::{ThumbOptions, ThumbSize};

/// A cloneable async facade over [`Storage`].
#[derive(Clone, Debug)]
pub struct AsyncStorage {
    inner: Arc<Storage>,
}

impl AsyncStorage {
    /// Creates an async facade owning `storage`.
    pub fn new(storage: Storage) -> Self {
        AsyncStorage {
            inner: Arc::new(storage),
        }
    }

    /// Creates an async facade over an already shared storage handle.
    pub fn from_shared(inner: Arc<Storage>) -> Self {
        AsyncStorage { inner }
    }

    /// Returns the wrapped blocking storage.
    pub fn blocking(&self) -> &Storage {
        self.inner.as_ref()
    }

    /// Returns a cloneable handle to the wrapped blocking storage.
    pub fn shared(&self) -> Arc<Storage> {
        Arc::clone(&self.inner)
    }

    /// Whether the backing object store is remote (S3). See
    /// [`Storage::is_remote`].
    pub fn is_remote(&self) -> bool {
        self.inner.is_remote()
    }

    async fn run<T, F>(&self, task: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Storage) -> Result<T> + Send + 'static,
    {
        let storage = self.inner.as_ref().clone();
        tokio::task::spawn_blocking(move || task(storage))
            .await
            .map_err(|err| StorageError::TaskJoin(err.to_string()))?
    }

    /// Async [`Storage::save`].
    pub async fn save(
        &self,
        collection_id: String,
        record_id: String,
        upload: Upload,
        options: SaveOptions,
    ) -> Result<StoredFile> {
        self.run(move |storage| storage.save(&collection_id, &record_id, upload, &options))
            .await
    }

    /// Async [`Storage::read`].
    pub async fn read(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
    ) -> Result<StoredFileData> {
        self.run(move |storage| storage.read(&collection_id, &record_id, &filename))
            .await
    }

    /// Async [`Storage::attributes`].
    pub async fn attributes(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
    ) -> Result<StoredFileAttributes> {
        self.run(move |storage| storage.attributes(&collection_id, &record_id, &filename))
            .await
    }

    /// Async [`Storage::open`].
    ///
    /// Opens a seekable body without buffering it. Local storage opens are
    /// free (a file handle plus `stat`); the S3 backend starts a streamed
    /// `GET Object`, so metadata-only requests (`HEAD`/`304`/`412`) should use
    /// [`AsyncStorage::attributes`] instead.
    pub async fn open(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
    ) -> Result<StoredFileReader> {
        self.run(move |storage| storage.open(&collection_id, &record_id, &filename))
            .await
    }

    /// Async [`Storage::open_range`].
    pub async fn open_range(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
        offset: u64,
    ) -> Result<StoredFileReader> {
        self.run(move |storage| storage.open_range(&collection_id, &record_id, &filename, offset))
            .await
    }

    /// Async [`Storage::exists`].
    pub async fn exists(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
    ) -> Result<bool> {
        self.run(move |storage| storage.exists(&collection_id, &record_id, &filename))
            .await
    }

    /// Async [`Storage::delete`].
    pub async fn delete(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
    ) -> Result<()> {
        self.run(move |storage| storage.delete(&collection_id, &record_id, &filename))
            .await
    }

    /// Async [`Storage::delete_record_dir`].
    pub async fn delete_record_dir(
        &self,
        collection_id: String,
        record_id: String,
    ) -> Result<Vec<String>> {
        self.run(move |storage| storage.delete_record_dir(&collection_id, &record_id))
            .await
    }

    /// Async [`Storage::delete_collection_dir`].
    pub async fn delete_collection_dir(&self, collection_id: String) -> Result<Vec<String>> {
        self.run(move |storage| storage.delete_collection_dir(&collection_id))
            .await
    }

    /// Async [`Storage::delete_empty_record_dir`].
    pub async fn delete_empty_record_dir(
        &self,
        collection_id: String,
        record_id: String,
    ) -> Result<bool> {
        self.run(move |storage| storage.delete_empty_record_dir(&collection_id, &record_id))
            .await
    }

    /// Async [`Storage::list`].
    pub async fn list(&self, prefix: String) -> Result<Vec<ObjectInfo>> {
        self.run(move |storage| storage.list(&prefix)).await
    }

    /// Async [`Storage::list_record_files`].
    pub async fn list_record_files(
        &self,
        collection_id: String,
        record_id: String,
    ) -> Result<Vec<StoredFileAttributes>> {
        self.run(move |storage| storage.list_record_files(&collection_id, &record_id))
            .await
    }

    /// Async [`Storage::thumb_exists`].
    pub async fn thumb_exists(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
        size: ThumbSize,
    ) -> Result<bool> {
        self.run(move |storage| storage.thumb_exists(&collection_id, &record_id, &filename, &size))
            .await
    }

    /// Async [`Storage::ensure_thumb`].
    pub async fn ensure_thumb(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
        size: ThumbSize,
        options: ThumbOptions,
    ) -> Result<Option<ThumbFileInfo>> {
        self.run(move |storage| {
            storage.ensure_thumb(&collection_id, &record_id, &filename, &size, &options)
        })
        .await
    }

    /// Async [`Storage::ensure_thumb_with_source`].
    pub async fn ensure_thumb_with_source(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
        size: ThumbSize,
        options: ThumbOptions,
        original_content_type: Option<String>,
    ) -> Result<Option<ThumbFileInfo>> {
        self.run(move |storage| {
            storage.ensure_thumb_with_source(
                &collection_id,
                &record_id,
                &filename,
                &size,
                &options,
                original_content_type.as_deref(),
            )
        })
        .await
    }

    /// Async [`Storage::read_thumb`].
    pub async fn read_thumb(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
        size: ThumbSize,
    ) -> Result<StoredFileData> {
        self.run(move |storage| storage.read_thumb(&collection_id, &record_id, &filename, &size))
            .await
    }

    /// Async [`Storage::open_thumb`].
    pub async fn open_thumb(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
        size: ThumbSize,
    ) -> Result<StoredFileReader> {
        self.run(move |storage| storage.open_thumb(&collection_id, &record_id, &filename, &size))
            .await
    }

    /// Async [`Storage::open_thumb_range`].
    pub async fn open_thumb_range(
        &self,
        collection_id: String,
        record_id: String,
        filename: String,
        size: ThumbSize,
        offset: u64,
    ) -> Result<StoredFileReader> {
        self.run(move |storage| {
            storage.open_thumb_range(&collection_id, &record_id, &filename, &size, offset)
        })
        .await
    }

    /// Async [`Storage::copy`].
    pub async fn copy(&self, source_key: String, dest_key: String) -> Result<()> {
        self.run(move |storage| storage.copy(&source_key, &dest_key))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thumbs::ThumbSize;

    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[tokio::test]
    async fn round_trips_through_spawn_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let storage = AsyncStorage::new(Storage::local(dir.path()).unwrap());

        let stored = storage
            .save(
                "collection12345".to_string(),
                "record123456789".to_string(),
                Upload::new(PNG_1X1.to_vec(), "avatar.png"),
                SaveOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(stored.content_type, "image/png");

        let data = storage
            .read(
                "collection12345".to_string(),
                "record123456789".to_string(),
                stored.name.clone(),
            )
            .await
            .unwrap();
        assert_eq!(data.data, PNG_1X1);

        let thumb = storage
            .ensure_thumb(
                "collection12345".to_string(),
                "record123456789".to_string(),
                stored.name.clone(),
                ThumbSize::DEFAULT,
                ThumbOptions::default(),
            )
            .await
            .unwrap();
        assert!(thumb.is_some());

        storage
            .delete(
                "collection12345".to_string(),
                "record123456789".to_string(),
                stored.name,
            )
            .await
            .unwrap();
        assert!(
            storage
                .list_record_files("collection12345".to_string(), "record123456789".to_string())
                .await
                .unwrap()
                .is_empty()
        );
    }
}
