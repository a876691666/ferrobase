// id: rt-037
// source: pocketonehq/pocketone
//         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/bundle/bundle.go#L42-L53
//         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// license: MIT, commit 66e478fac0cc847d05b7ba9c0d5144f033e88096
// pb_ref: ext/bundle/bundle.go:42-53 (`Public(app, fsys, indexFallback)`:
//         `app.OnServe().Bind(&hook.Handler[...]{Func: ..., Priority: 999})` with
//         `if !e.Router.HasRoute(GET, "/{path...}") { e.Router.GET("/{path...}",
//         apis.Static(fsys, indexFallback)) }`).
//
// design intent (from the PocketBase source): a reusable helper serves a
// filesystem at the app root the way PocketBase serves `pb_public` — a
// last-priority `OnServe` binding that only mounts when no GET catch-all is
// already registered, with an explicit `indexFallback` switch. Two callers of
// the helper get two policies: strict (a miss is the JSON 404) and SPA (a miss
// is the root `index.html`).
//
// Ferrobase mapping: `ServeEvent::routes.manifest().find(GET, "/{*path}")` is
// `HasRoute`; `RouteTable::static_dir_with_index_fallback("", dir, fallback)`
// takes the same boolean. The scenario drives both fallback modes and the
// guard, all from the real `OnServe` lifecycle.
//
// deferred: none — the guard, static files, the strict 404 and the SPA fallback
// are observable.

use std::sync::{Arc, Mutex};

use ferrobase_api::server::ServerBuilder;

use super::*;

async fn claimed() -> &'static str {
    "bundle-route-owned"
}

/// The helper's `Public(app, fsys, indexFallback)` body.
fn mount_public(
    builder: &mut ServerBuilder,
    dir: std::path::PathBuf,
    index_fallback: bool,
    mounted: Arc<Mutex<bool>>,
) {
    builder.on_serve_with_priority(999, move |event| {
        let claimed = event
            .routes
            .manifest()
            .find(&Method::GET, "/{*path}")
            .is_some();
        if !claimed {
            event
                .routes
                .static_dir_with_index_fallback("", dir, index_fallback);
        }
        *mounted.lock().expect("mount flag") = !claimed;
        Ok(())
    });
}

#[tokio::test]
async fn rt_037_public_helper_serves_root_strictly_or_with_spa_fallback() {
    // Strict mode: a missing path is the JSON `File not found.` envelope.
    let mut strict = RouteTest::boot().await;
    let dir = static_tree(
        strict.test_app(),
        "bundle",
        &[
            ("index.html", "<html><body>bundle shell</body></html>"),
            ("bundle.js", "console.log(\"bundle\");\n"),
        ],
    );
    let mounted = Arc::new(Mutex::new(false));
    let flag = Arc::clone(&mounted);
    strict
        .start_with(move |builder| mount_public(builder, dir, false, flag))
        .await;
    assert!(*mounted.lock().expect("mount flag"));

    let reply = strict.get("/bundle.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );

    let reply = strict.get("/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("bundle shell"));

    let reply = strict.get("/client/route").await;
    assert_eq!(
        reply.status,
        StatusCode::NOT_FOUND,
        "strict mode must not fall back to index.html"
    );
    assert_eq!(
        reply.json(),
        json!({"status": 404, "message": "File not found.", "data": {}})
    );
    strict.shutdown().await;

    // SPA mode: the same missing path answers the root shell.
    let mut spa = RouteTest::boot().await;
    let dir = static_tree(
        spa.test_app(),
        "bundle",
        &[("index.html", "<html><body>bundle shell</body></html>")],
    );
    let mounted = Arc::new(Mutex::new(false));
    let flag = Arc::clone(&mounted);
    spa.start_with(move |builder| mount_public(builder, dir, true, flag))
        .await;
    assert!(*mounted.lock().expect("mount flag"));

    let reply = spa.get("/client/route").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("bundle shell"));
    spa.shutdown().await;

    // Guard mode: a pre-registered catch-all makes the helper a no-op.
    let mut claimed_app = RouteTest::boot().await;
    let dir = static_tree(
        claimed_app.test_app(),
        "bundle",
        &[("index.html", "<html><body>bundle shell</body></html>")],
    );
    let mounted = Arc::new(Mutex::new(true));
    let flag = Arc::clone(&mounted);
    claimed_app
        .start_with(move |builder| {
            builder.route_table().get("/{*path}", claimed);
            mount_public(builder, dir, true, flag);
        })
        .await;
    assert!(!*mounted.lock().expect("mount flag"));
    let reply = claimed_app.get("/client/route").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.text(), "bundle-route-owned");
    claimed_app.shutdown().await;
}
