//! PocketBase-compatible file storage for Ferrobase.
//!
//! This crate is a standalone library: it implements the observable file
//! contract of PocketBase v0.42.3 (`tools/filesystem`, `apis/file.go` and the
//! `file` field rules) without depending on `ferrobase-core` and without
//! mounting any HTTP route.
//!
//! # Storage layout
//!
//! ```text
//! <data_dir>/storage/<collectionId>/<recordId>/<filename>
//! <data_dir>/storage/<collectionId>/<recordId>/<filename>.attrs
//! <data_dir>/storage/<collectionId>/<recordId>/thumbs_<filename>/<size>_<filename>
//! ```
//!
//! The layout, the `.attrs` sidecar JSON and the thumbnail naming match
//! PocketBase, so an existing `pb_data` directory can be served in place and a
//! directory written here can be opened by PocketBase.
//!
//! # Quick start
//!
//! ```no_run
//! use ferrobase_files::{SaveOptions, Storage, Upload};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let storage = Storage::local("/tmp/pb_data")?;
//! let stored = storage.save(
//!     "collection12345",
//!     "record123456789",
//!     Upload::new(b"hello world".to_vec(), "Hello World.txt"),
//!     &SaveOptions::default(),
//! )?;
//!
//! assert!(stored.name.starts_with("hello_world_"));
//! let bytes = storage.read("collection12345", "record123456789", &stored.name)?;
//! assert_eq!(bytes.data, b"hello world");
//! # Ok(())
//! # }
//! ```
//!
//! # What is covered
//!
//! - [`Storage`]: save/read/delete/list with PocketBase's exact path layout,
//!   atomic writes (`temp file + rename`, no `fsync` by default, matching
//!   PocketBase), collision-safe random suffixes and path-traversal/symlink
//!   protection.
//! - [`name`]: `NormalizeFilename` port (snake_case, double extensions,
//!   content-based extension detection, reserved `.attrs` names).
//! - [`thumbs`]: `WxH`/`WxHt`/`WxHb`/`WxHf`/`0xH`/`Wx0` thumbnails encoded the
//!   way PocketBase encodes them (JPEG stays JPEG, WebP becomes PNG, ...).
//! - [`mime`]: magic-byte + extension content-type detection, the `mimeTypes`
//!   allow-list and the `Serve` header helpers.
//! - [`token`]: [`FileTokenSigner`]/[`FileTokenVerifier`] boundaries so the API
//!   layer can plug the auth crate's JWT file tokens, plus a test signer.
//! - [`object_store`]: the [`ObjectStore`] trait, the local backend and the
//!   S3 backend ([`S3ObjectStore`]); [`s3`] holds the SigV4 client behind it.
//! - [`AsyncStorage`]: `spawn_blocking` wrappers for axum handlers.
//!
//! # Integration notes
//!
//! `POST /api/files/token` needs a [`FileTokenSigner`] from the auth crate
//! (claims: `{type: "file", id, collectionId}`, key
//! `record.TokenKey() + collection.FileToken.Secret`, default TTL 180s).
//!
//! `GET /api/files/{collection}/{record}/{filename}` maps onto this crate as:
//!
//! 1. `Storage::attributes(...)` to resolve the record file (PocketBase returns
//!    `404` when the record/field does not contain the filename);
//! 2. for `protected` fields: [`FileTokenVerifier::verify_file_token_for`] with
//!    the request's `?token=` value (the fallback to record view rules is an
//!    API/core concern);
//! 3. `?thumb=...` handling: accept the value only when
//!    [`is_servable_thumb_size`] says so, then
//!    [`Storage::ensure_thumb`]; on `Ok(None)` or an error serve the original,
//!    exactly like PocketBase's fallback;
//! 4. response headers: [`mime::serve_content_type`],
//!    [`mime::content_disposition`],
//!    [`mime::SERVED_CONTENT_SECURITY_POLICY`],
//!    [`mime::SERVED_CACHE_CONTROL`], and drop `X-Frame-Options`.
//!
//! Record file fields (`core/field_file.go`) map onto:
//!
//! - upload: `Storage::save(collection, record, Upload, &SaveOptions)` with
//!   `SaveOptions { max_size: field.max_size(), allowed_mime_types:
//!   field.mime_types }` — the returned [`StoredFile::name`] is the value to
//!   persist in the record column;
//! - delete: `Storage::delete(...)` (also removes thumbnails) and, after a
//!   failed create, `Storage::delete_empty_record_dir(...)`;
//! - record/collection deletion: `Storage::delete_record_dir(...)` /
//!   `Storage::delete_collection_dir(...)`;
//! - row values are just filenames: `Storage::list_record_files(...)` returns
//!   the originals for orphan checks.
//!
//! # Known gaps
//!
//! - S3 record-file storage is wired into the API handlers through
//!   `ferrobase_core::App::storage`: with `settings.s3.enabled` the same
//!   [`Storage`] facade stores, serves, thumbnails and deletes objects in the
//!   bucket, otherwise it stays local. Payloads at or above Go's 6 MiB
//!   threshold use a multipart upload (init/parts/complete/abort).
//! - Local `.attrs` sidecars are byte-compatible with Go's `fileblob.xattrs`
//!   (all `user.*` keys, `{}` metadata and the base64 MD5 digest).
//! - [`ObjectStore::open`] hands out a seekable [`ObjectBody`]: the local
//!   backend streams a real file handle with constant memory, while the S3
//!   backend still buffers the object (there is no seekable remote stream yet)
//!   and is the one remaining O(size) download path.
//! - View-collection file resolution (`FindRecordByViewFile`) is not part of
//!   this crate because it needs collection metadata; `ferrobase-api` owns the
//!   equivalent (`files::serve` + `view_query::resolve_view_file_field` /
//!   `view_query::find_view_file_record`) and passes the resolved base
//!   collection/record into the same [`Storage`] read/thumbnail APIs.

#![deny(missing_docs)]
#![forbid(unsafe_code)]
// The codec/thumbnail code below is a direct port of Go's image/JPEG/PNG
// paths. Clippy 1.97 added style lints (div_ceil, needless_range_loop, ...)
// that the crate's MSRV 1.89 toolchain does not enforce; keep the ported
// arithmetic readable and suppress those toolchain-only suggestions here.
#![allow(
    clippy::manual_div_ceil,
    clippy::manual_is_multiple_of,
    clippy::needless_range_loop,
    clippy::excessive_precision,
    clippy::unnecessary_cast,
    clippy::useless_conversion
)]

pub mod async_storage;
pub mod deflate;
pub mod error;

mod exif;
mod gif_encoder;
pub mod jpeg_decoder;
mod jpeg_encoder;
pub mod mime;
pub mod name;
pub mod object_store;
mod png_encoder;
mod resample;
pub mod s3;
pub mod storage;
pub mod thumbs;
pub mod token;

/// Directory (below the PocketBase data directory) holding uploaded files.
pub const STORAGE_DIR_NAME: &str = "storage";

/// Suffix of the blob metadata sidecar files written next to every object.
pub const ATTRS_EXT: &str = ".attrs";

/// Prefix of the per-file thumbnail directories (`thumbs_<filename>`).
pub const THUMBS_DIR_PREFIX: &str = "thumbs_";

/// PocketBase's default maximum upload size (5 MiB, `DefaultFileFieldMaxSize`).
pub const DEFAULT_MAX_FILE_SIZE: i64 = 5 << 20;

pub use async_storage::AsyncStorage;
pub use error::{Result, StorageError};
pub use name::{
    filepath_base, normalize_filename, normalize_filename_with_content, random_string,
    validate_filename, validate_key,
};
pub use object_store::{
    LocalObjectStore, META_ORIGINAL_FILENAME, ObjectAttributes, ObjectBody, ObjectData, ObjectInfo,
    ObjectReader, ObjectStore, RemoteObject, S3Config, S3ObjectStore, TEMP_FILE_PREFIX,
    WriteOptions,
};
pub use s3::{
    DEFAULT_MULTIPART_PART_SIZE, S3_MIN_PART_SIZE, S3Client, S3Error, S3HeadObject, S3ObjectData,
    S3ObjectInfo, S3PutOptions, S3ResponseError, S3RetryPolicy,
};
pub use storage::{
    LocalOptions, MAX_STORED_ORIGINAL_NAME_BYTES, SaveOptions, Storage, StoredFile,
    StoredFileAttributes, StoredFileData, StoredFileReader, ThumbFileInfo, Upload,
    effective_content_type, file_key, record_key, storage_root, thumb_key, thumbs_dir_key,
};
pub use thumbs::{
    DEFAULT_JPEG_QUALITY, DEFAULT_MAX_SOURCE_PIXELS, DEFAULT_THUMB_SIZE, ThumbAnchor, ThumbOptions,
    ThumbSize, Thumbnail, is_servable_thumb_size, thumb_filename, thumbs_dir_name,
};
pub use token::{
    DEFAULT_FILE_TOKEN_DURATION_SECS, FILE_TOKEN_TYPE, FileTokenProvider, FileTokenSigner,
    FileTokenSubject, FileTokenVerifier, TestFileTokenSigner, TokenError,
};
