// id: spec-platform-logs-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/logs.go#L44-L44
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/logs.go:44
// go: `GET /api/logs/stats` groups the auxiliary `_logs` rows by
//     `strftime('%Y-%m-%d %H:00:00', created)` and returns `[{date, total}]`,
//     applying the optional `filter` expression first. A filter parse failure
//     is a `400` with the explicit `Invalid filter format.` message.
//
// Design intent: the dashboard's activity chart is this endpoint. The scenario
// seeds three rows inside one hour (two info, one error) and pins the bucket
// shape and the filter, then checks the invalid-filter envelope.

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::{LogSeed, seed_logs};

#[tokio::test]
async fn spec_platform_logs_002() {
    let corpus = Corpus::boot(|_| {}).await;

    // Guest: the endpoint is superuser-only.
    let reply = crate::get(&corpus.app, "/api/logs/stats").await;
    assert_eq!(reply.status, 401, "guest stats: {}", reply.text());

    seed_logs(
        &corpus.app,
        &[
            LogSeed::new(
                "rstat0000000001",
                "2026-01-01 08:05:00.000Z",
                0,
                "GET /api/health",
                json!({"type": "request", "status": 200}),
            ),
            LogSeed::new(
                "rstat0000000002",
                "2026-01-01 08:15:00.000Z",
                0,
                "GET /api/collections",
                json!({"type": "request", "status": 200}),
            ),
            LogSeed::new(
                "rstat0000000003",
                "2026-01-01 08:45:00.000Z",
                8,
                "GET /api/nope",
                json!({"type": "request", "status": 404}),
            ),
        ],
    )
    .await;

    // Three rows in one hour collapse into a single bucket.
    let reply = corpus.get("/api/logs/stats").await;
    assert_eq!(reply.status, 200, "log stats: {}", reply.text());
    let body = reply.json();
    let buckets = body.as_array().expect("stats array");
    assert_eq!(buckets.len(), 1, "one hour bucket: {body}");
    assert_eq!(buckets[0]["date"], "2026-01-01 08:00:00.000Z");
    assert_eq!(buckets[0]["total"], 3);

    // The filter is applied before grouping.
    let reply = corpus.get("/api/logs/stats?filter=level%3E%3D8").await;
    assert_eq!(reply.status, 200, "filtered stats: {}", reply.text());
    let body = reply.json();
    let buckets = body.as_array().expect("stats array");
    assert_eq!(
        buckets.len(),
        1,
        "the error row stays in the 08:00 bucket: {body}"
    );
    assert_eq!(buckets[0]["date"], "2026-01-01 08:00:00.000Z");
    assert_eq!(buckets[0]["total"], 1, "only the error row matches: {body}");

    // An invalid filter keeps Go's explicit stats message.
    let reply = corpus.get("/api/logs/stats?filter=%28").await;
    assert_eq!(reply.status, 400, "invalid filter: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], "Invalid filter format.", "{body}");
    assert_eq!(body["status"], 400);
}
