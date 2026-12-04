// id: life-010
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   app.OnTerminate().Bind(&hook.Handler[*core.TerminateEvent]{
//       Id: "pbGracefulShutdown",
//       Func: func(te *core.TerminateEvent) error {
//           cancelBaseCtx()
//           ctx, cancel := context.WithTimeout(context.Background(), 1*time.Second)
//           defer cancel()
//           wg.Add(1)
//           _ = server.Shutdown(ctx)
//           if te.IsRestart {
//               time.AfterFunc(3*time.Second, func() { wg.Done() })
//           } else {
//               wg.Done()
//           }
//           return te.Next()
//       },
//       Priority: -9999,
//   })
//
// Mapping: `hook.Handler.Priority` → `Hook::bind_tagged(tag, priority, ..)`.
// Both sides sort ascending and stably (`sort.SliceStable` with
// `Priority < Priority`), so -9999 runs **before** every handler left at the
// default 0: PocketBase stops the HTTP server first and lets the remaining
// terminate handlers drain afterwards, which is exactly the point of the low
// priority. Lifecycle hooks are untagged, so `Hook::trigger` ignores the tag and
// keeps the priority order; the database is released by `App::terminate` after
// the whole chain (the `server.Shutdown` analogue).
//
// Deviation: `TerminateEvent` has no `IsRestart` (Ferrobase terminates once), so
// the restart wait branch is unreachable and not modelled.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::boot_with;

#[tokio::test]
async fn life_010() {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let extension = Arc::clone(&order);
    let audit = Arc::clone(&order);
    let graceful = Arc::clone(&order);
    let shutdown_ran = Arc::new(AtomicBool::new(false));
    let handler_ran = Arc::clone(&shutdown_ran);
    let app = boot_with(move |hooks| {
        hooks.on_terminate.bind_tagged("", 0, move |_event| {
            extension.lock().expect("terminate order").push("extension");
            Ok(())
        });
        hooks.on_terminate.bind_tagged("", 0, move |_event| {
            audit.lock().expect("terminate order").push("audit");
            Ok(())
        });
        hooks.on_terminate.bind_tagged("", -9999, move |_event| {
            graceful
                .lock()
                .expect("terminate order")
                .push("graceful-shutdown");
            handler_ran.store(true, Ordering::SeqCst);
            Ok(())
        });
    })
    .await;

    app.app().terminate().await;

    assert!(
        shutdown_ran.load(Ordering::SeqCst),
        "the priority -9999 handler must run"
    );
    assert_eq!(
        order.lock().expect("terminate order").as_slice(),
        ["graceful-shutdown", "extension", "audit"],
        "priority -9999 must run before the default-priority handlers"
    );
    assert!(
        app.app().db().is_closed().await,
        "graceful shutdown releases the database"
    );

    // Exactly once: a second terminate must not re-run the handlers.
    app.app().terminate().await;
    assert_eq!(order.lock().expect("terminate order").len(), 3);
}
