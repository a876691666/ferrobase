// id: mail-008
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go: `cronRun` reads the `{id}` path value, scans `e.App.Cron().Jobs()` for a
//     matching id, answers `404 "Missing or invalid cron job"` when none exists
//     and otherwise fires `foundJob.Run()` with `routine.FireAndForget` and
//     returns `204`. `GET /api/crons` returns the live registry.
//     Forward mapping: `Cron().Jobs()` -> `Scheduler::job_summaries` /
//     `require`, `Job.Run()` -> `run_now(...).run()`, and the built-in
//     `/api/crons` + `/api/crons/{id}` routes -> `ops_api::crons`/`cron_run`.
//
// The scenario logs in through the real
// `/api/collections/_superusers/auth-with-password` endpoint and then exercises
// the built-in routes with the JWT: the registry payload, the fire-and-forget
// execution, the missing-id 404 and the unauthenticated 401.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use http::Method;
use serde_json::json;
use tokio::sync::Notify;

use crate::boot;
use crate::scenarios::mailer_cron::{auth_headers, seed_superuser, superuser_token};

#[tokio::test]
async fn mail_008() {
    let app = boot().await;
    seed_superuser(&app).await;
    let token = superuser_token(&app).await;

    let runs = Arc::new(AtomicUsize::new(0));
    let fired = Arc::new(Notify::new());
    let counter = Arc::clone(&runs);
    let notified = Arc::clone(&fired);
    app.app()
        .cron()
        .add("nightly-report", "0 0 * * *", move || {
            let counter = Arc::clone(&counter);
            let notified = Arc::clone(&notified);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                notified.notify_one();
            }
        })
        .expect("register the report job");

    // `GET /api/crons` is superuser-only; without a token the request is
    // refused before the registry is serialized.
    let reply = app
        .oneshot(Method::GET, "/api/crons", None, Default::default())
        .await;
    assert_eq!(reply.status, 401);
    assert_eq!(
        reply.json()["message"],
        "The request requires valid record authorization token."
    );

    // The authenticated registry payload.
    let reply = app
        .oneshot(Method::GET, "/api/crons", None, auth_headers(&token))
        .await;
    assert_eq!(reply.status, 200, "crons payload: {}", reply.text());
    let jobs = reply.json();
    let jobs = jobs.as_array().expect("/api/crons returns an array");
    let report = jobs
        .iter()
        .find(|job| job["id"] == "nightly-report")
        .expect("the registered job is in the /api/crons payload");
    assert_eq!(report["expression"], "0 0 * * *");

    // `POST /api/crons/{id}` fires `Job.Run()` and returns 204 immediately.
    let reply = app
        .oneshot(
            Method::POST,
            "/api/crons/nightly-report",
            Some(json!({})),
            auth_headers(&token),
        )
        .await;
    assert_eq!(reply.status, 204, "cron run response: {}", reply.text());
    tokio::time::timeout(Duration::from_secs(5), fired.notified())
        .await
        .expect("the fire-and-forget job body ran");
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // An unknown id is the handler's 404 branch, while the guard passes.
    let reply = app
        .oneshot(
            Method::POST,
            "/api/crons/missing-job",
            Some(json!({})),
            auth_headers(&token),
        )
        .await;
    assert_eq!(reply.status, 404);
    assert_eq!(reply.json()["message"], "Missing or invalid cron job.");

    // The unauthenticated POST is refused before the lookup.
    let reply = app
        .oneshot(
            Method::POST,
            "/api/crons/nightly-report",
            Some(json!({})),
            Default::default(),
        )
        .await;
    assert_eq!(reply.status, 401);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "no run leaked through");
}
