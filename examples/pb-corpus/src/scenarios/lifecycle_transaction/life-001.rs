// id: life-001
// source: seriousm4x/UpSnap https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/pb.go#L273-L276 (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
// go:
//   app.OnTerminate().BindFunc(func(e *core.TerminateEvent) error {
//       cronjobs.StopAll(e.App)
//       return e.Next()
//   })
//
// Mapping: `OnTerminate` → `hooks.on_terminate.bind`. Ferrobase's lifecycle
// hooks are synchronous `Hook`s: handlers run in priority/registration order
// and there is no `e.Next()` chain, so the body runs exactly where the Go
// handler's pre-`Next` code runs. The app is reached through the event's weak
// handle (`TerminateEvent::app`), which the serve/terminate path always sets.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::boot_with;

#[tokio::test]
async fn life_001() {
    let stopped = Arc::new(AtomicBool::new(false));
    let handler_stopped = Arc::clone(&stopped);
    let app = boot_with(move |hooks| {
        hooks.on_terminate.bind(move |event| {
            if let Some(app) = event.app.as_ref().and_then(|handle| handle.upgrade()) {
                app.cron().remove_all();
            }
            handler_stopped.store(true, Ordering::SeqCst);
            Ok(())
        });
    })
    .await;

    // Bootstrap registers PocketBase's own jobs (DB optimize, OTP/MFA/logs
    // cleanup); the extension adds one more on top of them.
    let baseline = app.app().cron().total();
    app.app()
        .cron()
        .add("upsnap_ping", "*/5 * * * *", || async {})
        .expect("register the extension cron job");
    assert!(
        app.app().cron().get("upsnap_ping").is_some(),
        "the extension cron job exists before the app terminates"
    );
    assert_eq!(
        app.app().cron().total(),
        baseline + 1,
        "the new job joined the host's cron registry"
    );

    // `App::terminate` is the serve path's shutdown, so the event carries the
    // live app handle (the testkit installs it right after bootstrap).
    app.app().terminate().await;

    assert!(stopped.load(Ordering::SeqCst), "OnTerminate must run");
    assert_eq!(
        app.app().cron().total(),
        0,
        "cronjobs.StopAll must leave no cron job behind"
    );
    app.events().assert_order(&["on_bootstrap", "on_terminate"]);

    // Terminate is exactly-once, like PocketBase's `App.Terminate`.
    app.app().terminate().await;
    app.events().assert_order(&["on_bootstrap", "on_terminate"]);
}
