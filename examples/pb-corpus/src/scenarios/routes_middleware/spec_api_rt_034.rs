// id: rt-034
// source: pocketonehq/pocketone
//         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/uicache/uicache.go#L48-L64
//         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// license: MIT, commit 66e478fac0cc847d05b7ba9c0d5144f033e88096
// pb_ref: ext/uicache/uicache.go:48-64 (`se.Router.Bind(&hook.Handler[...]{
//         Func: func(e) { if !dev && (GET|HEAD) { if v := Policy(path); v != ""
//         && e.Response.Header().Get("Cache-Control") == "" { Set(...) } } ... } })`).
//
// design intent (from the PocketBase source): a root middleware applies a
// path-based cache policy to GET/HEAD responses outside dev mode, but never
// overwrites a `Cache-Control` the handler already set. Non-GET methods and dev
// mode are untouched.
//
// Ferrobase mapping: a global `RouteTable::bind_func` middleware inspects the
// method/path and mutates the response headers after `event.next()`. The
// scenario exercises all three rules: policy applied, handler header preserved,
// dev mode and non-GET requests skipped.
//
// deferred: none — the middleware and its conditions are fully observable.

use ferrobase_testkit::TestApp;

use super::*;

/// The extension's path policy: hashed UI assets are immutable, other static
/// files get the 14-day revalidation window, everything else no policy.
fn policy(path: &str) -> Option<&'static str> {
    if path.starts_with("/static/hashed/") {
        Some("public, max-age=31536000, immutable")
    } else if path.starts_with("/static/") {
        Some("max-age=1209600, stale-while-revalidate=86400")
    } else {
        None
    }
}

/// Installs the `uicache` middleware on a builder.
fn install_cache_policy(builder: &mut ferrobase_api::server::ServerBuilder) {
    builder.route_table().bind_func(|event| async move {
        let method = event.method().clone();
        let path = event.path().to_owned();
        let dev = event.app().config().dev;
        let mut response = event.next().await;
        if !dev
            && (method == Method::GET || method == Method::HEAD)
            && let Some(value) = policy(&path)
            && response
                .headers()
                .get("cache-control")
                .is_none_or(|current| current.is_empty())
        {
            response.headers_mut().insert(
                "cache-control",
                value.parse().expect("static cache header value"),
            );
        }
        response
    });
}

#[tokio::test]
async fn rt_034_global_cache_control_policy_sets_only_missing_headers() {
    // Non-dev app: the policy is active.
    let app = TestApp::builder()
        .expect("create the cache-policy app")
        .with_config(|config| config.dev = false)
        .build()
        .await
        .expect("bootstrap the cache-policy app");
    let mut test = RouteTest::from_app(app);
    let static_dir = static_tree(
        test.test_app(),
        "static",
        &[
            ("app.js", "console.log(1);\n"),
            ("hashed/vendor.abc123.js", "export {};\n"),
        ],
    );
    test.start_with(move |builder| {
        install_cache_policy(builder);
        builder.route_table().static_dir("/static", static_dir);
        // A handler that sets its own cache header; the middleware must keep it.
        builder.route_table().get("/custom/own-cache", || async {
            Response::text("own").header("cache-control", "no-store")
        });
    })
    .await;

    let reply = test.get("/static/app.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("cache-control"),
        Some("max-age=1209600, stale-while-revalidate=86400")
    );

    let reply = test.get("/static/hashed/vendor.abc123.js").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header("cache-control"),
        Some("public, max-age=31536000, immutable")
    );

    let reply = test.get("/custom/own-cache").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header("cache-control"),
        Some("no-store"),
        "an existing header is never overwritten"
    );

    // A non-GET method is not cached.
    let reply = test.post_json("/static/app.js", json!({})).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(reply.header("cache-control").is_none());

    test.shutdown().await;

    // Dev app: the middleware is a no-op.
    let mut dev = RouteTest::boot().await;
    let static_dir = static_tree(dev.test_app(), "static", &[("app.js", "console.log(1);\n")]);
    dev.start_with(move |builder| {
        install_cache_policy(builder);
        builder.route_table().static_dir("/static", static_dir);
    })
    .await;
    let reply = dev.get("/static/app.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(
        reply.header("cache-control").is_none(),
        "dev mode must not emit the cache policy"
    );
    dev.shutdown().await;
}
