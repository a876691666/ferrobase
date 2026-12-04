// id: spec-platform-jsvm-003
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/plugins/jsvm/binds.go#L43-L43
//         (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: plugins/jsvm/binds.go:43 (`bindHooks`: the JS `on*` callbacks attach
//         to the same app hook structs as Go, receive the same event objects and
//         a `$app` handle; a JS exception surfaces as a Go error)
//
// scenario (manifest): pb_hooks binds `onRecordCreateRequest` and sets a field
// via `e.record.set(...)`; POST a record → response/persisted value reflects
// the JS change; a thrown JS error returns the hook error envelope and no row is
// written.
//
// boundary: JavaScript runtime (ADR 0007)
//
// Mapping (design intent): `onRecordCreateRequest` → the typed
// `hooks.on_record_create_request` chain. `e.record.set(field, value)` → the
// same mutation on `event.record` **before** `event.next()`; the request chain's
// terminal element is the default create pipeline, so the handler's value is
// what gets validated, inserted and returned. `$app` → `event.app` upgraded to
// an `Arc<App>`; the scenario reads the app name through it, proving the hook
// body can reach the running app exactly like the JS global. A thrown JS
// exception → a handler returning `ferrobase_core::Error::Hook`; the request
// stage renders PocketBase's generic hook envelope (`400`,
// `Something went wrong while processing your request.`) and the default create
// never runs, so no row is written. The `on*` binding is scoped to `posts` with
// `bind_tagged`, the Rust equivalent of the JS callback being registered for
// that collection.
//
// unsupported-equivalent: none — the whole observable contract is native; only
// the authoring language differs (the script is compiled instead of evaluated).

use std::sync::{Arc, Mutex};

use crate::boot_with_app;
use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// The compiled body of the `pb_hooks` `onRecordCreateRequest` callback:
/// reads `$app`, may throw, and mutates the record before `e.next()`.
struct AppHookBinding {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(module = "jsvm-boundary", RecordCreateRequest, tags = ["posts"])]
impl Hook<RecordRequestEvent> for AppHookBinding {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        // `$app`: the running application, as the JS binding exposes it.
        let app_name = {
            let app = ctx.app()?;
            app.settings().meta.app_name.clone()
        };
        self.log.lock().expect("$app log").push(app_name);

        // A conditional throw: `throw new Error(...)` in the hook body. The
        // submitted body is PocketBase's `e.RequestInfo().body`
        // (`event.request`, the buffered body snapshot); `event.record` is the
        // blank model the default handler binds the body into, exactly like the
        // JS event object before `e.next()`.
        let submitted_title = ctx
            .event()
            .request
            .as_ref()
            .and_then(|request| request.json::<Value>().ok())
            .and_then(|body| body.get("title").and_then(Value::as_str).map(str::to_owned));
        if submitted_title.as_deref() == Some("throw") {
            return Err(Error::Hook("title is reserved".to_owned()));
        }

        // `e.record.set('title', 'from-js')` before `e.next()`.
        if let Some(record) = ctx.event_mut().record.as_mut() {
            record.set("title", "from-js");
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_platform_jsvm_003_app_and_on_hook_bindings() {
    // The `$app` reads the hook performs (`e.app` in JS).
    let seen_app: Arc<Mutex<Vec<String>>> = Arc::default();
    let app_log = Arc::clone(&seen_app);

    let app = boot_with_app(move |app| {
        app_hook_binding_with_instance_record_create_request(
            app.hooks_mut(),
            AppHookBinding { log: app_log },
        );
    })
    .await;
    create_base(&app, "posts", vec![Field::text("title")]).await;

    // The request runs the real router, the hook's mutation is persisted, and
    // the response carries the mutated value.
    let reply = crate::post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "submitted" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let created = reply.json();
    assert_eq!(
        created["title"],
        json!("from-js"),
        "the response reflects the hook's record.set"
    );
    let id = created["id"]
        .as_str()
        .expect("the created record carries an id")
        .to_owned();
    assert_eq!(
        find_first_string(
            app.app(),
            "SELECT title FROM posts WHERE id = ?1",
            id.as_str(),
        )
        .await,
        Some("from-js".to_owned()),
        "the hook's pre-next() mutation is what the INSERT wrote"
    );

    // A thrown JS error is the hook error envelope; the default create never
    // runs, so the second POST writes no row.
    let reply = crate::post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "throw" }),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::BAD_REQUEST,
        "body: {}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({
            "status": 400,
            "message": "Something went wrong while processing your request.",
            "data": {},
        }),
        "a thrown hook error renders PocketBase's generic request-hook envelope"
    );
    assert_eq!(
        find_first_i64(
            app.app(),
            "SELECT COUNT(*) FROM posts WHERE title <> ?1",
            "__none__",
        )
        .await,
        Some(1),
        "the aborted request must not write a row"
    );

    // `$app` was reachable from both hook invocations (the throw happens after
    // the read, like a JS hook that logs before throwing).
    assert_eq!(
        seen_app.lock().expect("$app log").as_slice(),
        ["Acme", "Acme"],
        "the hook body reaches the running app on every event"
    );
}
