// id: spec-platform-logs-003
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/logs.go#L66-L66
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/logs.go:66
// go: `GET /api/logs/{id}` fetches one row from the auxiliary database and
//     answers it as a plain log object (no collection wrapper). A miss is
//     PocketBase's generic `404` resource envelope; the endpoint is
//     superuser-only.
//
// Design intent: the dashboard's log detail drawer calls this route for the row
// the list returned. The scenario pins the serialized fields and the 404 for an
// id that no longer exists.

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::{LogSeed, seed_logs};

#[tokio::test]
async fn spec_platform_logs_003() {
    let corpus = Corpus::boot(|_| {}).await;

    seed_logs(
        &corpus.app,
        &[LogSeed::new(
            "ritem0000000001",
            "2026-01-02 03:04:05.678Z",
            8,
            "POST /api/collections/_superusers/auth-with-password",
            json!({
                "type": "request",
                "method": "POST",
                "status": 400,
                "error": "Failed to authenticate.",
            }),
        )],
    )
    .await;

    // Guest: the endpoint is superuser-only.
    let reply = crate::get(&corpus.app, "/api/logs/ritem0000000001").await;
    assert_eq!(reply.status, 401, "guest log item: {}", reply.text());

    // The existing row is returned as a plain log object.
    let reply = corpus.get("/api/logs/ritem0000000001").await;
    assert_eq!(reply.status, 200, "log item: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["id"], "ritem0000000001");
    assert_eq!(body["created"], "2026-01-02 03:04:05.678Z");
    assert_eq!(body["level"], 8);
    assert_eq!(
        body["message"],
        "POST /api/collections/_superusers/auth-with-password"
    );
    assert_eq!(body["data"]["status"], 400);
    assert_eq!(body["data"]["type"], "request");
    assert!(
        body.get("items").is_none() && body.get("page").is_none(),
        "the item route has no list envelope: {body}"
    );

    // Unknown id: PocketBase's generic resource 404.
    let reply = corpus.get("/api/logs/rdoesnotexist0").await;
    assert_eq!(reply.status, 404, "missing log: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "The requested resource wasn't found."
    );
}
