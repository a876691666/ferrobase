// id: spec-platform-backups-004
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/backup.go#L65-L65
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/backup.go:65
// go: `GET /api/backups/{key}` deliberately does not accept the Authorization
//     header: the dashboard downloads through a short-lived **file token**
//     (`POST /api/files/token`) carried as `?token=...`, and the handler
//     additionally checks that the token belongs to a `_superusers` record and
//     that the request IP passes `settings.superuserIPs`. The archive streams
//     with `Content-Disposition: attachment; filename="<key>"`. Anything else
//     is PocketBase's `403 Insufficient permissions to access the resource.`.
//
// Design intent: backup archives contain the whole database, so the download
// credential is deliberately narrower than the API token. The scenario issues
// the real file token, downloads the zip, then proves every rejected credential
// form: no token, a non-superuser file token and a non-allowlisted IP.

use http::{HeaderMap, Method};
use serde_json::json;

use super::Corpus;
use super::spec_settings_support::auth_headers;

const PASSWORD: &str = "corpus-secret-123";

#[tokio::test]
async fn spec_platform_backups_004() {
    let corpus = Corpus::boot(|_| {}).await;

    // Create the archive the dashboard is about to download.
    let reply = corpus
        .post("/api/backups", json!({"name": "snap.zip"}))
        .await;
    assert_eq!(reply.status, 204, "create backup: {}", reply.text());

    // The superuser file token is the download credential.
    let reply = corpus
        .app
        .oneshot(
            Method::POST,
            "/api/files/token",
            None,
            auth_headers(corpus.token()),
        )
        .await;
    assert_eq!(reply.status, 200, "file token: {}", reply.text());
    let file_token = reply.json()["token"]
        .as_str()
        .expect("the token response carries a token")
        .to_owned();

    let reply = corpus
        .app
        .oneshot(
            Method::GET,
            &format!("/api/backups/snap.zip?token={file_token}"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "backup download: {}", reply.text());
    assert!(
        reply.body.starts_with(b"PK"),
        "the response body is the zip archive"
    );
    assert_eq!(reply.header("content-type"), Some("application/zip"));
    let disposition = reply
        .header("content-disposition")
        .expect("the download is an attachment");
    assert!(
        disposition.contains("attachment") && disposition.contains("snap.zip"),
        "Content-Disposition names the archive: {disposition}"
    );

    // No token: the Authorization header is not a download credential.
    let reply = corpus.get("/api/backups/snap.zip").await;
    assert_eq!(reply.status, 403, "header-only download: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "Insufficient permissions to access the resource."
    );

    // A file token owned by a regular auth record is not enough.
    let reply = crate::post_json(
        &corpus.app,
        "/api/collections/users/records",
        json!({
            "email": "backup-download@corpus.local",
            "password": PASSWORD,
            "passwordConfirm": PASSWORD,
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "user signup: {}", reply.text());
    let reply = crate::post_json(
        &corpus.app,
        "/api/collections/users/auth-with-password",
        json!({"identity": "backup-download@corpus.local", "password": PASSWORD}),
    )
    .await;
    assert_eq!(reply.status, 200, "user login: {}", reply.text());
    let user_token = reply.json()["token"]
        .as_str()
        .expect("the login response carries a token")
        .to_owned();
    let reply = corpus
        .app
        .oneshot(
            Method::POST,
            "/api/files/token",
            None,
            auth_headers(&user_token),
        )
        .await;
    assert_eq!(reply.status, 200, "user file token: {}", reply.text());
    let user_file_token = reply.json()["token"]
        .as_str()
        .expect("the token response carries a token")
        .to_owned();

    let reply = corpus
        .app
        .oneshot(
            Method::GET,
            &format!("/api/backups/snap.zip?token={user_file_token}"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(
        reply.status,
        403,
        "a non-superuser file token is rejected: {}",
        reply.text()
    );

    // A superuser file token from a non-allowlisted IP is rejected too. The
    // allowlist is persisted directly (the auth middleware would answer the
    // PATCH itself with 403 once the list excludes the loopback peer).
    let mut settings = corpus.app.app().settings().as_ref().clone();
    settings.superuser_ips = vec!["203.0.113.9".to_owned()];
    corpus
        .app
        .app()
        .save_settings(settings)
        .await
        .expect("persist the superuser IP allowlist");
    let reply = corpus
        .app
        .oneshot(
            Method::GET,
            &format!("/api/backups/snap.zip?token={file_token}"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(
        reply.status,
        403,
        "a valid token outside the IP allowlist is rejected: {}",
        reply.text()
    );
}
