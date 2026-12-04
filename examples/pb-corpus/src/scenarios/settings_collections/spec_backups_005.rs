// id: spec-platform-backups-005
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/backup.go#L99-L99
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/backup.go:99
// go: `DELETE /api/backups/{key}` deletes the archive and answers `204`. It
//     refuses (`400`) to delete the key stored as the active backup/restore
//     operation and `400`s an unknown key with the local blob driver's raw
//     `[key: ...] remove ...: no such file or directory` error. Superuser-only.
//
// Design intent: pruning old backups must never race a running backup or
// restore. The scenario deletes a seeded archive, then proves the two guards —
// the active-operation key and the already-deleted key — and the guest gate.

use http::{HeaderMap, Method};
use serde_json::json;

use super::Corpus;
use super::spec_settings_support::{ZIP_BYTES, write_backup};

#[tokio::test]
async fn spec_platform_backups_005() {
    let corpus = Corpus::boot(|_| {}).await;
    write_backup(&corpus.app, "keep.zip", ZIP_BYTES);
    write_backup(&corpus.app, "gone.zip", ZIP_BYTES);

    // Guest: the endpoint is superuser-only.
    let reply = corpus
        .app
        .oneshot(
            Method::DELETE,
            "/api/backups/gone.zip",
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 401, "guest delete: {}", reply.text());

    // Deleting an existing archive is a 204 and removes it from the list.
    let reply = corpus.delete("/api/backups/gone.zip").await;
    assert_eq!(reply.status, 204, "delete backup: {}", reply.text());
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
    assert_eq!(keys, vec!["keep.zip".to_owned()]);

    // Deleting it again surfaces the raw local blob error.
    let reply = corpus.delete("/api/backups/gone.zip").await;
    assert_eq!(reply.status, 400, "delete missing: {}", reply.text());
    let body = reply.json();
    let message = body["message"].as_str().expect("the error message");
    assert!(
        message.starts_with("Invalid or already deleted backup file. Raw error:"),
        "{body}"
    );
    assert!(message.contains("[key: gone.zip]"), "{body}");
    assert!(message.contains("no such file or directory"), "{body}");
    assert_eq!(body["data"], json!({}), "{body}");

    // The key held by the active backup/restore slot cannot be deleted.
    let guard = corpus
        .app
        .app()
        .backups()
        .begin_operation("keep.zip")
        .expect("reserve the backup slot");
    let reply = corpus.delete("/api/backups/keep.zip").await;
    assert_eq!(reply.status, 400, "delete active backup: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "The backup is currently being used and cannot be deleted."
    );
    drop(guard);

    // Once the slot is released the same delete succeeds.
    let reply = corpus.delete("/api/backups/keep.zip").await;
    assert_eq!(reply.status, 204, "delete after release: {}", reply.text());
    let reply = corpus.get("/api/backups").await;
    assert_eq!(reply.json(), json!([]));
}
