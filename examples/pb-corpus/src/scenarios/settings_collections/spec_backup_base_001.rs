// id: spec-backup-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/backup_create.go#L90-L90
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/backup_create.go:90
// go: `CreateBackup` triggers `OnBackupCreate` with the archive name and the
//     default `e.Exclude` list (backups, temp, notify, autocert cache,
//     lost+found) before zipping. The default `e.Next()` reads `e.Name` for the
//     stored key and `createZip` skips every excluded root entry, so an
//     extension can add its own directories to `e.Exclude` or rename the
//     archive.
//
// Design intent: a PITR-style extension keeps its write-ahead directories out
// of the archive. The scenario appends `custom_dir` to `e.Exclude`, creates the
// archive through the real `POST /api/backups`, and asserts the produced ZIP
// contains `data.db` while `custom_dir/` is absent — and that the default
// excludes still apply.
//
// Mapping note (verified against the core, not the oracle): Ferrobase's
// pre-create half exposes `e.exclude` and resolves it before zipping, but the
// archive key is the `create_backup(name)` argument, not `event.name` — Go's
// default `e.Next()` reads `e.Name`. The scenario therefore passes the key to
// the endpoint and pins that the pre-create hook's `event.name` write does not
// steer it; the exclusion half is 1:1.

use std::sync::Arc;

use serde_json::json;

use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_backup_base_001() {
    // (archive name the hook saw, the default excludes it was handed)
    let seen: Log<(String, Vec<String>)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_backup_create.bind(move |event| {
            let entry = (event.name.clone(), event.exclude.clone());
            // The extension's directories plus a name the default handler would
            // use in PocketBase.
            event.exclude_entry("custom_dir");
            event.name = "hook-name.zip".to_owned();
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("backup create log").push(entry);
                Ok(())
            })
        });
    })
    .await;

    // A directory the extension wants excluded.
    let custom_dir = corpus.app.data_dir().join("custom_dir");
    std::fs::create_dir_all(&custom_dir).expect("create custom_dir");
    std::fs::write(custom_dir.join("wal.log"), b"pitr").expect("write custom_dir file");

    let reply = corpus
        .post("/api/backups", json!({"name": "requested.zip"}))
        .await;
    assert_eq!(reply.status, 204, "create backup: {}", reply.text());

    let archive = corpus.app.data_dir().join("backups").join("requested.zip");
    assert!(
        archive.is_file(),
        "the archive is stored under the requested key (Ferrobase resolves the name in create_backup)"
    );
    assert!(
        !corpus
            .app
            .data_dir()
            .join("backups")
            .join("hook-name.zip")
            .exists(),
        "the pre-create event's `name` is advisory in Ferrobase; Go reads e.Name"
    );

    let bytes = std::fs::read(&archive).expect("read the produced archive");
    let names = String::from_utf8_lossy(&bytes);
    assert!(
        names.contains("data.db"),
        "the archive snapshots data.db: {names:.200}"
    );
    assert!(
        !names.contains("custom_dir/"),
        "a root entry appended to e.Exclude must not be archived"
    );
    assert!(
        !names.contains("backups/"),
        "PocketBase's default excludes still apply"
    );

    let seen = take(&seen);
    assert_eq!(seen.len(), 1, "one pre-create event per manual backup");
    assert_eq!(
        seen[0].0, "requested.zip",
        "the hook sees the key the API is about to store under"
    );
    for default in ferrobase_core::BackupEvent::default_create_excludes() {
        assert!(
            seen[0].1.contains(&default),
            "the event starts from the default excludes, missing {default}"
        );
    }
}
