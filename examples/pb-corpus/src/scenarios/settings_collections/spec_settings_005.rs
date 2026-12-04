// id: spec-platform-settings-005
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/settings_model.go#L427-L427
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/settings_model.go:427
// go: when `settings.s3.enabled`, `App.NewFilesystem` returns the S3 backend;
//     record uploads are written under `{collectionId}/{recordId}/{filename}`
//     in the configured bucket and downloads stream the same object back. The
//     key layout is identical to the local `pb_data/storage` backend, so
//     thumbnails and backups keep working (`thumbs_<filename>/<size>_<filename>`).
//
// Design intent: an operator flips storage to an object store and every record
// file must keep working through the same `/api/files/...` URL. The scenario
// runs the real upload route against an in-process S3 endpoint and pins the
// key layout, the served bytes/content type and the lazily generated thumbnail
// object.

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::{
    MockS3, PNG_1X1, create_file_collection, post_multipart, start_server,
};

#[tokio::test]
async fn spec_platform_settings_005() {
    let corpus = Corpus::boot(|_| {}).await;
    let s3 = MockS3::start().await;

    let reply = corpus
        .patch(
            "/api/settings",
            json!({
                "s3": {
                    "enabled": true,
                    "bucket": "corpus-bucket",
                    "region": "us-east-1",
                    "endpoint": s3.endpoint(),
                    "accessKey": "corpus-access",
                    "secret": "corpus-secret",
                    "forcePathStyle": true,
                }
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "S3 settings PATCH: {}", reply.text());

    let collection = create_file_collection(&corpus.app, "s3_files").await;
    let collection_id = collection.id.clone();
    let server = start_server(&corpus.app).await;

    // Upload a small PNG through the real record endpoint (multipart).
    let reply = post_multipart(
        &server,
        "/api/collections/s3_files/records",
        "spec-settings-005",
        &[("title", "stored in s3")],
        &[("files", "pic.png", PNG_1X1)],
        Some(corpus.token()),
    )
    .await;
    assert_eq!(reply.status, 200, "record upload: {}", reply.text());
    let record = reply.json();
    let record_id = record["id"].as_str().expect("record id").to_owned();
    let filename = record["files"]
        .as_str()
        .unwrap_or_else(|| panic!("the created record carries the stored file name: {record}"))
        .to_owned();
    assert!(
        filename.starts_with("pic_") && filename.ends_with(".png"),
        "the submitted name is normalized: {filename}"
    );

    // The bytes landed at the PocketBase key layout in the bucket.
    let object_key = format!("{collection_id}/{record_id}/{filename}");
    let stored = s3
        .object(&object_key)
        .expect("the upload was written to the S3 bucket at the expected key");
    assert_eq!(stored, PNG_1X1, "the stored object is the uploaded file");
    assert!(
        s3.requests().iter().any(|(method, target)| {
            method == "PUT" && target.starts_with(&format!("/corpus-bucket/{object_key}"))
        }),
        "the upload was a path-style PUT into the bucket: {:?}",
        s3.requests()
    );

    // `/api/files/...` serves the same bytes from the object store.
    let reply = corpus
        .get(&format!("/api/files/s3_files/{record_id}/{filename}"))
        .await;
    assert_eq!(reply.status, 200, "file download: {}", reply.text());
    assert_eq!(reply.body, PNG_1X1, "the downloaded bytes are the upload");
    assert_eq!(
        reply.header("content-type"),
        Some("image/png"),
        "the stored content type is served back"
    );

    // A thumb request lazily writes `thumbs_<filename>/100x100_<filename>`.
    let reply = corpus
        .get(&format!(
            "/api/files/s3_files/{record_id}/{filename}?thumb=100x100"
        ))
        .await;
    assert_eq!(reply.status, 200, "thumbnail download: {}", reply.text());
    assert_eq!(reply.header("content-type"), Some("image/png"));
    assert!(
        reply.body.starts_with(&[0x89, 0x50, 0x4e, 0x47]),
        "the thumbnail is a PNG"
    );
    let thumb_key = format!("{collection_id}/{record_id}/thumbs_{filename}/100x100_{filename}");
    assert!(
        s3.object(&thumb_key).is_some(),
        "the generated thumbnail is stored under the PocketBase thumb key: {:?}",
        s3.keys()
    );
}
