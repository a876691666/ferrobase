// id: rt-021
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/serve.go#L84-L99
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
// pb_ref: apis/serve.go:84-99 (`pbRouter.GET("/_/{path...}",
//         Static(ui.DistDirFS, false)).BindFunc(...)` setting
//         `Cache-Control: max-age=1209600, stale-while-revalidate=86400` when
//         `!dev` and the path is not the root, then the dashboard CSP).
//
// design intent (from the PocketBase source): the static UI handler carries a
// route-bound cache middleware. Outside dev mode every non-root dashboard file
// gets the 14-day stale-while-revalidate policy (only when the handler did not
// set one) and every response gets the dashboard CSP; the `/_/` shell itself is
// deliberately not cached. In dev mode the cache header is suppressed.
//
// Ferrobase mapping: `ferrobase_ui::router_with` is merged at `/_/` with
// `UiOptions::pocketbase()` and the cache policy is `Development` when
// `app.config().dev` is set. The route-level `BindFunc` itself is demonstrated
// separately by rt-033/rt-034; this row asserts the observable dashboard cache
// contract, including the dev-mode suppression.
//
// deferred: the `Gzip` bind in the same chain — Ferrobase's composed HTTP server
// does not expose a compression layer, so only the cache/CSP half is asserted.

use ferrobase_testkit::TestApp;

use super::*;

/// Discovers a hashed bundle path from the served dashboard shell.
fn bundle_path(shell: &str) -> String {
    let marker = shell
        .find("./assets/")
        .expect("the dashboard shell references its hashed bundle");
    let rest = &shell[marker + 2..];
    let end = rest.find('"').expect("the asset reference is quoted");
    rest[..end].to_owned()
}

#[tokio::test]
async fn rt_021_dashboard_static_cache_policy_is_applied_outside_dev() {
    // Non-dev app: the cache middleware is active.
    let app = TestApp::builder()
        .expect("create the dashboard app")
        .with_config(|config| config.dev = false)
        .build()
        .await
        .expect("bootstrap the dashboard app");
    let mut test = RouteTest::from_app(app);
    test.start(|_| {}).await;

    let reply = test.get("/_/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(
        reply.header("cache-control").is_none(),
        "the root shell is excluded from the cache policy"
    );
    assert!(
        reply.header("content-security-policy").is_some(),
        "every dashboard response carries the CSP"
    );
    let asset = bundle_path(&reply.text());

    let reply = test.get(&format!("/_/{asset}")).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("cache-control"),
        Some("max-age=1209600, stale-while-revalidate=86400"),
        "a non-root dashboard file gets the 14-day policy"
    );

    // A missing dashboard file keeps the JSON envelope (no SPA fallback).
    let reply = test.get("/_/missing.js").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.json(),
        json!({"status": 404, "message": "File not found.", "data": {}})
    );

    test.shutdown().await;

    // Dev app: the same asset must not be cached.
    let mut dev = RouteTest::boot().await;
    dev.start(|_| {}).await;
    let reply = dev.get("/_/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let asset = bundle_path(&reply.text());
    let reply = dev.get(&format!("/_/{asset}")).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(
        reply.header("cache-control").is_none(),
        "dev mode suppresses the dashboard cache policy"
    );
    dev.shutdown().await;
}
