// id: js-003
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/plugins/jsvm/binds.go#L105-L127
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   func cronBinds(app core.App, loader *goja.Runtime, executors *vmsPool) {
//       cronAdd := func(jobId, cronExpr, handler string) {
//           pr := goja.MustCompile(defaultScriptPath, "{("+handler+").apply(undefined)}", true)
//
//           err := app.Cron().Add(jobId, cronExpr, func() {
//               err := executors.run(func(executor *goja.Runtime) error {
//                   _, err := executor.RunProgram(pr)
//                   return err
//               })
//
//               if err != nil {
//                   app.Logger().Error(
//                       "[cronAdd] failed to execute cron job",
//                       slog.String("jobId", jobId),
//                       slog.String("error", err.Error()),
//                   )
//               }
//           })
//           if err != nil {
//               panic("[cronAdd] failed to register cron job " + jobId + ": " + err.Error())
//           }
//       }
//       loader.Set("cronAdd", cronAdd)
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `cronAdd(id, expr, handlerString)` → `App::cron().add(id, expr,
// closure)` (`ferrobase_jobs::cron::Scheduler`). The JS handler string becomes a
// compiled closure; the Go binding's `panic` on a registration error becomes the
// returned `Err` — same failure, no process abort. The scheduler keeps
// PocketBase's semantics that matter here: the job is registered once and a
// firing runs the closure exactly once.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// Firings of the JS-sourced heartbeat job.
static TICKS: AtomicUsize = AtomicUsize::new(0);

#[tokio::test]
async fn js_003_cron_add_registers_and_runs_a_job() {
    let app = boot_with(|_hooks| {}).await;

    app.app()
        .cron()
        .add("js003_heartbeat", "*/5 * * * *", || async {
            TICKS.fetch_add(1, Ordering::SeqCst);
        })
        .expect("a valid expression registers the job");

    let job = app
        .app()
        .cron()
        .get("js003_heartbeat")
        .expect("the job is in the scheduler registry");
    assert_eq!(job.expression(), "*/5 * * * *");
    assert!(!job.is_internal(), "the extension job is a user job");

    // Firing it runs the closure that the JS handler string compiled into.
    app.app()
        .cron()
        .run_now("js003_heartbeat")
        .expect("registered job")
        .run()
        .await;
    assert_eq!(TICKS.load(Ordering::SeqCst), 1);

    // Go's `panic("[cronAdd] failed to register ...")` is a returned error.
    let error = app
        .app()
        .cron()
        .add("js003_bad", "not a cron", || async {})
        .expect_err("an invalid expression must not register");
    assert!(
        error.to_string().to_lowercase().contains("cron"),
        "the registration error names the cron expression: {error}"
    );
    assert!(
        app.app().cron().get("js003_bad").is_none(),
        "a rejected job never enters the registry"
    );
}
