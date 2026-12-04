// id: spec-platform-backups-003
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/backup_upload.go#L12-L12
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/backup_upload.go:12
// go: `POST /api/backups/upload` stores a user-supplied multipart file into the
//     backups filesystem (its own body limit). The uploaded *content* must be a
//     zip (`application/zip`), the name must not already exist, and the stored
//     key is the submitted base name. Success is `204`; failures are the
//     validation envelope under `data.file`; the endpoint is superuser-only.
//
// Design intent: restoring an archive exported from another instance goes
// through this upload. The scenario frames the multipart body exactly like Go's
// writer and pins the successful round trip (listed afterwards), the duplicate
// guard, the MIME rejection that ignores the file extension, and the missing
// file part.

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::{ZIP_BYTES, post_multipart, start_server};

#[tokio::test]
async fn spec_platform_backups_003() {
    let corpus = Corpus::boot(|_| {}).await;

    // Guest: the endpoint is superuser-only (checked before the multipart body).
    let reply = crate::post_json(&corpus.app, "/api/backups/upload", json!({})).await;
    assert_eq!(reply.status, 401, "guest backup upload: {}", reply.text());

    let token = corpus.token().to_owned();
    let server = start_server(&corpus.app).await;

    // A valid zip is stored under its original name.
    let reply = post_multipart(
        &server,
        "/api/backups/upload",
        "spec-backups-003-valid",
        &[],
        &[("file", "compat_upload.zip", ZIP_BYTES)],
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, 204, "backup upload: {}", reply.text());
    assert!(reply.body.is_empty(), "204 carries no body");

    let reply = corpus.get("/api/backups").await;
    assert_eq!(reply.status, 200, "backups list: {}", reply.text());
    let keys: Vec<String> = reply
        .json()
        .as_array()
        .expect("backup array")
        .iter()
        .filter_map(|item| item["key"].as_str().map(str::to_owned))
        .collect();
    assert!(
        keys.contains(&"compat_upload.zip".to_owned()),
        "the uploaded archive is listed: {keys:?}"
    );

    // Uploading the same name again is rejected instead of overwriting.
    let reply = post_multipart(
        &server,
        "/api/backups/upload",
        "spec-backups-003-duplicate",
        &[],
        &[("file", "compat_upload.zip", ZIP_BYTES)],
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, 400, "duplicate upload: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["message"],
        "An error occurred while validating the submitted data."
    );
    assert_eq!(
        body["data"]["file"],
        json!({
            "code": "validation_backup_name_exists",
            "message": "Backup file with the specified name already exists.",
        }),
        "{body}"
    );

    // The content type, not the extension, decides: a text body named `.zip`
    // (or a `.txt` body) is rejected as a non-zip upload.
    let reply = post_multipart(
        &server,
        "/api/backups/upload",
        "spec-backups-003-mime",
        &[],
        &[("file", "notes.txt", b"not a zip archive")],
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, 400, "non-zip upload: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["file"]["code"], "validation_invalid_mime_type",
        "{body}"
    );
    let message = body["data"]["file"]["message"]
        .as_str()
        .expect("the mime message");
    assert!(
        message.contains("mime type must be one of: application/zip."),
        "{body}"
    );

    // No file part at all: the required validation field.
    let reply = post_multipart(
        &server,
        "/api/backups/upload",
        "spec-backups-003-empty",
        &[("x", "y")],
        &[],
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, 400, "missing file: {}", reply.text());
    assert_eq!(
        reply.json()["data"]["file"],
        json!({"code": "validation_required", "message": "Cannot be blank."})
    );

    server.shutdown().await;
}
