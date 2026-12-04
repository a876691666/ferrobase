// id: life-005
// source: magooney-loon/pb-ext https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/core/server/server.go#L156-L181 (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// go:
//   app.OnTerminate().BindFunc(func(e *core.TerminateEvent) error {
//       if s.analytics != nil {
//           if err := s.analytics.Close(); err != nil {
//               app.Logger().Error("Failed to flush analytics on shutdown", "error", err)
//           }
//       }
//       if s.auditor != nil {
//           if err := s.auditor.Close(); err != nil {
//               app.Logger().Error("Failed to flush the admin access log on shutdown", "error", err)
//           }
//       }
//       // Marking the run clean is what stops the next boot reporting a crash,
//       // so it happens on a restart too — a dev-mode reload is not an incident.
//       if s.alerts != nil {
//           s.alerts.NotifyStopped(e.IsRestart)
//           _ = s.alerts.Close()
//       }
//       return e.Next()
//   })
//
// Mapping: `OnTerminate` → `hooks.on_terminate.bind`. The flush order is
// observable through the app's own terminate sequence: on_terminate handlers
// run before on_bootstrap_clear (PocketBase's `App.Terminate` →
// `ClearBootstrap`), so a handler that drains a buffer sees the app still
// bootstrapped.
//
// Deviation: `TerminateEvent` has no `IsRestart`; Ferrobase terminates once, so
// the "notify on restart too" branch is unreachable and not modelled.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::boot_with;

#[tokio::test]
async fn life_005() {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let flushed = Arc::new(AtomicBool::new(false));
    let terminate_order = Arc::clone(&order);
    let clear_order = Arc::clone(&order);
    let handler_flushed = Arc::clone(&flushed);
    let app = boot_with(move |hooks| {
        hooks.on_terminate.bind(move |_event| {
            handler_flushed.store(true, Ordering::SeqCst);
            terminate_order
                .lock()
                .expect("shutdown order")
                .push("on_terminate");
            Ok(())
        });
        hooks.on_bootstrap_clear.bind(move |_event| {
            clear_order
                .lock()
                .expect("shutdown order")
                .push("on_bootstrap_clear");
            Ok(())
        });
    })
    .await;

    assert!(
        app.app().is_bootstrapped(),
        "the hook runs while the bootstrap state is still live"
    );
    app.app().terminate().await;

    assert!(
        flushed.load(Ordering::SeqCst),
        "the analytics buffer must be flushed on shutdown"
    );
    assert_eq!(
        order.lock().expect("shutdown order").as_slice(),
        ["on_terminate", "on_bootstrap_clear"],
        "PocketBase's App.Terminate -> ClearBootstrap order"
    );
}
