// id: spec-platform-backups-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/backup_create.go#L12-L12
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/backup_create.go:12
// go: `POST /api/backups` optionally carries `{"name": "<^[a-z0-9_-]+\.zip$>"}`
//     (blank/omitted generates `pb_backup_<app>_<timestamp>.zip`) and zips the
//     data directory, excluding the backups folder and local temp files, with
//     live `VACUUM INTO` snapshots of `data.db`/`auxiliary.db`. Success is
//     `204`; a duplicate/invalid name is the validation envelope; a failed or
//     already-running backup is `400 Failed to create backup.`.
//
// Design intent: the "Create backup" button in the dashboard. The scenario
// pins the created file, the archive's two database entries, the duplicate and
// invalid-name validation envelopes, and the single-operation guard (a second
// create cannot start while another backup/restore holds the slot).

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::backup_dir;

#[tokio::test]
async fn spec_platform_backups_002() {
    let corpus = Corpus::boot(|_| {}).await;

    // An on-demand backup with an explicit, sanitized name.
    let reply = corpus
        .post("/api/backups", json!({"name": "snap.zip"}))
        .await;
    assert_eq!(reply.status, 204, "create backup: {}", reply.text());
    assert!(reply.body.is_empty(), "204 carries no body");
    let path = backup_dir(&corpus.app).join("snap.zip");
    assert!(path.is_file(), "the archive is stored in pb_data/backups");

    let bytes = std::fs::read(&path).expect("read the created archive");
    assert!(
        bytes
            .windows(b"data.db".len())
            .any(|window| window == b"data.db"),
        "the archive snapshots data.db"
    );
    assert!(
        bytes
            .windows(b"auxiliary.db".len())
            .any(|window| window == b"auxiliary.db"),
        "the archive snapshots auxiliary.db"
    );

    // It appears in the list under its submitted name.
    let reply = corpus.get("/api/backups").await;
    assert_eq!(reply.status, 200, "backups list: {}", reply.text());
    let keys: Vec<String> = reply
        .json()
        .as_array()
        .expect("backup array")
        .iter()
        .filter_map(|item| item["key"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(keys, vec!["snap.zip".to_owned()]);

    // The same name cannot be created twice.
    let reply = corpus
        .post("/api/backups", json!({"name": "snap.zip"}))
        .await;
    assert_eq!(reply.status, 400, "duplicate name: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["message"],
        "An error occurred while validating the submitted data."
    );
    assert_eq!(
        body["data"]["name"],
        json!({
            "code": "validation_backup_name_exists",
            "message": "The backup file name is invalid or already exists.",
        }),
        "{body}"
    );

    // A name outside `^[a-z0-9_-]+\.zip$` is a format validation error.
    let reply = corpus
        .post("/api/backups", json!({"name": "bad name!"}))
        .await;
    assert_eq!(reply.status, 400, "invalid name: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["name"],
        json!({"code": "validation_match_invalid", "message": "Must be in a valid format."}),
        "{body}"
    );

    // While another backup/restore operation holds the single slot, the create
    // endpoint answers its generic failure envelope (the restore endpoint uses
    // the explicit "Try again later" message instead).
    let guard = corpus
        .app
        .app()
        .backups()
        .begin_operation("in-flight.zip")
        .expect("reserve the backup slot");
    let reply = corpus
        .post("/api/backups", json!({"name": "busy.zip"}))
        .await;
    assert_eq!(reply.status, 400, "busy create: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], "Failed to create backup.", "{body}");
    assert_eq!(body["data"], json!({}), "{body}");
    drop(guard);
    assert!(
        corpus.app.app().backups().active_operation().is_none(),
        "the slot is released when the guard is dropped"
    );
}
