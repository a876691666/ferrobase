// id: rt-020
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//         examples/base/main.go:110-121
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
// pb_ref: examples/base/main.go:110-121 (`if !e.Router.HasRoute(http.MethodGet,
//         "/{path...}") { e.Router.GET("/{path...}", apis.Static(...)) }` inside
//         an `OnServe` handler bound at `Priority: 999`).
//
// design intent (from the PocketBase source): the default executable mounts the
// public directory as a last-priority `OnServe` hook. The guard makes it a
// fallback: if the embedder already registered a root GET catch-all, the public
// directory is *not* mounted, so a user-provided static handler keeps winning.
//
// Ferrobase mapping: `ServeEvent::routes` is the mutable `RouteTable`, and
// `RouteTable::manifest().find(&Method::GET, "/{*path}")` is the `HasRoute`
// equivalent (the manifest is the documented route inventory). The scenario
// runs two servers: the first has no catch-all (the hook mounts the directory),
// the second already registered `GET /{*path}` (the hook must skip, and the
// user handler answers).
//
// deferred: none — the guard, priority ordering and both outcomes are runnable.

use std::sync::{Arc, Mutex};

use ferrobase_api::server::ServerBuilder;

use super::*;

async fn claim() -> &'static str {
    "user-static-handler"
}

fn install_public_fallback(
    builder: &mut ServerBuilder,
    public: std::path::PathBuf,
    mounted: Arc<Mutex<bool>>,
) {
    builder.on_serve_with_priority(999, move |event| {
        // `if !e.Router.HasRoute(http.MethodGet, "/{path...}")`
        let claimed = event
            .routes
            .manifest()
            .find(&Method::GET, "/{*path}")
            .is_some();
        if !claimed {
            event
                .routes
                .static_dir_with_index_fallback("", public, true);
        }
        *mounted.lock().expect("mount flag") = !claimed;
        Ok(())
    });
}

#[tokio::test]
async fn rt_020_public_dir_is_mounted_unless_a_catch_all_route_exists() {
    // Server 1: no root catch-all -> the priority-999 hook mounts public/.
    let mut mounted_app = RouteTest::boot().await;
    let public = static_tree(
        mounted_app.test_app(),
        "public",
        &[
            (
                "index.html",
                "<!doctype html><html><body>pb_public shell</body></html>",
            ),
            ("logo.txt", "logo"),
        ],
    );
    let mounted = Arc::new(Mutex::new(false));
    let mounted_flag = Arc::clone(&mounted);
    mounted_app
        .start_with(move |builder| install_public_fallback(builder, public, mounted_flag))
        .await;

    assert!(
        *mounted.lock().expect("mount flag"),
        "the guard must mount the public directory when no catch-all exists"
    );
    let reply = mounted_app.get("/logo.txt").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.text(), "logo");
    let reply = mounted_app.get("/collections/abc").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("pb_public shell"));
    mounted_app.shutdown().await;

    // Server 2: the embedder already registered `GET /{*path}` -> the hook must
    // not add the public route, and the user handler answers every miss.
    let mut claimed_app = RouteTest::boot().await;
    let public = static_tree(
        claimed_app.test_app(),
        "public",
        &[(
            "index.html",
            "<!doctype html><html><body>pb_public shell</body></html>",
        )],
    );
    let mounted = Arc::new(Mutex::new(true));
    let mounted_flag = Arc::clone(&mounted);
    claimed_app
        .start_with(move |builder| {
            builder.route_table().get("/{*path}", claim);
            install_public_fallback(builder, public, mounted_flag);
        })
        .await;

    assert!(
        !*mounted.lock().expect("mount flag"),
        "the guard must skip the public mount when the route exists"
    );
    let reply = claimed_app.get("/collections/abc").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.text(), "user-static-handler");
    // The built-in API surface is still unaffected by the user catch-all.
    let reply = claimed_app.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    claimed_app.shutdown().await;
}
