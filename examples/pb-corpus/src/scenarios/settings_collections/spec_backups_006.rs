// id: spec-platform-backups-006
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/backup.go#L124-L124
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/backup.go:124
// go: `POST /api/backups/{key}/restore` validates the key, reserves the
//     single backup/restore slot and answers `204` while the restore runs
//     asynchronously; the app then restarts from the archive. A second
//     concurrent restore (or any operation holding the slot) is `400 Try again
//     later - another backup/restore process has already been started.` and an
//     unknown key is `400 Missing or invalid backup file.`. Superuser-only.
//
// Design intent: restore is the one destructive operation the dashboard offers.
// The scenario pins the reservation guard, the missing-key error and a real
// restore: the archive created a moment earlier replaces `pb_data` on disk (a
// marker written after the backup is gone, `data.db` is back) while the test
// process survives through the restart-handler seam.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrobase_core::{RestartHandler, RestoreOutcome};
use serde_json::json;

use super::Corpus;

type RecordedOutcome = Arc<Mutex<Option<RestoreOutcome>>>;

#[tokio::test]
async fn spec_platform_backups_006() {
    let corpus = Corpus::boot(|_| {}).await;

    // Create the archive that will be restored.
    let reply = corpus
        .post("/api/backups", json!({"name": "restore_me.zip"}))
        .await;
    assert_eq!(reply.status, 204, "create backup: {}", reply.text());

    // Anything written after the backup is not part of the archive.
    let marker = corpus.app.data_dir().join("post_backup_marker.txt");
    std::fs::write(&marker, b"written after the backup").expect("write the post-backup marker");

    // Another operation holding the slot makes the restore answer `400` before
    // it even looks at the key.
    let guard = corpus
        .app
        .app()
        .backups()
        .begin_operation("in-flight.zip")
        .expect("reserve the backup slot");
    let reply = corpus
        .post("/api/backups/in-flight.zip/restore", json!({}))
        .await;
    assert_eq!(reply.status, 400, "busy restore: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["message"],
        "Try again later - another backup/restore process has already been started.",
        "{body}"
    );
    drop(guard);

    // An unknown key is the explicit missing-backup error.
    let reply = corpus
        .post("/api/backups/nope.zip/restore", json!({}))
        .await;
    assert_eq!(reply.status, 400, "missing backup: {}", reply.text());
    assert_eq!(reply.json()["message"], "Missing or invalid backup file.");

    // Replace the process restart with a recorder so the test survives.
    let outcome: RecordedOutcome = Arc::new(Mutex::new(None));
    let recorded = Arc::clone(&outcome);
    let handler: RestartHandler = Arc::new(move |value: &RestoreOutcome| {
        *recorded.lock().expect("restore outcome log") = Some(value.clone());
    });
    corpus.app.app().set_restart_handler(handler);

    // The restore is accepted immediately; the destructive part runs later.
    let reply = corpus
        .post("/api/backups/restore_me.zip/restore", json!({}))
        .await;
    assert_eq!(reply.status, 204, "restore: {}", reply.text());
    assert!(reply.body.is_empty(), "204 carries no body");

    let mut restored = None;
    for _ in 0..800 {
        if let Some(value) = outcome.lock().expect("restore outcome log").clone() {
            restored = Some(value);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let restored = restored.expect("the background restore finished");
    match restored {
        RestoreOutcome::Restored(report) => {
            assert_eq!(report.backup, "restore_me.zip");
            assert!(
                report.files_restored >= 1,
                "the archive restored at least data.db: {report:?}"
            );
        }
        RestoreOutcome::Failed { backup, error } => {
            panic!("restore of {backup} failed: {error}");
        }
    }

    // The data directory now matches the archived backup: the database is
    // back and the post-backup marker is gone.
    let data_dir = corpus.app.data_dir();
    assert!(
        data_dir.join("data.db").is_file(),
        "the restored data.db is present"
    );
    assert!(
        !marker.exists(),
        "a file written after the backup is replaced by the archive content"
    );
    assert!(
        data_dir.join("backups").join("restore_me.zip").is_file(),
        "the backups directory itself is excluded from the restore"
    );
}
