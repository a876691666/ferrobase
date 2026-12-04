// id: spec-platform-logs-004
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/logs.go#L80-L80
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/logs.go:80
// go: `DELETE /api/logs` deletes every row directly on the auxiliary database
//     (no model hooks), then attempts a `VACUUM` (a failure is only logged) and
//     answers `204`; a guest gets PocketBase's `401` envelope. Afterwards the
//     list is empty and the stats array has no buckets.
//
// Design intent: the "clear logs" action in the dashboard. The scenario seeds
// rows, truncates through the route and verifies both read paths are empty,
// plus the superuser gate.

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::{LogSeed, seed_logs};

#[tokio::test]
async fn spec_platform_logs_004() {
    let corpus = Corpus::boot(|_| {}).await;

    seed_logs(
        &corpus.app,
        &[
            LogSeed::new(
                "rtrunc000000001",
                "2026-02-03 10:00:00.000Z",
                0,
                "GET /api/health",
                json!({"type": "request", "status": 200}),
            ),
            LogSeed::new(
                "rtrunc000000002",
                "2026-02-03 10:01:00.000Z",
                8,
                "GET /api/nope",
                json!({"type": "request", "status": 404}),
            ),
        ],
    )
    .await;

    let reply = corpus.get("/api/logs?perPage=100").await;
    assert_eq!(reply.status, 200, "logs before truncate: {}", reply.text());
    assert_eq!(
        reply.json()["totalItems"],
        2,
        "both seeded rows are visible"
    );

    // Guest: the endpoint is superuser-only.
    let reply = crate::get(&corpus.app, "/api/logs").await;
    assert_eq!(reply.status, 401, "guest logs GET: {}", reply.text());
    assert_eq!(crate::get(&corpus.app, "/api/logs").await.status, 401);

    // Truncate through the route: 204 with no body.
    let reply = corpus.delete("/api/logs").await;
    assert_eq!(reply.status, 204, "truncate logs: {}", reply.text());
    assert!(reply.body.is_empty(), "204 carries no body");

    // Both read paths see an empty table afterwards.
    let reply = corpus.get("/api/logs?perPage=100").await;
    assert_eq!(reply.status, 200, "logs after truncate: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["items"], json!([]), "no rows survive: {body}");
    assert_eq!(body["totalItems"], 0);
    assert_eq!(body["totalPages"], 0);

    let reply = corpus.get("/api/logs/stats").await;
    assert_eq!(reply.status, 200, "stats after truncate: {}", reply.text());
    assert_eq!(reply.json(), json!([]), "no hour buckets survive");
}
