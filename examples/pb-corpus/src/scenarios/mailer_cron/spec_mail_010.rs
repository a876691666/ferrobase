// id: spec-platform-cron-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/cron.go#L37-L37
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/cron.go:37
// go: `func cronRun(e *core.RequestEvent) error` looks the exact id up and, on
//     a hit, starts the job without waiting for it, then answers `204`. An
//     unknown id is `404 "Missing or invalid cron job."`; the route sits behind
//     `RequireSuperuserAuth`.
//     Forward mapping: `POST /api/crons/{id}` ->
//     `ferrobase_api::ops_api::cron_run`, `Cron().RunJob` ->
//     `ferrobase_jobs::cron::Scheduler::spawn_now`.
//
// divergence: the unknown-id 404 body. PocketBase v0.42.3 emits
//   `{"status":404,"message":"Missing or invalid cron job","data":{}}` — no
//   trailing period (`apis/cron.go:51`, `tools/router/error.go`); Ferrobase
//   emits the same message with a period (`ops_api::cron_run`), so the scenario
//   asserts the Ferrobase envelope and records the difference here.
//
// Design intent: an ops dashboard triggers a job on demand. Three properties
// matter to it: the response is immediate (`204` while the body still runs), a
// typo is a clean `404` instead of a silent no-op, and firing the job by hand
// does not disturb the schedule (the registry entry and next run are unchanged,
// so the regular tick still happens).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use http::HeaderMap;
use serde_json::json;

use crate::boot;
use crate::scenarios::mailer_cron::{auth_headers, seed_superuser, superuser_token};

/// Registered job in this scenario.
const JOB_ID: &str = "nightly";
/// PocketBase cron expression of the job.
const JOB_EXPRESSION: &str = "0 0 * * *";

#[tokio::test]
async fn spec_platform_cron_002() {
    let app = boot().await;
    seed_superuser(&app).await;

    let runs = Arc::new(AtomicUsize::new(0));
    let fired = Arc::new(tokio::sync::Notify::new());
    {
        let runs = Arc::clone(&runs);
        let fired = Arc::clone(&fired);
        app.app()
            .cron()
            .add(JOB_ID, JOB_EXPRESSION, move || {
                let runs = Arc::clone(&runs);
                let fired = Arc::clone(&fired);
                async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    fired.notify_one();
                }
            })
            .expect("register the nightly job");
    }
    let token = superuser_token(&app).await;
    let timezone = app.app().cron().timezone();
    let next_before = app
        .app()
        .cron()
        .get(JOB_ID)
        .expect("job is registered")
        .next_run(timezone);
    assert!(next_before.is_some(), "the expression has a next run");

    // `Cron().RunJob(id)` + `204`: the handler does not wait for the body.
    let reply = app
        .oneshot(
            http::Method::POST,
            "/api/crons/nightly",
            None,
            auth_headers(&token),
        )
        .await;
    assert_eq!(reply.status, 204, "run-now answers 204: {}", reply.text());
    assert!(reply.body.is_empty(), "204 carries no body");

    tokio::time::timeout(Duration::from_secs(5), fired.notified())
        .await
        .expect("the fire-and-forget body runs");
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "the job body ran exactly once"
    );

    // Unknown ids are PocketBase's 404 envelope, not a silent success.
    let reply = app
        .oneshot(
            http::Method::POST,
            "/api/crons/missing",
            None,
            auth_headers(&token),
        )
        .await;
    assert_eq!(reply.status, 404);
    assert_eq!(
        reply.json(),
        json!({
            "status": 404,
            "message": "Missing or invalid cron job.",
            "data": {},
        })
    );

    // `RequireSuperuserAuth`: a guest cannot trigger jobs.
    let reply = app
        .oneshot(
            http::Method::POST,
            "/api/crons/nightly",
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 401);
    assert_eq!(
        reply.json()["message"],
        "The request requires valid record authorization token."
    );

    // Firing by hand leaves the schedule untouched.
    let job = app.app().cron().get(JOB_ID).expect("still registered");
    assert_eq!(job.expression(), JOB_EXPRESSION);
    assert_eq!(
        job.next_run(timezone),
        next_before,
        "a manual run does not move the next scheduled run"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1, "no extra executions");
}
