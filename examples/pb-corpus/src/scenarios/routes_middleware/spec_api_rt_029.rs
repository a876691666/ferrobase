// id: rt-029
// source: rubenbe/opensoho
//         https://github.com/rubenbe/opensoho/blob/aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664/opensoho.go#L3812-L3824
//         (AGPL-3.0-only, aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664)
// license: AGPL-3.0-only, commit aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664
// pb_ref: opensoho.go:3812-3824 (`e.Router.HasRoute` guard before mounting the
//         static fallback; `RequestEvent.Redirect` for the directory form).
//         AGPL source: behaviour summary only, no quoted code.
//
// design intent (from the PocketBase source; AGPL so summarised, not quoted):
// the extension treats the public directory as a fallback route. It runs at the
// end of `OnServe`, checks `HasRoute` first so an embedder-provided catch-all is
// never shadowed, and relies on the static handler's directory redirect
// (`/docs` -> `/docs/`) before rendering the directory `index.html`.
//
// Ferrobase mapping: `ServeEvent::routes.manifest().find(GET, "/{*path}")` is
// the `HasRoute` equivalent, and `static_dir_with_index_fallback("", dir, true)`
// performs the same 301 directory redirect plus the SPA fallback. Two servers
// pin the guard: without a catch-all the static tree answers, with one the
// user handler answers and no redirect happens.
//
// deferred: none — guard, 301 redirect, directory index and SPA fallback are
// observable.

use std::sync::{Arc, Mutex};

use ferrobase_api::server::ServerBuilder;

use super::*;

async fn claimed() -> &'static str {
    "owned-by-user-route"
}

fn install_static_unless_claimed(
    builder: &mut ServerBuilder,
    public: std::path::PathBuf,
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
                .static_dir_with_index_fallback("", public, true);
        }
        *mounted.lock().expect("mount flag") = !claimed;
        Ok(())
    });
}

#[tokio::test]
async fn rt_029_static_fallback_is_guarded_by_has_route_and_redirects() {
    // Server 1: no catch-all. The static tree answers and the directory form
    // redirects (PocketBase's `Event.Redirect` shape).
    let mut mounted_app = RouteTest::boot().await;
    let public = static_tree(
        mounted_app.test_app(),
        "public",
        &[
            (
                "index.html",
                "<!doctype html><html><body>root shell</body></html>",
            ),
            ("docs/index.html", "<html><body>docs page</body></html>"),
        ],
    );
    let mounted = Arc::new(Mutex::new(false));
    let flag = Arc::clone(&mounted);
    mounted_app
        .start_with(move |builder| install_static_unless_claimed(builder, public, flag))
        .await;

    assert!(*mounted.lock().expect("mount flag"));

    // `GET /docs` (an existing directory without the trailing slash) redirects.
    let reply = mounted_app.get("/docs").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/docs/"));

    // The directory renders its own `index.html`.
    let reply = mounted_app.get("/docs/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("docs page"));

    // A missing client-side route falls back to the root shell.
    let reply = mounted_app.get("/deep/link").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("root shell"));
    mounted_app.shutdown().await;

    // Server 2: `HasRoute` returns true, so the static mount is skipped and the
    // user handler owns every unmatched GET (no redirect).
    let mut claimed_app = RouteTest::boot().await;
    let public = static_tree(
        claimed_app.test_app(),
        "public",
        &[("docs/index.html", "<html><body>docs page</body></html>")],
    );
    let mounted = Arc::new(Mutex::new(true));
    let flag = Arc::clone(&mounted);
    claimed_app
        .start_with(move |builder| {
            builder.route_table().get("/{*path}", claimed);
            install_static_unless_claimed(builder, public, flag);
        })
        .await;

    assert!(!*mounted.lock().expect("mount flag"));
    let reply = claimed_app.get("/docs").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.text(), "owned-by-user-route");
    assert!(
        reply.header("location").is_none(),
        "the user handler answers directly, not a redirect"
    );
    claimed_app.shutdown().await;
}
