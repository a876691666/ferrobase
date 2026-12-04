// id: spec-platform-settings-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/settings.go#L41-L41
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/settings.go:41
// go: `PATCH /api/settings` binds the body onto a clone of the current
//     snapshot (only the submitted keys change), runs `Settings.Validate`,
//     persists it in one transaction and answers the full redacted snapshot
//     with `200`. A validation failure is `400` with PocketBase's save envelope
//     and the nested `validation.Errors` tree in `data`.
//
// Design intent: the admin UI PATCHes one section at a time (rename the app,
// flip SMTP, change the backup schedule) and expects every other section to
// survive untouched. The scenario pins the merge semantics, the nested
// validation envelope for two different sections and the persistence: a failed
// PATCH changes neither the in-memory snapshot nor the `_params` row.

use ferrobase_core::Settings;
use serde_json::json;

use super::Corpus;

#[tokio::test]
async fn spec_platform_settings_002() {
    let corpus = Corpus::boot(|_| {}).await;
    let app = corpus.app.app();

    // PATCH merges: only `meta.appName` changes, the rest keeps its default.
    let reply = corpus
        .patch("/api/settings", json!({"meta": {"appName": "Corpus"}}))
        .await;
    assert_eq!(reply.status, 200, "settings PATCH: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["meta"]["appName"], "Corpus");
    assert_eq!(
        body["meta"]["appURL"], "http://localhost:8090",
        "the nested merge leaves `meta.appURL` untouched: {body}"
    );
    assert_eq!(body["meta"]["senderName"], "Support");
    assert_eq!(body["smtp"]["port"], 587, "other sections are untouched");

    // A nested validation error is reported under `data.smtp.port`.
    let reply = corpus
        .patch("/api/settings", json!({"smtp": {"port": -1}}))
        .await;
    assert_eq!(reply.status, 400, "invalid port: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["message"], "An error occurred while saving the new settings.",
        "{body}"
    );
    assert_eq!(
        body["data"]["smtp"]["port"],
        json!({
            "code": "validation_min_greater_equal_than_required",
            "message": "Must be no less than 0.",
            "params": {"threshold": 0},
        }),
        "{body}"
    );

    // A bad cron expression keeps PocketBase's `validation_invalid_cron` code.
    let reply = corpus
        .patch("/api/settings", json!({"backups": {"cron": "bad"}}))
        .await;
    assert_eq!(reply.status, 400, "invalid cron: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["backups"]["cron"]["code"], "validation_invalid_cron",
        "{body}"
    );
    assert_eq!(
        body["data"]["backups"]["cron"]["message"],
        "Invalid cron expression - must be a valid macro or to have exactly 5 space separated segments."
    );

    // The failed PATCHes changed neither the snapshot nor the stored row.
    assert_eq!(app.settings().meta.app_name, "Corpus");
    assert_eq!(app.settings().smtp.port, 587);
    assert_eq!(app.settings().backups.cron, "");
    let stored = Settings::load(app.db(), &app.config().settings_encryption())
        .await
        .expect("load settings")
        .expect("the settings row exists");
    assert_eq!(
        stored.meta.app_name, "Corpus",
        "the accepted PATCH persisted"
    );
    assert_eq!(stored.smtp.port, 587);
    assert_eq!(stored.backups.cron, "");

    // A valid schedule persists and registers the automatic-backup job.
    let reply = corpus
        .patch(
            "/api/settings",
            json!({"backups": {"cron": "*/5 * * * *", "cronMaxKeep": 2}}),
        )
        .await;
    assert_eq!(reply.status, 200, "valid cron: {}", reply.text());
    assert_eq!(reply.json()["backups"]["cron"], "*/5 * * * *");
    assert_eq!(app.settings().backups.cron_max_keep, 2);
    let job = app
        .cron()
        .get("__pbAutoBackup__")
        .expect("the cron job is registered");
    assert_eq!(job.expression(), "*/5 * * * *");

    // The persisted row survives a fresh load (`Settings::load` is what
    // bootstrap uses), so a restart sees the same snapshot.
    let stored = Settings::load(app.db(), &app.config().settings_encryption())
        .await
        .expect("reload settings")
        .expect("the settings row exists");
    assert_eq!(stored.backups.cron, "*/5 * * * *");
    assert_eq!(stored.backups.cron_max_keep, 2);
    assert_eq!(stored.meta.app_name, "Corpus");
}
