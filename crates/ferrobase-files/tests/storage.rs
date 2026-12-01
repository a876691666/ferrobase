//! End-to-end tests of the public `Storage` API and PocketBase's on-disk
//! conventions.

use std::io::Cursor;
use std::path::Path;

use base64::Engine as _;
use ferrobase_files::{
    SaveOptions, Storage, StorageError, ThumbOptions, ThumbSize, Upload, file_key, record_key,
    storage_root, thumb_key, thumbs_dir_key,
};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use md5::{Digest, Md5};

const COLLECTION: &str = "collection12345";
const RECORD: &str = "record123456789";

fn open() -> (tempfile::TempDir, Storage) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::local(dir.path()).unwrap();
    (dir, storage)
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let image = RgbaImage::from_fn(width, height, |x, y| {
        Rgba([(x % 256) as u8, (y % 256) as u8, 64, 255])
    });
    let mut buffer = Vec::new();
    DynamicImage::ImageRgba8(image)
        .write_to(&mut Cursor::new(&mut buffer), ImageFormat::Png)
        .unwrap();
    buffer
}

fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let image = RgbaImage::from_fn(width, height, |x, y| {
        Rgba([(x % 256) as u8, (y % 256) as u8, 64, 255])
    });
    let mut buffer = Vec::new();
    JpegEncoder::new_with_quality(&mut buffer, 90)
        .encode_image(&image)
        .unwrap();
    buffer
}

fn save_text(storage: &Storage, name: &str, body: &str) -> ferrobase_files::StoredFile {
    storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(body.as_bytes().to_vec(), name),
            &SaveOptions::unlimited(),
        )
        .unwrap()
}

fn attrs_path(dir: &Path, stored: &ferrobase_files::StoredFile) -> std::path::PathBuf {
    storage_root(dir)
        .join(COLLECTION)
        .join(RECORD)
        .join(format!("{}.attrs", stored.name))
}

fn expected_md5(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(Md5::digest(bytes))
}

fn read_attrs(dir: &Path, stored: &ferrobase_files::StoredFile) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(attrs_path(dir, stored)).unwrap()).unwrap()
}

fn decoded_dimensions(bytes: &[u8]) -> (u32, u32) {
    let image = image::load_from_memory(bytes).unwrap();
    (image.width(), image.height())
}

#[test]
fn saves_file_using_pocketbase_layout() {
    let (dir, storage) = open();
    let stored = save_text(&storage, "Hello World.txt", "hello");

    assert!(stored.name.starts_with("hello_world_"));
    assert!(stored.name.ends_with(".txt"));

    let expected = dir
        .path()
        .join("storage")
        .join(COLLECTION)
        .join(RECORD)
        .join(&stored.name);
    assert_eq!(
        expected,
        storage_root(dir.path())
            .join(COLLECTION)
            .join(RECORD)
            .join(&stored.name)
    );
    assert!(expected.is_file(), "missing {}", expected.display());
    let attrs_path = format!("{}.attrs", expected.display());
    assert!(Path::new(&attrs_path).is_file());

    // The Go-compatible sidecar carries the content type and original name,
    // every empty `user.*` key, and the base64 MD5 of the stored bytes.
    let attrs = read_attrs(dir.path(), &stored);
    assert_eq!(attrs["user.content_type"], "text/plain; charset=utf-8");
    assert_eq!(
        attrs["user.metadata"]["original-filename"],
        "Hello World.txt"
    );
    assert_eq!(attrs["user.cache_control"], "");
    assert_eq!(attrs["user.content_disposition"], "");
    assert_eq!(attrs["user.content_encoding"], "");
    assert_eq!(attrs["user.content_language"], "");
    assert_eq!(attrs["md5"], expected_md5(b"hello"));
}

#[test]
fn reads_stored_bytes_and_reports_not_found() {
    let (_dir, storage) = open();
    let stored = save_text(&storage, "notes.txt", "hello world");

    let read = storage.read(COLLECTION, RECORD, &stored.name).unwrap();
    assert_eq!(read.data, b"hello world");
    assert_eq!(read.content_type, "text/plain; charset=utf-8");
    assert_eq!(read.size, 11);
    assert_eq!(read.original_name.as_deref(), Some("notes.txt"));
    assert!(read.modified.is_some());

    let err = storage
        .read(COLLECTION, RECORD, "missing_aaaaaaaaaa.txt")
        .unwrap_err();
    assert!(err.is_not_found());
    assert!(matches!(err, StorageError::NotFound(_)));
}

#[test]
fn open_streams_stored_files_without_buffering() {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let (_dir, storage) = open();
    let stored = save_text(&storage, "notes.txt", "0123456789");

    let mut reader = storage.open(COLLECTION, RECORD, &stored.name).unwrap();
    assert!(reader.is_streaming(), "local storage must stream from disk");
    assert_eq!(reader.name, stored.name);
    assert_eq!(reader.size, 10);
    assert_eq!(reader.content_type, "text/plain; charset=utf-8");
    assert_eq!(reader.original_name.as_deref(), Some("notes.txt"));

    // Range-style access: seek and read only the tail.
    reader.body.seek(SeekFrom::Start(7)).unwrap();
    let mut tail = String::new();
    reader.body.read_to_string(&mut tail).unwrap();
    assert_eq!(tail, "789");

    let err = storage
        .open(COLLECTION, RECORD, "missing_aaaaaaaaaa.txt")
        .unwrap_err();
    assert!(err.is_not_found());
}

#[test]
fn open_thumb_streams_generated_thumbnails() {
    use std::io::Read as _;

    let (_dir, storage) = open();
    let bytes = png(8, 8);
    let stored = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(bytes, "pic.png"),
            &SaveOptions::default(),
        )
        .unwrap();
    let size = ThumbSize::parse("4x4").unwrap();
    storage
        .ensure_thumb(
            COLLECTION,
            RECORD,
            &stored.name,
            &size,
            &ThumbOptions::default(),
        )
        .unwrap()
        .expect("image thumbnail");

    let mut reader = storage
        .open_thumb(COLLECTION, RECORD, &stored.name, &size)
        .unwrap();
    assert!(reader.is_streaming());
    assert!(!reader.is_empty());
    let mut bytes = Vec::new();
    reader.body.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes.len() as i64, reader.size);
}

#[test]
fn attributes_expose_metadata_without_body() {
    let (_dir, storage) = open();
    let stored = save_text(&storage, "notes.txt", "abc");
    let attributes = storage
        .attributes(COLLECTION, RECORD, &stored.name)
        .unwrap();
    assert_eq!(attributes.name, stored.name);
    assert_eq!(attributes.key, stored.key);
    assert_eq!(attributes.size, 3);
    assert_eq!(attributes.content_type, "text/plain; charset=utf-8");
    assert_eq!(attributes.original_name.as_deref(), Some("notes.txt"));
    assert_eq!(
        file_key(COLLECTION, RECORD, &stored.name).unwrap(),
        stored.key
    );
    assert_eq!(
        record_key(COLLECTION, RECORD).unwrap(),
        format!("{COLLECTION}/{RECORD}")
    );
}

#[test]
fn creates_unique_names_for_identical_uploads() {
    let (_dir, storage) = open();
    let mut names = Vec::new();
    for _ in 0..3 {
        let stored = save_text(&storage, "same.txt", "same content");
        names.push(stored.name);
    }
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 3, "each upload needs its own random suffix");
    assert_eq!(
        storage.list_record_files(COLLECTION, RECORD).unwrap().len(),
        3
    );
}

#[test]
fn rejects_too_large_and_disallowed_uploads() {
    let (_dir, storage) = open();

    let err = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(b"12345".to_vec(), "big.txt"),
            &SaveOptions::default().with_max_size(4),
        )
        .unwrap_err();
    assert!(matches!(err, StorageError::TooLarge { size: 5, max: 4 }));

    let err = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(b"hello".to_vec(), "hello.txt"),
            &SaveOptions::default().with_allowed_mime_types(["image/png"]),
        )
        .unwrap_err();
    match err {
        StorageError::MimeRejected { detected, .. } => {
            assert_eq!(detected, "text/plain; charset=utf-8")
        }
        other => panic!("unexpected error: {other}"),
    }

    // The 5 MiB default limit is applied when no explicit limit is given.
    let err = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(
                vec![b'a'; (ferrobase_files::DEFAULT_MAX_FILE_SIZE + 1) as usize],
                "huge.txt",
            ),
            &SaveOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(err, StorageError::TooLarge { .. }));
}

#[test]
fn rejects_path_traversal_and_unsafe_names() {
    let (_dir, storage) = open();
    for filename in [
        "../secret.txt",
        "..",
        ".",
        "/etc/passwd",
        "a/b.txt",
        "a\\b.txt",
        ".attrs",
        "data.txt.attrs",
        "line\nbreak.txt",
    ] {
        let err = storage.read(COLLECTION, RECORD, filename).unwrap_err();
        assert!(
            matches!(err, StorageError::InvalidName(_)),
            "filename {filename:?} was accepted: {err}"
        );
    }

    for collection in ["../collection", "collection/child", "", "..", ".hidden"] {
        assert!(
            storage.read(collection, RECORD, "file.txt").is_err(),
            "collection {collection:?} was accepted"
        );
    }
}

#[test]
fn deletes_file_attrs_and_thumbnails() {
    let (dir, storage) = open();
    let stored = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(png(200, 100), "photo.png"),
            &SaveOptions::default(),
        )
        .unwrap();
    let thumb = storage
        .ensure_thumb(
            COLLECTION,
            RECORD,
            &stored.name,
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap()
        .expect("png files are thumbnailable");

    let original = storage_root(dir.path())
        .join(COLLECTION)
        .join(RECORD)
        .join(&stored.name);
    let thumbs_dir = storage_root(dir.path())
        .join(COLLECTION)
        .join(RECORD)
        .join(format!("thumbs_{}", stored.name));
    assert!(thumbs_dir.is_dir());
    assert!(thumbs_dir.join(thumb.name.clone()).is_file());

    // The stored thumbnail can be read back without regenerating it.
    let thumbnail = storage
        .read_thumb(COLLECTION, RECORD, &stored.name, &ThumbSize::DEFAULT)
        .unwrap();
    assert_eq!(thumbnail.name, thumb.name);
    assert_eq!(thumbnail.content_type, "image/png");
    assert_eq!(thumbnail.size, thumbnail.data.len() as i64);
    assert!(thumbnail.data.starts_with(&[0x89, 0x50, 0x4e, 0x47]));

    storage.delete(COLLECTION, RECORD, &stored.name).unwrap();
    assert!(!original.exists());
    assert!(!Path::new(&format!("{}.attrs", original.display())).exists());
    assert!(!thumbs_dir.exists());

    assert!(
        storage
            .delete(COLLECTION, RECORD, &stored.name)
            .unwrap_err()
            .is_not_found()
    );
}

#[test]
fn lists_record_files_sorted_and_without_thumbs() {
    let (_dir, storage) = open();
    let zebra = save_text(&storage, "zebra.txt", "z");
    let alpha = save_text(&storage, "alpha.txt", "a");
    storage
        .ensure_thumb(
            COLLECTION,
            RECORD,
            &save_image(&storage, "image.png", png(100, 100)).name,
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap();

    let files = storage.list_record_files(COLLECTION, RECORD).unwrap();
    let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
    assert_eq!(names.len(), 3, "thumbnails must be excluded: {names:?}");
    assert!(names.windows(2).all(|pair| pair[0] <= pair[1]));
    assert!(names.contains(&zebra.name.as_str()));
    assert!(names.contains(&alpha.name.as_str()));
    assert!(!names.iter().any(|name| name.starts_with("100x100_")));

    // The flat, Go-compatible listing does include thumbnails.
    let all = storage.list(&format!("{COLLECTION}/{RECORD}/")).unwrap();
    assert!(all.len() > files.len(), "flat list = {all:?}");
}

fn save_image(storage: &Storage, name: &str, bytes: Vec<u8>) -> ferrobase_files::StoredFile {
    storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(bytes, name),
            &SaveOptions::default(),
        )
        .unwrap()
}

#[test]
fn generates_thumbnails_lazily_with_expected_dimensions() {
    let (dir, storage) = open();
    let stored = save_image(&storage, "landscape.png", png(300, 200));

    // Nothing is generated on upload, exactly like PocketBase.
    assert!(
        !storage
            .thumb_exists(COLLECTION, RECORD, &stored.name, &ThumbSize::DEFAULT)
            .unwrap()
    );
    let thumbs_dir = dir
        .path()
        .join("storage")
        .join(COLLECTION)
        .join(RECORD)
        .join(format!("thumbs_{}", stored.name));
    assert!(!thumbs_dir.exists());

    let expected_key = thumb_key(COLLECTION, RECORD, &stored.name, &ThumbSize::DEFAULT).unwrap();
    assert_eq!(
        expected_key,
        format!(
            "{}/{}/thumbs_{}/100x100_{}",
            COLLECTION, RECORD, stored.name, stored.name
        )
    );
    assert_eq!(
        thumbs_dir_key(COLLECTION, RECORD, &stored.name).unwrap(),
        format!("{COLLECTION}/{RECORD}/thumbs_{}", stored.name)
    );

    let thumb = storage
        .ensure_thumb(
            COLLECTION,
            RECORD,
            &stored.name,
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(thumb.name, format!("100x100_{}", stored.name));
    assert_eq!(thumb.content_type, "image/png");

    let bytes = std::fs::read(thumbs_dir.join(&thumb.name)).unwrap();
    assert_eq!(decoded_dimensions(&bytes), (100, 100));
    assert!(
        storage
            .thumb_exists(COLLECTION, RECORD, &stored.name, &ThumbSize::DEFAULT)
            .unwrap()
    );

    // A second call reuses the existing thumbnail.
    let again = storage
        .ensure_thumb(
            COLLECTION,
            RECORD,
            &stored.name,
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(again.key, thumb.key);
}

#[test]
fn generates_aspect_preserving_and_jpeg_thumbnails() {
    let (dir, storage) = open();
    let stored = save_image(&storage, "portrait.png", png(300, 200));

    let aspect = ThumbSize::parse("0x100").unwrap();
    let thumb = storage
        .ensure_thumb(
            COLLECTION,
            RECORD,
            &stored.name,
            &aspect,
            &ThumbOptions::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(thumb.name, format!("0x100_{}", stored.name));
    assert_eq!(thumb.content_type, "image/png");
    let thumb_bytes = std::fs::read(
        dir.path()
            .join("storage")
            .join(COLLECTION)
            .join(RECORD)
            .join(format!("thumbs_{}", stored.name))
            .join(&thumb.name),
    )
    .unwrap();
    assert_eq!(decoded_dimensions(&thumb_bytes), (150, 100));

    let jpeg_file = save_image(&storage, "photo.jpg", jpeg(300, 200));
    let thumb = storage
        .ensure_thumb(
            COLLECTION,
            RECORD,
            &jpeg_file.name,
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(thumb.content_type, "image/jpeg");
    assert_eq!(
        &std::fs::read(
            dir.path()
                .join("storage")
                .join(COLLECTION)
                .join(RECORD)
                .join(format!("thumbs_{}", jpeg_file.name))
                .join(&thumb.name)
        )
        .unwrap()[..2],
        &[0xff, 0xd8]
    );
}

#[test]
fn skips_thumbnails_for_non_image_files() {
    let (_dir, storage) = open();
    let stored = save_text(&storage, "notes.txt", "hello");
    assert!(
        storage
            .ensure_thumb(
                COLLECTION,
                RECORD,
                &stored.name,
                &ThumbSize::DEFAULT,
                &ThumbOptions::default(),
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn detects_content_types_on_save() {
    let (_dir, storage) = open();

    let image = save_image(&storage, "image.png", png(4, 4));
    assert_eq!(image.content_type, "image/png");

    let text = save_text(&storage, "readme.txt", "hello");
    assert_eq!(text.content_type, "text/plain; charset=utf-8");

    let svg = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
                "logo.svg",
            ),
            &SaveOptions::default(),
        )
        .unwrap();
    assert_eq!(svg.content_type, "image/svg+xml");

    // PocketBase ignores the client-declared type and stores the bytes-based
    // detection result, even when that is the generic fallback.
    let unknown = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(vec![0x00, 0xff, 0x01, 0x02], "blob.dat")
                .with_content_type("application/x-custom"),
            &SaveOptions::default(),
        )
        .unwrap();
    assert_eq!(unknown.content_type, "application/octet-stream");
    assert_eq!(
        read_attrs(_dir.path(), &unknown)["user.content_type"],
        "application/octet-stream"
    );

    // The filename extension is not part of the decision either: a DOCX archive
    // is detected from its entries, and a plain ZIP named `.docx` stays a ZIP.
    let mut docx = vec![0x50, 0x4b, 0x03, 0x04];
    docx.extend_from_slice(&[0u8; 22]);
    docx.extend_from_slice(&15u16.to_le_bytes());
    docx.extend_from_slice(&0u16.to_le_bytes());
    docx.extend_from_slice(b"[Content_Types]");
    let docx_ext = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(docx, "report.docx"),
            &SaveOptions::default(),
        )
        .unwrap();
    assert_eq!(docx_ext.content_type, "application/zip");
}

/// Matrix captured from the Go oracle: high-byte non-UTF-8 payloads are
/// `text/plain; charset=iso-8859-1` even when the client declares
/// `application/octet-stream` or `text/plain`, while binary control bytes
/// still fall back to `application/octet-stream`.
#[test]
fn stores_go_mimetype_content_type_matrix() {
    let (dir, storage) = open();

    let cases: [(&[u8], &str, &str); 5] = [
        // 0xAB is Latin-1 text for Go's mimetype, not binary.
        (
            &[0xAB; 64],
            "application/octet-stream",
            "text/plain; charset=iso-8859-1",
        ),
        (&[0xAB; 64], "text/plain", "text/plain; charset=iso-8859-1"),
        // C1 bytes select Windows-1252 in Go's charset helper.
        (
            &[0x85, b'a'],
            "application/octet-stream",
            "text/plain; charset=windows-1252",
        ),
        (
            b"hello world\n",
            "application/octet-stream",
            "text/plain; charset=utf-8",
        ),
        // NUL is a binary-data byte, so the bytes stay `application/octet-stream`
        // no matter what the client declared.
        (
            &[0x00, 0xFF, 0x01, 0x02],
            "application/octet-stream",
            "application/octet-stream",
        ),
    ];

    for (index, (bytes, declared, expected)) in cases.into_iter().enumerate() {
        let name = format!("matrix{index}.bin");
        let stored = storage
            .save(
                COLLECTION,
                RECORD,
                Upload::new(bytes.to_vec(), name).with_content_type(declared),
                &SaveOptions::unlimited(),
            )
            .unwrap();
        assert_eq!(stored.content_type, expected, "case {index}");

        let attrs = read_attrs(dir.path(), &stored);
        assert_eq!(attrs["user.content_type"], expected, "attrs case {index}");
        assert_eq!(attrs["md5"], expected_md5(bytes), "md5 case {index}");

        let read = storage.read(COLLECTION, RECORD, &stored.name).unwrap();
        assert_eq!(read.content_type, expected, "served case {index}");
        assert_eq!(read.data, bytes);
    }

    // A `.txt` extension must not turn Latin-1 bytes into UTF-8.
    let stored = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(vec![0xAB; 64], "latin.txt").with_content_type("text/plain"),
            &SaveOptions::unlimited(),
        )
        .unwrap();
    assert_eq!(stored.content_type, "text/plain; charset=iso-8859-1");
}

#[test]
fn deletes_record_directories() {
    let (_dir, storage) = open();
    save_text(&storage, "one.txt", "1");
    let image = save_image(&storage, "two.png", png(10, 10));
    storage
        .ensure_thumb(
            COLLECTION,
            RECORD,
            &image.name,
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap();
    assert!(!storage.is_empty_record_dir(COLLECTION, RECORD).unwrap());

    let deleted = storage.delete_record_dir(COLLECTION, RECORD).unwrap();
    assert!(
        deleted.len() >= 3,
        "expected original files + thumb, got {deleted:?}"
    );
    assert!(storage.is_empty_record_dir(COLLECTION, RECORD).unwrap());
    assert!(
        storage
            .list_record_files(COLLECTION, RECORD)
            .unwrap()
            .is_empty()
    );

    // Deleting an already empty record dir is a no-op, not an error.
    assert_eq!(
        storage.delete_record_dir(COLLECTION, RECORD).unwrap(),
        Vec::<String>::new()
    );
    assert!(!storage.delete_empty_record_dir(COLLECTION, RECORD).unwrap());
}

#[test]
fn empty_upload_of_a_record_can_be_cleaned_up() {
    let (_dir, storage) = open();
    save_text(&storage, "one.txt", "1");
    assert!(!storage.delete_empty_record_dir(COLLECTION, RECORD).unwrap());

    // Deleting the remaining files leaves the directory behind; the file field
    // cleans it up with `delete_empty_record_dir`.
    for file in storage.list_record_files(COLLECTION, RECORD).unwrap() {
        storage.delete(COLLECTION, RECORD, &file.name).unwrap();
    }
    assert!(storage.delete_empty_record_dir(COLLECTION, RECORD).unwrap());
    assert!(storage.is_empty_record_dir(COLLECTION, RECORD).unwrap());
}

#[test]
fn refuses_symlinked_storage_escapes() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), b"top secret").unwrap();
        let storage = Storage::local(dir.path()).unwrap();
        std::fs::create_dir_all(storage_root(dir.path()).join(COLLECTION)).unwrap();
        symlink(
            outside.path(),
            storage_root(dir.path()).join(COLLECTION).join(RECORD),
        )
        .unwrap();

        let err = storage.read(COLLECTION, RECORD, "secret.txt").unwrap_err();
        assert!(matches!(err, StorageError::InvalidName(_)));
        assert!(
            storage
                .save(
                    COLLECTION,
                    RECORD,
                    Upload::new(b"data".to_vec(), "new.txt"),
                    &SaveOptions::default(),
                )
                .is_err()
        );
    }
}

#[test]
fn writes_sidecar_compatible_with_go_fileblob() {
    let (dir, storage) = open();
    let bytes = png(2, 2);
    let stored = save_image(&storage, "photo.png", bytes.clone());
    let attrs = read_attrs(dir.path(), &stored);

    // Exactly the shape Go's `fileblob` driver writes (and reads back): all
    // five `user.*` strings, metadata and the base64 MD5 digest.
    assert_eq!(attrs["user.content_type"], "image/png");
    assert_eq!(
        attrs["user.metadata"],
        serde_json::json!({"original-filename": "photo.png"})
    );
    assert_eq!(attrs["md5"], expected_md5(&bytes));

    // Field order matches Go's `fileblob.xattrs` struct.
    let raw = std::fs::read_to_string(attrs_path(dir.path(), &stored)).unwrap();
    let ordered = [
        "user.cache_control",
        "user.content_disposition",
        "user.content_encoding",
        "user.content_language",
        "user.content_type",
        "user.metadata",
        "md5",
    ];
    let mut cursor = 0;
    for key in ordered {
        let position = raw[cursor..]
            .find(key)
            .unwrap_or_else(|| panic!("{key} missing from {raw}"));
        cursor += position + key.len();
    }
    assert!(
        !raw.contains("null"),
        "Go writes {{}} metadata, not null: {raw}"
    );
}

/// Thumbnails are written through Go's `Upload(content)` path, which carries
/// no metadata: the sidecar must contain `"user.metadata":{}` plus the digest
/// of the encoded thumbnail, never `null` and never a missing key.
#[test]
fn thumbnail_sidecar_matches_go_upload_without_metadata() {
    let (dir, storage) = open();
    let stored = save_image(&storage, "photo.png", png(100, 100));
    let thumb = storage
        .ensure_thumb(
            COLLECTION,
            RECORD,
            &stored.name,
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap()
        .unwrap();

    let thumb_path = storage_root(dir.path())
        .join(COLLECTION)
        .join(RECORD)
        .join(format!("thumbs_{}", stored.name))
        .join(&thumb.name);
    let attrs: serde_json::Value =
        serde_json::from_slice(&std::fs::read(format!("{}.attrs", thumb_path.display())).unwrap())
            .unwrap();
    let bytes = std::fs::read(&thumb_path).unwrap();
    assert_eq!(attrs["user.metadata"], serde_json::json!({}));
    assert_eq!(attrs["user.content_type"], "image/png");
    assert_eq!(attrs["md5"], expected_md5(&bytes));
    assert_eq!(attrs["user.cache_control"], "");
}

#[test]
fn deletes_a_whole_collection_directory() {
    let (_dir, storage) = open();
    save_text(&storage, "one.txt", "1");
    save_image(&storage, "two.png", png(10, 10));
    storage
        .save(
            "othercollection1",
            RECORD,
            Upload::new(b"keep me".to_vec(), "other.txt"),
            &SaveOptions::unlimited(),
        )
        .unwrap();

    let deleted = storage.delete_collection_dir(COLLECTION).unwrap();
    assert_eq!(deleted.len(), 2);
    assert!(storage.list(&format!("{COLLECTION}/")).unwrap().is_empty());
    assert_eq!(storage.list("othercollection1/").unwrap().len(), 1);

    // Invalid collection ids are rejected before touching the filesystem.
    assert!(storage.delete_collection_dir("../escape").is_err());
    assert!(storage.delete_collection_dir("").is_err());
}

#[test]
fn accepts_zero_byte_uploads_like_pocketbase() {
    let (dir, storage) = open();

    // PocketBase's multipart path (`NewFileFromMultipart` + `UploadMultipart`)
    // stores zero-byte uploads; `mimetype` reports them as plain `text/plain`.
    let stored = storage
        .save(
            COLLECTION,
            RECORD,
            Upload::new(Vec::new(), "empty.bin"),
            &SaveOptions::default(),
        )
        .unwrap();
    assert!(stored.name.starts_with("empty_"));
    assert!(stored.name.ends_with(".bin"));
    assert_eq!(stored.size, 0);
    assert_eq!(stored.content_type, "text/plain");

    let attrs = read_attrs(dir.path(), &stored);
    assert_eq!(attrs["user.content_type"], "text/plain");
    assert_eq!(attrs["user.metadata"]["original-filename"], "empty.bin");
    assert_eq!(attrs["user.cache_control"], "");
    // Go hashes the zero-byte body too; the digest is the MD5 of empty input.
    assert_eq!(attrs["md5"], expected_md5(b""));

    let read = storage.read(COLLECTION, RECORD, &stored.name).unwrap();
    assert!(read.data.is_empty());
    assert_eq!(read.size, 0);
    assert_eq!(read.content_type, "text/plain");
}

/// Guards the upload-latency fix: PocketBase's `fileblob` driver never calls
/// `Sync`, so Ferrobase must not fsync the blob, the `.attrs` sidecar or the
/// parent directory by default either. Fsyncing all three used to be the
/// dominant cost of a 1 MiB upload (~12-14 ms of a ~15 ms request; see
/// `lane/fixuploadperf`). The temp-file + rename sequence still keeps every
/// file whole and atomic; `LocalOptions { fsync: true }` remains available for
/// callers that want crash durability.
#[test]
fn local_storage_skips_fsync_by_default_like_pocketbase() {
    assert!(!ferrobase_files::LocalOptions::default().fsync);

    let dir = tempfile::tempdir().unwrap();
    let store = ferrobase_files::LocalObjectStore::new(dir.path()).unwrap();
    assert!(!store.fsync_enabled());

    // The durability opt-in still works.
    let store = ferrobase_files::LocalObjectStore::with_fsync(dir.path(), true).unwrap();
    assert!(store.fsync_enabled());
}
