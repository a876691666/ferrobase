// id: js-005
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/plugins/jsvm/jsvm.go#L152-L165
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   p.app.OnBootstrap().BindFunc(func(e *core.BootstrapEvent) error {
//       err := e.Next()
//       if err != nil {
//           return err
//       }
//
//       // ensure that the user has the latest types declaration
//       err = p.refreshTypesFile()
//       if err != nil {
//           color.Yellow("Unable to refresh app types file: %v", err)
//       }
//
//       return nil
//   })
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `OnBootstrap` → `AppHooks::on_bootstrap`, a synchronous `Hook` bound
// by the composition root **before** `bootstrap()` (exactly the `main.go` /
// plugin registration point). The rest of the Go body is JSVM bookkeeping:
// `refreshTypesFile()` (the `pb_data/types.d.ts` declaration file) and the
// `pb_hooks` loader have no Rust counterpart.
//
// unsupported:jsvm.hooks_loader — no `pb_hooks` directory loader and no types
// declaration refresh; a Rust extension's hooks are compiled into the binary.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::boot_with_app;
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// The compiled equivalent of a `pb_hooks` `onRecordCreate` callback.
///
/// Stateful: the observation sink lives on the struct, so the declaration is
/// bound through its generated `*_with_instance` function.
struct BootstrapCompiledHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(module = "jsvm-boundary", RecordCreate, tags = ["posts"])]
impl Hook<RecordEvent> for BootstrapCompiledHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // The JS handler logs and returns; it never reaches `e.next()`.
        let title = ctx.event().record.get_str("title");
        self.log.lock().expect("observation log").push(title);
        Ok(())
    }
}

#[tokio::test]
async fn js_005_bootstrap_runs_after_hooks_are_registered() {
    let booted = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&booted);
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        // `on_bootstrap` is a synchronous `Hook`, exactly like PocketBase's, so
        // the raw binding stays.
        app.hooks_mut().on_bootstrap.bind(move |_event| {
            observed.store(true, Ordering::SeqCst);
            Ok(())
        });
        // The compiled equivalent of "hook files loaded at bootstrap": the
        // binding exists before bootstrap and is live afterwards.
        bootstrap_compiled_hook_with_instance_record_create(
            app.hooks_mut(),
            BootstrapCompiledHook { log },
        );
    })
    .await;

    assert!(
        booted.load(Ordering::SeqCst),
        "on_bootstrap runs once during App::bootstrap"
    );
    assert!(app.app().is_bootstrapped());
    app.events().assert_contains("on_bootstrap");

    // The hook registered at the bootstrap point is compiled in and active.
    create_base(&app, "posts", vec![Field::text("title")]).await;
    let reply = crate::post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "from-request" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    // The hook compiled in at the bootstrap point observed the write: this is
    // the property the JS loader buys, without a loader.
    assert_eq!(
        seen.lock().expect("observation log").as_slice(),
        ["from-request"],
        "the compiled hook observed the create exactly once"
    );
    assert_eq!(reply.json()["title"], json!("from-request"));
}
