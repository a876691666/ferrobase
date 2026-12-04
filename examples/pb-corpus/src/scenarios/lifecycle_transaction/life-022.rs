// id: life-022
// source: pocketonehq/pocketone https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/llm-search/search.go#L73-L84 (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go:
//   app.OnServe().BindFunc(func(e *core.ServeEvent) error {
//       s.loadFollowers()
//       s.kickWorker()  // resume what was queued before a restart
//       s.resumeReads() // and sources a restart cut off mid-read
//       // URL and repository sources with an interval, read when they're due
//       app.Cron().MustAdd("__pocketoneLlmSearchRefresh__", "*/5 * * * *", func() { s.refreshDue() })
//       return e.Next()
//   })
//   app.OnTerminate().BindFunc(func(e *core.TerminateEvent) error {
//       s.stopWorker()
//       return e.Next()
//   })
//
// Mapping: `OnServe` → `ServerBuilder::on_serve` (kick the worker + register the
// refresh cron on the running app); `Cron().MustAdd` → `Scheduler::add`;
// `OnTerminate` → `hooks.on_terminate.bind` (stop the worker and remove the
// job). The serve event carries the live app handle, and the terminate event
// does too on the serve teardown path.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::start_server;
use crate::boot_with;

const REFRESH_JOB: &str = "__pocketoneLlmSearchRefresh__";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn life_022() {
    let running = Arc::new(AtomicBool::new(false));
    let terminate_running = Arc::clone(&running);
    let app = boot_with(move |hooks| {
        hooks.on_terminate.bind(move |event| {
            if let Some(app) = event.app.as_ref().and_then(|handle| handle.upgrade()) {
                app.cron().remove(REFRESH_JOB);
            }
            terminate_running.store(false, Ordering::SeqCst);
            Ok(())
        });
    })
    .await;

    let serve_running = Arc::clone(&running);
    let log = app.events().clone();
    let server = start_server(app.app_arc(), move |builder| {
        builder.on_serve(move |event| {
            let app = event.app().expect("ServeEvent carries the running app");
            // kickWorker(): resume the worker before the server accepts.
            serve_running.store(true, Ordering::SeqCst);
            app.cron()
                .add(REFRESH_JOB, "*/5 * * * *", || async {})
                .expect("register the refresh cron");
            log.push("on_serve:worker");
            Ok(())
        });
    })
    .await;

    assert!(
        running.load(Ordering::SeqCst),
        "the worker resumes when the app serves"
    );
    assert!(
        app.app().cron().get(REFRESH_JOB).is_some(),
        "OnServe must register the refresh job"
    );
    app.events()
        .assert_order(&["on_bootstrap", "on_serve:worker"]);

    server.shutdown().await;
    assert!(
        !running.load(Ordering::SeqCst),
        "OnTerminate must stop the worker"
    );
    assert!(
        app.app().cron().get(REFRESH_JOB).is_none(),
        "OnTerminate must remove the refresh job"
    );
    app.events().assert_contains("on_terminate");
}
