// id: life-023
// source: pocketonehq/pocketone https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/pitr/register.go#L31-L43 (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go:
//   // close the stores after the app's own terminate (and pitr's detach) has run
//   app.OnTerminate().Bind(&hook.Handler[*core.TerminateEvent]{
//       Priority: -1000,
//       Func: func(e *core.TerminateEvent) error {
//           err := e.Next()
//           if !e.IsRestart {
//               ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
//               defer cancel()
//               _ = p.Close(ctx)
//           }
//           return err
//       },
//   })
//
// Mapping: the handler runs at `Priority: -1000` and calls `e.Next()` first, so
// in PocketBase the store close executes **after** the app's default-priority
// terminate handlers. Ferrobase's sync lifecycle `Hook` has no chain cursor: a
// handler cannot wrap the remaining handlers. The equivalent "close after
// everything" position is therefore the last registration among the terminate
// handlers (priority stays at the default), which the test asserts.
//
// Deviation: `TerminateEvent` has no `IsRestart` (Ferrobase terminates once), so
// the restart branch is unreachable; the close always runs on terminate, and the
// post-`e.Next()` ordering is expressed by registration order instead of a
// negative priority.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::boot_with;

#[tokio::test]
async fn life_023() {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let first = Arc::clone(&order);
    let closer = Arc::clone(&order);
    let closed = Arc::new(AtomicBool::new(false));
    let handler_closed = Arc::clone(&closed);
    let app = boot_with(move |hooks| {
        hooks.on_terminate.bind(move |_event| {
            first.lock().expect("terminate order").push("app-terminate");
            Ok(())
        });
        // Bound last: the post-`e.Next()` work, i.e. after the app's handlers.
        hooks.on_terminate.bind(move |_event| {
            closer.lock().expect("terminate order").push("close-stores");
            handler_closed.store(true, Ordering::SeqCst);
            Ok(())
        });
    })
    .await;

    app.app().terminate().await;
    assert!(
        closed.load(Ordering::SeqCst),
        "the store-close handler must run"
    );
    assert_eq!(
        order.lock().expect("terminate order").as_slice(),
        ["app-terminate", "close-stores"],
        "the stores close after the app's own terminate work"
    );
    assert!(
        app.app().db().is_closed().await,
        "the database is released when terminate returns"
    );
}
