// id: life-008
// source: pockethost/pockethost
//         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership.go#L128-L165
//         (MIT, f23384696449805a966f1d8c9761d131934c296a)
// license: MIT, commit f23384696449805a966f1d8c9761d131934c296a
// pb_ref: mothership.go:128-137,162-165 (`app.OnServe().Bind(&hook.Handler[
//         *core.ServeEvent]{Func: ..., Priority: 999})`, `e.UIExtensions =
//         append(...)`, `if !e.Router.HasRoute(GET, "/{path...}") {
//         e.Router.GET("/{path...}", apis.Static(fsys, true)) }`).
//
// design intent (from the PocketBase source): the mothership extension runs at
// the last `OnServe` priority. It appends the `live` admin UI extension and
// keeps a catch-all static route over an otherwise empty filesystem so unknown
// paths answer exactly as before; the `HasRoute` guard leaves an
// embedder-provided catch-all alone.
//
// Ferrobase mapping: `ServerBuilder::on_serve_with_priority(999, ...)` is the
// same hook slot; `ServeEvent::add_ui_extension` appends the name-only UI
// extension (Ferrobase has no JS UI runtime) and
// `ServeEvent::routes.manifest().find(GET, "/{*path}")` is `HasRoute`.
//
// deferred: the embedded `core.UIExtension.FS` (ADR 0007); the name and the
// catch-all behavior are asserted.

use std::sync::{Arc, Mutex};

use http::StatusCode;

use super::start_server;

#[tokio::test]
async fn life_008_ui_extension_and_static_catch_all_at_priority_999() {
    let app = crate::boot().await;
    let public = app.app().config().public_dir.clone();
    std::fs::create_dir_all(&public).expect("create the catch-all root");
    std::fs::write(
        public.join("index.html"),
        "<!doctype html><html><body>mothership shell</body></html>",
    )
    .expect("write the catch-all shell");

    let extensions = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = Arc::clone(&extensions);
    let server = start_server(app.app_arc(), move |builder| {
        builder.on_serve_with_priority(999, move |event| {
            event.add_ui_extension("live");
            if event
                .routes
                .manifest()
                .find(&http::Method::GET, "/{*path}")
                .is_none()
            {
                event
                    .routes
                    .static_dir_with_index_fallback("", public.clone(), true);
            }
            *captured.lock().expect("ui extensions") = event.ui_extensions().to_vec();
            Ok(())
        });
    })
    .await;

    assert_eq!(
        *extensions.lock().expect("ui extensions"),
        vec!["live".to_owned()]
    );

    // Unknown paths answer the mounted shell.
    let reply = server.get("/edge/anything").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("mothership shell"));

    // The API surface is unaffected by the catch-all.
    let reply = server.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["code"], 200);

    server.shutdown().await;
}
