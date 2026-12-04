// id: spec-platform-settings-009
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/settings_model.go#L476-L476
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/settings_model.go:476
// go: `settings.backups.cron` is validated (`BackupsConfig.Validate`), and a
//     non-empty expression registers the internal `__pbAutoBackup__` cron job
//     (`registerAutobackupHooks`); clearing it removes the job again. Each run
//     creates an `@auto_pb_backup_<snake_app>_<UTC yyyymmddHHMMSS>.zip` and
//     applies `cronMaxKeep` (`0` = unlimited) to the automatic backups newest
//     first.
//
// Design intent: automatic backups are configured from the same settings PATCH
// as everything else and must be visible in the cron dashboard. The scenario
// pins the job registration and a full run: a new archive appears and the
// retention policy prunes the oldest seeded automatic backup.

use std::time::Duration;

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::{ZIP_BYTES, write_backup};

#[tokio::test]
async fn spec_platform_settings_009() {
    let corpus = Corpus::boot(|_| {}).await;

    // A fresh instance has no automatic-backup job.
    let reply = corpus.get("/api/crons").await;
    assert_eq!(reply.status, 200, "crons list: {}", reply.text());
    assert!(
        !reply
            .json()
            .as_array()
            .expect("cron array")
            .iter()
            .any(|job| job["id"] == "__pbAutoBackup__"),
        "the job is conditional on settings.backups.cron"
    );

    // Turning the schedule on registers the job with the submitted expression.
    let reply = corpus
        .patch(
            "/api/settings",
            json!({"backups": {"cron": "*/5 * * * *", "cronMaxKeep": 2}}),
        )
        .await;
    assert_eq!(reply.status, 200, "backups PATCH: {}", reply.text());
    assert_eq!(reply.json()["backups"]["cron"], "*/5 * * * *");
    let reply = corpus.get("/api/crons").await;
    assert_eq!(reply.status, 200, "crons list: {}", reply.text());
    let job = reply
        .json()
        .as_array()
        .expect("cron array")
        .iter()
        .find(|job| job["id"] == "__pbAutoBackup__")
        .cloned()
        .expect("the automatic-backup job is listed");
    assert_eq!(job["expression"], "*/5 * * * *");

    // Two older automatic backups are already in the local backups folder.
    let older = "@auto_pb_backup_acme_20260101000001.zip";
    let newer = "@auto_pb_backup_acme_20260101000002.zip";
    write_backup(&corpus.app, older, ZIP_BYTES);
    write_backup(&corpus.app, newer, ZIP_BYTES);

    // Firing the job creates one new archive and prunes down to cronMaxKeep.
    let reply = corpus.post("/api/crons/__pbAutoBackup__", json!({})).await;
    assert_eq!(reply.status, 204, "cron run: {}", reply.text());

    let mut keys = Vec::new();
    for _ in 0..400 {
        let reply = corpus.get("/api/backups").await;
        assert_eq!(reply.status, 200, "backups list: {}", reply.text());
        keys = reply
            .json()
            .as_array()
            .expect("backup array")
            .iter()
            .filter_map(|item| item["key"].as_str().map(str::to_owned))
            .collect();
        if keys.len() == 2
            && !keys.iter().any(|key| key == older)
            && keys.iter().any(|key| key == newer)
            && keys
                .iter()
                .any(|key| key.starts_with("@auto_pb_backup_acme_") && key != newer)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(keys.len(), 2, "remaining backups: {keys:?}");
    assert!(
        !keys.iter().any(|key| key == older),
        "the oldest automatic backup was pruned: {keys:?}"
    );
    assert!(
        keys.iter().any(|key| key == newer),
        "the newer seeded backup survives (newest first): {keys:?}"
    );
    assert!(
        keys.iter()
            .any(|key| key.starts_with("@auto_pb_backup_acme_") && key != newer),
        "the cron created a new automatic backup: {keys:?}"
    );
}
