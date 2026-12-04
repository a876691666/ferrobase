// id: spec-platform-cron-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/cron.go#L21-L21
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/cron.go:21
// go: `func cronsList(e *core.RequestEvent) error` answers the live registry:
//     `[{id, expression}]` for every job, user jobs first sorted by id and the
//     internal `__pb*` jobs last (registration order), behind
//     `apis.RequireSuperuserAuth()`.
//     Forward mapping: `GET /api/crons` -> `ferrobase_api::ops_api::crons`,
//     `Cron().Jobs()` -> `ferrobase_jobs::cron::Scheduler::job_summaries`,
//     `RequireSuperuserAuth` -> the route's `require_superuser` guard.
//
// Design intent: a deployment dashboard reads `/api/crons` to show what is
// scheduled; the endpoint is dynamic (it reflects the live registry, including
// jobs the extension registered at bootstrap) and is not reachable by a guest.
// Ordering note: the manifest scenario names `__pbOTPCleanup__` as the last
// entry, but in PocketBase v0.42.3 the last internal job is
// `__pbLogsCleanup__` — `initLogger` registers it during bootstrap, after
// `registerBaseHooks` has added DBOptimize, MFACleanup and OTPCleanup
// (`core/base.go:1475`, `core/otp_model.go:124`, `core/mfa_model.go:126`,
// `core/base.go:1681`). Ferrobase registers the same four in the same order, so
// the scenario pins the whole list instead of the manifest's incidental
// "OTP last" claim.

use serde_json::json;

use crate::scenarios::mailer_cron::{get_authorized, seed_superuser, superuser_token};
use crate::{boot, get};

/// Registered user job in this scenario.
const USER_JOB: &str = "nightly";
/// PocketBase cron expression of the user job.
const USER_JOB_EXPRESSION: &str = "0 0 * * *";
/// Internal OTP cleanup job (`core/cron.go`).
const OTP_CLEANUP_JOB: &str = "__pbOTPCleanup__";

#[tokio::test]
async fn spec_platform_cron_001() {
    let app = boot().await;
    seed_superuser(&app).await;

    // The extension's own job, registered at runtime like `Cron().Add(...)`.
    app.app()
        .cron()
        .add(USER_JOB, USER_JOB_EXPRESSION, || async {})
        .expect("register the nightly job");
    let token = superuser_token(&app).await;

    let reply = get_authorized(&app, "/api/crons", &token).await;
    assert_eq!(reply.status, 200, "superuser cron list: {}", reply.text());
    let jobs = reply.json();
    let jobs = jobs.as_array().expect("the list is a JSON array");

    assert_eq!(
        jobs,
        &[
            json!({ "id": USER_JOB, "expression": USER_JOB_EXPRESSION }),
            json!({ "id": "__pbDBOptimize__", "expression": "0 0 * * *" }),
            json!({ "id": "__pbMFACleanup__", "expression": "0 * * * *" }),
            json!({ "id": OTP_CLEANUP_JOB, "expression": "0 * * * *" }),
            json!({ "id": "__pbLogsCleanup__", "expression": "0 */6 * * *" }),
        ],
        "user jobs first (sorted by id), then the internal __pb* jobs in \
         registration order (PocketBase v0.42.3: DB, MFA, OTP, logs)"
    );
    let ids: Vec<&str> = jobs
        .iter()
        .map(|job| job["id"].as_str().expect("every entry has a string id"))
        .collect();
    assert!(
        ids.iter().filter(|id| **id == USER_JOB).count() == 1,
        "the live registry carries the user job exactly once: {ids:?}"
    );

    // `RequireSuperuserAuth`: a guest never reaches the handler.
    let guest = get(&app, "/api/crons").await;
    assert_eq!(guest.status, 401);
    assert_eq!(
        guest.json()["message"],
        "The request requires valid record authorization token.",
        "PocketBase's superuser-auth envelope"
    );
}
