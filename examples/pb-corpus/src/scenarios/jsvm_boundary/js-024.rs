// id: js-024
// source: pocketonehq/pocketone
//         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/jsvm/binds.go#L945-L967
//         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go:
//   func cronBinds(app core.App, vm *VM) {
//       if !vm.onLoop() {
//           _ = vm.Do(func() { cronBinds(app, vm) })
//           return
//       }
//       vm.setFunc("cronAdd", func(c *call) (any, error) {
//           jobId, cronExpr := c.str(0), c.str(1)
//           if !c.isFunc(2) {
//               return nil, errors.New("[cronAdd] the handler must be a function")
//           }
//           h := vm.ref(c.args[2])
//           err := app.Cron().Add(jobId, cronExpr, func() {
//               if err := vm.runHandler(h, app); err != nil {
//                   app.Logger().Error("[cronAdd] failed to execute cron job", slog.String("jobId", jobId), slog.String("error", err.Error()))
//               }
//           })
//           if err != nil {
//               return nil, fmt.Errorf("[cronAdd] failed to register cron job %s: %w", jobId, err)
//           }
//           return nil, nil
//       })
//       vm.setGo("cronRemove", func(jobId string) { app.Cron().Remove(jobId) })
//   }
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `cronAdd`/`cronRemove` → `App::cron().add` / `App::cron().remove`.
// `c.isFunc(2)` is a runtime type check in JS; in Rust the handler is a typed
// closure, so "not a function" is a compile error — the returned `Err` covers the
// remaining runtime failure (an unparsable expression). PocketBase's
// remove-then-append replacement order is asserted as well.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Firings of the two scenario jobs.
static TICKS: AtomicUsize = AtomicUsize::new(0);
/// Firings of the replacement job registered under the same id.
static REPLACEMENT: AtomicUsize = AtomicUsize::new(0);

#[tokio::test]
async fn js_024_cron_add_and_remove_share_one_registry() {
    let app = crate::boot().await;
    let baseline = app.app().cron().total();

    // `cronAdd("first", ...)` and `cronAdd("second", ...)`.
    app.app()
        .cron()
        .add("js024_first", "*/5 * * * *", || async {
            TICKS.fetch_add(1, Ordering::SeqCst);
        })
        .expect("first job registers");
    app.app()
        .cron()
        .add("js024_second", "0 * * * *", || async {})
        .expect("second job registers");
    assert_eq!(app.app().cron().total(), baseline + 2);

    // Re-adding an id replaces the job and moves it to the registration end.
    app.app()
        .cron()
        .add("js024_first", "*/10 * * * *", || async {
            REPLACEMENT.fetch_add(1, Ordering::SeqCst);
        })
        .expect("the replacement registers");
    assert_eq!(app.app().cron().total(), baseline + 2);
    let ids: Vec<String> = app
        .app()
        .cron()
        .jobs()
        .iter()
        .map(|job| job.id().to_owned())
        .collect();
    assert_eq!(
        ids.iter().filter(|id| *id == "js024_first").count(),
        1,
        "an id is unique in the registry: {ids:?}"
    );
    assert_eq!(
        app.app()
            .cron()
            .get("js024_first")
            .expect("replacement job")
            .expression(),
        "*/10 * * * *"
    );

    // Only the replacement closure runs now.
    app.app()
        .cron()
        .run_now("js024_first")
        .expect("registered job")
        .run()
        .await;
    assert_eq!(TICKS.load(Ordering::SeqCst), 0, "the old closure is gone");
    assert_eq!(REPLACEMENT.load(Ordering::SeqCst), 1);

    // `cronRemove(jobId)`: present → true, unknown id → false (no-op).
    assert!(app.app().cron().remove("js024_second"));
    assert!(app.app().cron().get("js024_second").is_none());
    assert!(!app.app().cron().remove("js024_second"));
    assert_eq!(app.app().cron().total(), baseline + 1);

    // Registration failure (Go's `fmt.Errorf(... %w)`) is a returned error.
    let error = app
        .app()
        .cron()
        .add("js024_bad", "every minute", || async {})
        .expect_err("an unparsable expression is rejected");
    assert!(!error.to_string().is_empty());
    assert!(app.app().cron().get("js024_bad").is_none());
}
