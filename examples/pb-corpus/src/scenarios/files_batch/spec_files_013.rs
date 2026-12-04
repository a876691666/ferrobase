// id: spec-platform-filesystem-001
// pb_ref: Local filesystem layout and atomic saves — tools/filesystem/filesystem.go:562
// design intent: local storage namespaces record files as
// `{collectionId}/{recordId}/{filename}` with thumbnails under
// `thumbs_{filename}/`; a save is size/MIME-checked and written atomically (a
// rejected save leaves no partial file), and deleting a record removes its
// whole directory.
//
// 场景摘要：Save two files for one record → both exist under the expected
// prefix; Save with maxSize exceeded → error and no partial file; delete the
// record dir removes files+thumbs; a path containing `..` is rejected.

use http::{HeaderMap, Method};
use serde_json::json;

use super::{
    PNG_8X8, assert_envelope, create_uploads_collection, post_multipart, start_server,
    upload_record,
};

// id: spec-platform-filesystem-001
#[tokio::test]
async fn spec_files_013_local_storage_uses_the_pocketbase_key_layout() {
    let app = crate::boot().await;
    let collection = create_uploads_collection(
        &app,
        "uploads",
        ferrobase_schema::Field::file("files", 0).with_option("maxSelect", json!(3)),
    )
    .await;
    let limited =
        create_uploads_collection(&app, "limited", ferrobase_schema::Field::file("files", 8)).await;
    let server = start_server(&app).await;

    // 1. Two files (plus an image for the thumbnail directory) are stored under
    //    `storage/{collectionId}/{recordId}/`, each with its `.attrs` sidecar.
    let reply = post_multipart(
        &server,
        "/api/collections/uploads/records",
        "spec-files-013-boundary",
        &[("title", "layout")],
        &[
            ("files", "first.txt", b"first file\n"),
            ("files", "second.txt", b"second file\n"),
            ("files", "pixel.png", PNG_8X8),
        ],
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id").to_owned();
    let stored: Vec<String> = created["files"]
        .as_array()
        .expect("the record stored the uploads")
        .iter()
        .map(|name| name.as_str().expect("file name").to_owned())
        .collect();
    assert_eq!(stored.len(), 3);

    let record_dir = app
        .data_dir()
        .join("storage")
        .join(&collection.id)
        .join(&record_id);
    assert!(record_dir.is_dir(), "the record directory exists");
    let names: Vec<String> = std::fs::read_dir(&record_dir)
        .expect("read the record directory")
        .map(|entry| {
            entry
                .expect("record directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    for name in &stored {
        assert!(
            names.contains(name),
            "{name} is stored under the record directory: {names:?}"
        );
        assert!(
            names.contains(&format!("{name}.attrs")),
            "the .attrs sidecar is stored next to {name}"
        );
        assert!(
            record_dir.join(name).is_file(),
            "the saved bytes are readable at the expected key"
        );
    }

    // A lazily generated thumbnail lands under `thumbs_<filename>/`.
    let image = &stored[2];
    let reply = server
        .request(
            Method::GET,
            &format!("/api/files/uploads/{record_id}/{image}?thumb=100x100"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "thumb response: {}", reply.text());
    assert!(
        record_dir
            .join(format!("thumbs_{image}"))
            .join(format!("100x100_{image}"))
            .is_file(),
        "the thumbnail is stored under thumbs_<filename>/"
    );

    // 2. A save above the field's maxSize is rejected before any partial file
    //    is written.
    let reply = upload_record(
        &server,
        "limited",
        &[("title", "too big")],
        "files",
        "big.txt",
        b"0123456789",
        None,
    )
    .await;
    assert_eq!(reply.status, 400, "oversize response: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], json!("Failed to create record."));
    assert_eq!(
        body["data"]["files"]["code"],
        json!("validation_file_size_limit")
    );
    let limited_root = app.data_dir().join("storage").join(&limited.id);
    let limited_entries = std::fs::read_dir(&limited_root)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(
        limited_entries, 0,
        "a rejected save must not leave a partial record file"
    );

    // 3. Traversal-shaped filename components never resolve. A dot segment is
    //    rejected by the router/URL layer (`File not found.` instead of the
    //    file handler's envelope), and a filename that merely contains `..` is
    //    looked up and rejected with PocketBase's generic 404.
    for attempted in [
        format!("/api/files/uploads/{record_id}/%2e%2e%2F{}", stored[0]),
        format!("/api/files/uploads/{record_id}/%2e%2e"),
    ] {
        let reply = server
            .request(Method::GET, &attempted, None, HeaderMap::new())
            .await;
        assert_eq!(reply.status, 404, "traversal {attempted}: {}", reply.text());
        assert!(
            reply.text().contains("File not found.")
                || reply
                    .text()
                    .contains("The requested resource wasn't found."),
            "traversal is rejected, never served: {}",
            reply.text()
        );
        assert_ne!(reply.body, PNG_8X8);
    }
    let reply = server
        .request(
            Method::GET,
            &format!("/api/files/uploads/{record_id}/..{}", stored[0]),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");

    // 4. Deleting the record removes the whole directory, thumbnails included.
    let reply = server
        .request(
            Method::DELETE,
            &format!("/api/collections/uploads/records/{record_id}"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 204, "delete response: {}", reply.text());
    assert!(
        !record_dir.exists(),
        "the record directory (files + thumbs) is gone"
    );

    server.shutdown().await;
}
