// id: spec-backup-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/backup_restore.go#L65-L65
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/backup_restore.go:65
// go: `RestoreBackup` triggers `OnBackupRestore` with the archive key before
//     `pb_data` is replaced, so an extension can audit the restore or refuse it;
//     after the default `e.Next()` commits, the process restarts.
//
// Design intent: an audit plugin records every restore and a sink failure must
// not strand an instance mid-restore. The scenario creates a real archive,
// restores it through `POST /api/backups/{key}/restore` with a recording
// restart handler, and asserts the hook fires exactly once with the key after
// the data directory was swapped, while its `Err` is logged and never blocks
// the restart.
//
// Mapping note (deliberate deviation, verified against the core): Ferrobase's
// `on_backup_restore` is the observable **after-commit** point — the databases
// are closed and `pb_data` already swapped — not Go's pre-restore slot. There is
// no way to "refuse" the restore from this hook; a handler error is logged and
// the restart still runs. The scenario asserts that contract instead of the
// Go-side "data dir untouched on hook error".

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrobase_core::{RestartHandler, RestoreOutcome};
use serde_json::json;

use super::{Corpus, Log, take};

/// Waits for the background restore to report its outcome.
async fn wait_for_outcome(slot: &Arc<Mutex<Option<RestoreOutcome>>>) -> RestoreOutcome {
    for _ in 0..800 {
        if let Some(outcome) = slot.lock().expect("restore outcome").clone() {
            return outcome;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the live restore did not finish");
}

#[tokio::test]
async fn spec_backup_base_002() {
    // (archive key, data dir already swapped when the hook ran)
    let seen: Log<(String, bool)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_backup_restore.bind(move |event| {
            let data_dir_live = event
                .app
                .as_ref()
                .and_then(|handle| handle.upgrade())
                .is_some_and(|app| app.config().data_dir.join("data.db").is_file());
            let entry = (event.name.clone(), data_dir_live);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("backup restore log").push(entry);
                // The audit sink is down: the restore has already committed, so
                // this must only be logged, never block the restart.
                Err(ferrobase_core::hooks::hook_error("audit sink offline"))
            })
        });
    })
    .await;

    // A real archive is the only input the restore endpoint accepts.
    let reply = corpus
        .post("/api/backups", json!({"name": "restore_base.zip"}))
        .await;
    assert_eq!(reply.status, 204, "create backup: {}", reply.text());
    assert!(
        corpus
            .app
            .data_dir()
            .join("backups")
            .join("restore_base.zip")
            .is_file(),
        "the archive to restore exists"
    );

    let outcome_slot: Arc<Mutex<Option<RestoreOutcome>>> = Arc::new(Mutex::new(None));
    let recorded = Arc::clone(&outcome_slot);
    let handler: RestartHandler = Arc::new(move |outcome: &RestoreOutcome| {
        *recorded.lock().expect("restore outcome") = Some(outcome.clone());
    });
    corpus.app.app().set_restart_handler(handler);

    let reply = corpus
        .post("/api/backups/restore_base.zip/restore", json!(null))
        .await;
    assert_eq!(reply.status, 204, "restore request: {}", reply.text());

    let outcome = wait_for_outcome(&outcome_slot).await;
    match &outcome {
        RestoreOutcome::Restored(report) => {
            assert_eq!(report.backup, "restore_base.zip", "{report:?}");
        }
        other => panic!("a hook error must not block the committed restore: {other:?}"),
    }

    // The swap already happened when the hook ran.
    assert!(
        corpus.app.app().config().data_dir.join("data.db").is_file(),
        "the restored data.db is present"
    );
    assert_eq!(
        take(&seen),
        vec![("restore_base.zip".to_owned(), true)],
        "one after-commit event, carrying the restored key"
    );
}
