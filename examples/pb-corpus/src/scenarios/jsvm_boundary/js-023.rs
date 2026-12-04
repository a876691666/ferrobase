// id: js-023
// source: pocketonehq/pocketone
//         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/jsvm/jsvm.go#L91-L101
//         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go:
//   vm, err := New(p.config.VM, p.setup)
//   if err != nil {
//       return err
//   }
//   p.vm = vm
//   app.OnTerminate().BindFunc(func(e *core.TerminateEvent) error {
//       err := e.Next()
//       vm.Close()
//       return err
//   })
//   js.SetRunner(app, vm)
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `OnTerminate` → `hooks.on_terminate`; `vm.Close()` → the extension's
// own resource release in that hook. `New(...)`/`js.SetRunner` and the VM
// lifecycle themselves are unsupported (no VM). The contract that matters is the
// shutdown order: the hook runs during `App::terminate`, after `e.Next()`'s
// server shutdown, and exactly once — asserted through a real serve/shutdown
// cycle and the hook log.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

#[tokio::test]
async fn js_023_terminate_hook_releases_the_extension_resource_once() {
    let closed = Arc::new(AtomicBool::new(false));
    let order: Arc<Mutex<Vec<String>>> = Arc::default();
    let (closed_flag, order_log) = (Arc::clone(&closed), Arc::clone(&order));

    let app = boot_with(move |hooks| {
        hooks.on_bootstrap.bind(|_event| Ok(()));
        hooks.on_terminate.bind(move |_event| {
            // `vm.Close()`: release the extension's runtime resource.
            closed_flag.store(true, Ordering::SeqCst);
            order_log
                .lock()
                .expect("shutdown log")
                .push("closed".to_owned());
            Ok(())
        });
    })
    .await;

    let server = start_server(app.app_arc(), |_builder| {}).await;
    assert!(
        !closed.load(Ordering::SeqCst),
        "the resource is alive while the server runs"
    );

    // The real graceful shutdown resolves the serve future, which terminates
    // the app: `OnTerminate` fires exactly once.
    server.shutdown().await;
    assert!(closed.load(Ordering::SeqCst), "vm.Close() ran on terminate");
    assert_eq!(
        order.lock().expect("shutdown log").as_slice(),
        ["closed"],
        "the release hook is idempotent in its effect and fires once"
    );
    app.events().assert_order(&["on_bootstrap", "on_terminate"]);

    // `App::terminate` is exactly-once, like PocketBase's `App.Terminate`.
    app.app().terminate().await;
    assert_eq!(
        order.lock().expect("shutdown log").as_slice(),
        ["closed"],
        "a second terminate does not re-run the hook"
    );
}
