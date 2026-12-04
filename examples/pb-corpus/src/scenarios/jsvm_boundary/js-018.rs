// id: js-018
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/lib/media_public.js#L68-L88
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). A public media route
//     generates a thumbnail with `fsys.createThumb(file, size)` and serves it with
//     `fsys.serve(...)`, falling back to the original file for non-image types.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: the native composition is the built-in stored-file handler, which is
// PocketBase's own `createThumb` + `serve` pair behind one URL:
// `GET /api/files/<collection>/<record>/<filename>?thumb=100x100` lazily
// generates the thumbnail, stores it next to the original
// (`thumbs_<name>/<size>_<name>`) and serves the thumbnail bytes; without
// `thumb` it serves the original. No custom route is needed, and
// `Storage::ensure_thumb` is the callable API behind it.
//
// Deviation: this row does not call `Storage::ensure_thumb` directly because the
// corpus package cannot name its `ThumbSize`/`ThumbOptions` arguments (the
// `ferrobase-files` crate is not a dependency and `ferrobase-core` does not
// re-export them); the HTTP path is the same pipeline and is what a Rust
// extension gets for free.

use super::*;

/// Media collection used by this row.
const MEDIA: &str = "media";
/// The record that owns the fixture file.
const RECORD: &str = "recjs018";

#[tokio::test]
async fn js_018_stored_file_handler_generates_and_serves_a_thumbnail() {
    let app = crate::boot().await;
    let collection = create_base(&app, MEDIA, vec![Field::file("photo", 5 * 1024 * 1024)]).await;
    let bytes = png_32x32();
    seed_record_with_file(&app, MEDIA, RECORD, "photo", "pic.png", &bytes).await;

    // The original file is served with the stored bytes.
    let reply = crate::get(&app, &format!("/api/files/{MEDIA}/{RECORD}/pic.png")).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("image/png"),
        "the content type is derived from the stored name"
    );
    assert_eq!(
        reply.body, bytes,
        "the original bytes are streamed unchanged"
    );

    // `fsys.createThumb(file, "100x100")` + `fsys.serve(...)` behind one URL:
    // the first thumbnail request generates and stores the thumbnail.
    let reply = crate::get(
        &app,
        &format!("/api/files/{MEDIA}/{RECORD}/pic.png?thumb=100x100"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(
        reply
            .header("content-type")
            .is_some_and(|content_type| content_type.starts_with("image/")),
        "the thumbnail response is an image, got {:?}",
        reply.header("content-type")
    );
    assert!(!reply.body.is_empty(), "the served thumbnail has bytes");

    // The thumbnail really was created and stored next to the original file:
    // `thumbs_<filename>/<size>_<filename>`.
    let thumb_path = storage_file_path(&app, &collection.id, RECORD, "pic.png")
        .parent()
        .expect("record directory")
        .join("thumbs_pic.png")
        .join("100x100_pic.png");
    assert!(
        thumb_path.is_file(),
        "the lazily generated thumbnail is stored at {}",
        thumb_path.display()
    );

    // The fallback branch: a non-image file has no thumbnail, so the same URL
    // keeps serving the original bytes.
    let text_bytes = b"not an image".to_vec();
    seed_record_with_file(
        &app,
        MEDIA,
        "recjs018_text",
        "photo",
        "notes.txt",
        &text_bytes,
    )
    .await;
    let reply = crate::get(
        &app,
        &format!("/api/files/{MEDIA}/recjs018_text/notes.txt?thumb=100x100"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.body, text_bytes,
        "a non-image file falls back to the original bytes"
    );
}
