// id: spec-platform-settings-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/settings.go#L24-L24
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/settings.go:24
// go: `GET /api/settings` requires a superuser and answers the full settings
//     snapshot. `Settings.MarshalJSON` removes the sensitive values: `smtp.password`
//     and the S3 `secret` of both `s3` and `backups.s3` never leave the server,
//     even when they are set. A guest request fails the superuser middleware
//     with PocketBase's `401` envelope.
//
// Design intent: an admin UI (or a deployment tool) reads this endpoint to show
// the current configuration; it must see every non-secret field with the
// defaults materialised on a fresh instance, and it must never be able to read
// a stored credential back. The scenario pins the whole visible shape plus the
// redaction, including after a `PATCH` that stores a password.

use serde_json::json;

use super::Corpus;

#[tokio::test]
async fn spec_platform_settings_001() {
    let corpus = Corpus::boot(|_| {}).await;

    // A guest never sees the settings snapshot.
    let reply = crate::get(&corpus.app, "/api/settings").await;
    assert_eq!(reply.status, 401, "guest settings GET: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "The request requires valid record authorization token."
    );

    // The superuser view has every section with the fresh-instance defaults.
    let reply = corpus.get("/api/settings").await;
    assert_eq!(reply.status, 200, "settings GET: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["meta"]["appName"], "Acme");
    assert_eq!(body["meta"]["appURL"], "http://localhost:8090");
    assert_eq!(body["smtp"]["host"], "smtp.example.com");
    assert_eq!(body["smtp"]["port"], 587);
    assert_eq!(body["smtp"]["enabled"], false);
    assert_eq!(body["s3"]["bucket"], "");
    assert_eq!(body["backups"]["cronMaxKeep"], 3);
    assert_eq!(body["backups"]["cron"], "");
    assert_eq!(body["rateLimits"]["enabled"], false);
    assert_eq!(
        body["rateLimits"]["rules"]
            .as_array()
            .expect("rate limit rules")
            .len(),
        4,
        "fresh settings carry PocketBase's four default rate limit rules: {body}"
    );

    // Secrets are absent, not empty strings.
    assert!(
        body["smtp"].get("password").is_none(),
        "the SMTP password is never serialized: {body}"
    );
    assert!(
        body["s3"].get("secret").is_none(),
        "the storage S3 secret is never serialized: {body}"
    );
    assert!(
        body["backups"]["s3"].get("secret").is_none(),
        "the backups S3 secret is never serialized: {body}"
    );

    // Storing a password through PATCH keeps it out of every response, while
    // the in-memory snapshot (what the mailer reads) carries the real value.
    let reply = corpus
        .patch(
            "/api/settings",
            json!({"smtp": {"password": "corpus-smtp-secret"}}),
        )
        .await;
    assert_eq!(reply.status, 200, "settings PATCH: {}", reply.text());
    let body = reply.json();
    assert!(
        body["smtp"].get("password").is_none(),
        "the PATCH response is redacted too: {body}"
    );
    assert_eq!(
        corpus.app.app().settings().smtp.password,
        "corpus-smtp-secret",
        "the stored snapshot keeps the password for the SMTP transport"
    );

    // A later read is still redacted.
    let body = corpus.get("/api/settings").await.json();
    assert!(body["smtp"].get("password").is_none(), "{body}");
    assert!(body["s3"].get("secret").is_none(), "{body}");
}
