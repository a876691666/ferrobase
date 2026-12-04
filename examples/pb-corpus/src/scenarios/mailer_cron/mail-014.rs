// id: mail-014
// source: pocketonehq/pocketone https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/api-tokens/tokens.go#L154-L160 (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go: at startup the extension calls
//     `app.Cron().MustAdd("__pbTokensCleanup__", "17 3 * * *", fn)`; the job
//     body calls `t.DeleteExpired()` and logs a warning on failure or the
//     deleted count on success.
//     Forward mapping: `Cron().MustAdd` -> `Scheduler::add`, `t.DeleteExpired()`
//     -> the app's built-in `__pbOTPCleanup__` job (Ferrobase exposes the
//     expired-session cleanup through PocketBase's own registered job, not a
//     standalone token store).
//
// The scenario seeds one expired and one fresh `_otps` session for the `users`
// collection, registers the nightly job at the source's exact expression and
// runs it once. The assertion is the deletion: the expired row is gone, the
// fresh row survives.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_testkit::TestApp;

use crate::boot;

/// The source's job id and expression.
const JOB_ID: &str = "__pbTokensCleanup__";
const EXPRESSION: &str = "17 3 * * *";

async fn seed_otp(app: &TestApp, sql: String) {
    app.app()
        .db()
        .with_write(move |connection| {
            connection.execute(&sql, [])?;
            Ok(())
        })
        .await
        .expect("seed the OTP session");
}

async fn otp_ids(app: &TestApp) -> Vec<String> {
    app.app()
        .db()
        .with_conn(|connection| {
            let mut statement = connection.prepare("SELECT `id` FROM `_otps` ORDER BY `id`")?;
            let rows = statement.query_map([], |row| row.get(0))?;
            rows.collect()
        })
        .await
        .expect("list the OTP sessions")
}

#[tokio::test]
async fn mail_014() {
    let app = boot().await;
    let users = app
        .app()
        .collection("users")
        .expect("the default users collection")
        .id
        .clone();

    seed_otp(
        &app,
        format!(
            "INSERT INTO `_otps` (`id`, `collectionRef`, `recordRef`, `password`, `sentTo`, `created`, `updated`)
             VALUES ('otp_expired', '{users}', 'rec_1', '', '', '2000-01-01 00:00:00.000Z', '2000-01-01 00:00:00.000Z')"
        ),
    )
    .await;
    seed_otp(
        &app,
        format!(
            "INSERT INTO `_otps` (`id`, `collectionRef`, `recordRef`, `password`, `sentTo`, `created`, `updated`)
             VALUES ('otp_fresh', '{users}', 'rec_2', '', '',
                     strftime('%Y-%m-%d %H:%M:%S.000Z', 'now'),
                     strftime('%Y-%m-%d %H:%M:%S.000Z', 'now'))"
        ),
    )
    .await;
    assert_eq!(otp_ids(&app).await, ["otp_expired", "otp_fresh"]);

    let runs = Arc::new(AtomicUsize::new(0));
    let cleanup_runs = Arc::clone(&runs);
    let job_app = app.app_arc();
    // `app.Cron().MustAdd("__pbTokensCleanup__", "17 3 * * *", fn)`.
    app.app()
        .cron()
        .add(JOB_ID, EXPRESSION, move || {
            let app = Arc::clone(&job_app);
            let cleanup_runs = Arc::clone(&cleanup_runs);
            async move {
                // `t.DeleteExpired()`: Ferrobase's built-in expired-session
                // cleanup job owns that body.
                if let Ok(job) = app.cron().require(ferrobase_core::OTP_CLEANUP_JOB) {
                    job.run().await;
                }
                cleanup_runs.fetch_add(1, Ordering::SeqCst);
            }
        })
        .expect("MustAdd(__pbTokensCleanup__)");

    assert_eq!(
        app.app()
            .cron()
            .get(JOB_ID)
            .expect("the cleanup job is registered")
            .expression(),
        EXPRESSION
    );

    // The nightly run deletes the expired session only.
    app.app()
        .cron()
        .run_now(JOB_ID)
        .expect("registered cleanup job")
        .run()
        .await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        otp_ids(&app).await,
        ["otp_fresh"],
        "only the expired OTP session was deleted"
    );
}
