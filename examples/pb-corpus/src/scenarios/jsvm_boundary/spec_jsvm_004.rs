// id: spec-platform-jsvm-004
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/plugins/jsvm/jsvm.go#L390-L390
//         (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: plugins/jsvm/jsvm.go:390 (`registerHooks` wires the dev-mode
//         `HooksWatch` watcher that reloads `pb_hooks` on change; the same
//         plugin serves `uiExtensions` through `/_/extensions.js` and
//         `/_/extensions/<name>/*`)
//
// scenario (manifest): Dev server running; edit pb_hooks to change a route
// response → the next request returns the new value without restart; GET
// /_/extensions.js contains the registered extension; GET
// /_/extensions/<name>/x.js serves it.
//
// boundary: JavaScript runtime (ADR 0007)
//
// Mapping (design intent): Ferrobase has neither a hooks file watcher nor a JS
// UI-extension host (ADR 0007 option C: a hook is compiled, and a change is a
// rebuild + restart). The scenario keeps the *observable* part of each contract
// and states the boundary:
//
// * hot reload — the handler body lives in a shared registry and is
//   re-registered in-process; the already-running server serves the new value
//   on the very next request, with the same listener and no restart. That is
//   the JS workflow's observable outcome (edit → next request answers the new
//   value), minus the filesystem trigger.
// * UI extensions — Ferrobase exposes the name-only `uiExtensions` surface
//   (`ServerBuilder::add_ui_extension` and, at startup,
//   `ServeEvent::add_ui_extension`). The dashboard owns the reserved `/_`
//   prefix: `/_/extensions.js` and `/_/extensions/<name>/*` belong to the UI
//   host, so a plugin cannot shadow them, and with no JS runtime the aggregator
//   stays empty and the per-extension routes 404 (ferrobase-ui documents
//   exactly that). The scenario asserts the name registration and the reserved
//   prefix instead of inventing the JS endpoints.
//
// unsupported-equivalent: hooks filesystem watcher (no watcher; re-register in
// process) and JS UI-extension hosting (`/_/extensions.js` aggregation and
// `/_/extensions/<name>/*` serving are dashboard-owned and empty/404 without a
// JS runtime).

use std::sync::{Arc, Mutex};

use ferrobase_api::server::{BuildError, ServerBuilder};

use super::*;

/// The compiled hook module's route body: the value the watcher would replace.
type HookBody = Arc<Mutex<&'static str>>;

/// The extension names the UI host would render.
type UiLog = Arc<Mutex<Vec<String>>>;

/// A route the plugin might try to mount under the dashboard prefix.
async fn extension_stub() -> Result<Response, ApiError> {
    Ok(Response::text_status(
        StatusCode::OK,
        "/* corpus-ui: dashboard-owned */",
    ))
}

#[tokio::test]
async fn spec_platform_jsvm_004_hot_reload_and_ui_extensions() {
    let app = crate::boot().await;

    // The `/_/extensions*` endpoints are part of the dashboard host, not the
    // plugin route table: mounting one is rejected before the router exists.
    let mut reserved = ServerBuilder::new(app.app_arc());
    reserved
        .route_table()
        .get("/_/extensions.js", extension_stub);
    let error = match reserved.build() {
        Ok(_) => panic!("a plugin route must not shadow the dashboard prefix"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, BuildError::ReservedPath { .. }),
        "expected the reserved-prefix build error, got: {error}"
    );

    // The compiled hook module's handler body. The dev watcher would
    // re-evaluate the file and swap this value.
    let body: HookBody = Arc::new(Mutex::new("v1"));
    let route_body = Arc::clone(&body);
    let hello = move |_context: RouteContext| {
        let route_body = Arc::clone(&route_body);
        async move {
            let version = *route_body.lock().expect("hook body");
            Ok::<_, ApiError>(Response::json(json!({ "version": version })))
        }
    };

    // `uiExtensions` registration, at build time and from `OnServe`.
    let registered_ui: UiLog = Arc::default();
    let ui_log = Arc::clone(&registered_ui);
    let server = start_server(app.app_arc(), move |builder| {
        builder.add_ui_extension("corpus-ui");
        builder.on_serve(move |event| {
            event.add_ui_extension("corpus-ui/assets");
            *ui_log.lock().expect("ui extension log") = event.ui_extensions().to_vec();
            Ok(())
        });
        builder.route_table().get("/api/hello", hello);
    })
    .await;

    let base_url = server.base_url();
    let reply = server.get("/api/hello").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "version": "v1" }));

    // "Edit pb_hooks": re-register the module's handler body in process. The
    // next request on the same listener answers the new value; the server was
    // not restarted.
    *body.lock().expect("hook body") = "v2";
    let reply = server.get("/api/hello").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "version": "v2" }));
    assert_eq!(
        server.base_url(),
        base_url,
        "the reload must not restart the listener"
    );

    assert_eq!(
        registered_ui.lock().expect("ui extension log").as_slice(),
        ["corpus-ui", "corpus-ui/assets"],
        "the extension name is registered at build time and enriched from OnServe"
    );

    server.shutdown().await;
}
