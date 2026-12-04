// id: rt-027
// source: seriousm4x/UpSnap
//         https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/middlewares.go#L12-L18
//         (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
// license: MIT, commit 14b9e031d5a97728820fd978dac2fd78fc457005
// pb_ref: backend/pb/middlewares.go:12-18 (`if e.Request.URL.Path ==
//         "/api/health" { return apis.SkipSuccessActivityLog().Func(e) }`).
//
// design intent (from the PocketBase source): the activity logger installs a
// per-request "skip success" flag; a route/middleware can flip it before the
// handler runs. A **successful** response is then not written to `_logs`, while
// a failure is still logged (PocketBase only consults the flag on success).
//
// Ferrobase mapping: the activity logger always installs a
// `SkipSuccessActivityLog` marker on the request; a global request middleware
// resolves it with `SkipSuccessActivityLog::from_request(event.request())` and
// calls `mark()`, exactly like `apis.SkipSuccessActivityLog().Func(e)`.
//
// deferred: none — the marker, the "success suppressed / failure kept" rule and
// the `_logs` row shape are all observable through the auxiliary database.

use std::time::Duration;

use ferrobase_api::SkipSuccessActivityLog;

use super::*;

async fn health_fail() -> Result<Response, ApiError> {
    Err(ApiError::internal("health probe failed"))
}

/// Counts the `_logs` request rows whose message is `GET <path>`.
async fn log_count(test: &RouteTest, path: &str) -> i64 {
    let message = format!("GET {path}");
    test.app()
        .aux_db()
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM `_logs` WHERE message = ?1",
                [message.as_str()],
                |row| row.get::<_, i64>(0),
            )
        })
        .await
        .expect("count request log rows")
}

#[tokio::test]
async fn rt_027_skip_success_activity_log_skips_only_successes() {
    let mut test = RouteTest::boot().await;
    test.start_with(|builder| {
        // Keep the log writer's cadence short so the assertions do not sleep
        // for the production 3s batch interval.
        builder.flush_interval(Duration::from_millis(20));
        builder.route_table().bind_func(|event| async move {
            // `apis.SkipSuccessActivityLog().Func(e)` is a no-op for every path
            // except the health check.
            if (event.path() == "/api/health" || event.path() == "/custom/health-fail")
                && let Some(marker) = SkipSuccessActivityLog::from_request(event.request())
            {
                marker.mark();
            }
            event.next().await
        });
        builder
            .route_table()
            .get("/custom/health-fail", health_fail);
    })
    .await;

    // A successful health check: skipped from `_logs`.
    let reply = test.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    // A marked request that fails: still logged.
    let reply = test.get("/custom/health-fail").await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);

    // An unmarked successful request: logged normally.
    let reply = test.get("/api/collections").await;
    assert!(
        reply.status == StatusCode::OK || reply.status == StatusCode::UNAUTHORIZED,
        "collections list: {}",
        reply.text()
    );

    // Wait for the batch writer to flush the two expected rows.
    let mut health_rows = 0;
    let mut failure_rows = 0;
    let mut collections_rows = 0;
    for _ in 0..100 {
        health_rows = log_count(&test, "/api/health").await;
        failure_rows = log_count(&test, "/custom/health-fail").await;
        collections_rows = log_count(&test, "/api/collections").await;
        if failure_rows == 1 && collections_rows == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(
        health_rows, 0,
        "a successful health check marked with SkipSuccessActivityLog must not be logged"
    );
    assert_eq!(
        failure_rows, 1,
        "a failure on a skipped route is still logged"
    );
    assert_eq!(
        collections_rows, 1,
        "an unmarked route keeps the default success logging"
    );

    // The failure row keeps PocketBase's `data.status` and level.
    let data: String = test
        .app()
        .aux_db()
        .with_conn(|conn| {
            conn.query_row(
                "SELECT data FROM `_logs` WHERE message = 'GET /custom/health-fail'",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("read the failure row data");
    let data: serde_json::Value = serde_json::from_str(&data).expect("log data is JSON");
    assert_eq!(data["status"], 500);

    test.shutdown().await;
}
