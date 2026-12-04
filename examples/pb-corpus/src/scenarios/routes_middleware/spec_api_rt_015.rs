// id: rt-015
// source: pedrozadotdev/pocketblocks
//         https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L42-L50
//         (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// license: AGPL-3.0-only, commit 690785eba0f0386dbb419a8b6bbc84f2e13ad694
// source api_generation: v0.22- (echo `Router.GET` + echo middleware chain)
// pb_ref: server/core/hooks.go:42-50 (`e.Router.GET("/pbl/*",
//         apis.StaticDirectoryHandler(...))`,
//         `apis.StaticDirectoryHandler(ui.DistDirFS, true)` and the
//         `uiCacheControl()` + `middleware.Gzip()` chain). AGPL source:
//         behaviour summary only, no quoted code.
//
// design intent (from the PocketBase source; AGPL so summarised, not quoted):
// the extension serves two static trees — a smaller `/pbl` app bundle and the
// full admin UI at the root — and binds a cache-control middleware plus gzip on
// the UI chain. Non-root UI files get the 14-day revalidate header (only when
// the handler did not set one) and every response carries the dashboard CSP; a
// missing file is the JSON `File not found.` envelope.
//
// Ferrobase mapping: two `RouteTable::static_dir` mounts (`/pbl` and the root),
// with a global `RouteTable::bind_func` implementing the `uiCacheControl`
// condition (non-dev, non-root path, header absent). The root static handler
// deliberately emits no cache header, so the middleware is what the assertions
// observe.
//
// deferred: the `middleware.Gzip()` half — the composed Ferrobase server does
// not expose a compression layer, so the scenario asserts the cache/CSP and
// static-serving contract and records the compression gap in the report.

use ferrobase_testkit::TestApp;

use super::*;

#[tokio::test]
async fn rt_015_two_static_dirs_with_ui_cache_middleware() {
    // Non-dev: the cache middleware is active.
    let app = TestApp::builder()
        .expect("create the two-static app")
        .with_config(|config| config.dev = false)
        .build()
        .await
        .expect("bootstrap the two-static app");
    let mut test = RouteTest::from_app(app);
    let pbl = static_tree(
        test.test_app(),
        "pbl",
        &[
            ("index.html", "<html><body>pbl index</body></html>"),
            ("pbl.js", "console.log(\"pbl\");\n"),
        ],
    );
    let ui = static_tree(
        test.test_app(),
        "ui",
        &[
            ("index.html", "<html><body>admin ui</body></html>"),
            ("assets/ui.js", "console.log(\"ui\");\n"),
        ],
    );

    test.start_with(move |builder| {
        // `uiCacheControl()`: non-root UI files get the 14-day policy, every
        // response gets the CSP.
        builder.route_table().bind_func(|event| async move {
            let dev = event.app().config().dev;
            let path = event.path().to_owned();
            let mut response = event.next().await;
            if !dev
                && path != "/"
                && response
                    .headers()
                    .get("cache-control")
                    .is_none_or(|value| value.is_empty())
            {
                response.headers_mut().insert(
                    "cache-control",
                    "max-age=1209600, stale-while-revalidate=86400"
                        .parse()
                        .expect("ui cache header"),
                );
            }
            if response.headers().get("content-security-policy").is_none() {
                response.headers_mut().insert(
                    "content-security-policy",
                    "default-src 'self'".parse().expect("csp header"),
                );
            }
            response
        });
        // The two static trees: `/pbl` first, the admin UI at the root.
        builder.route_table().static_dir("/pbl", pbl);
        builder.route_table().static_dir("", ui);
    })
    .await;

    // The `/pbl` tree serves its own files, with the cache header.
    let reply = test.get("/pbl/pbl.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.text(), "console.log(\"pbl\");\n");
    assert_eq!(
        reply.header("cache-control"),
        Some("max-age=1209600, stale-while-revalidate=86400")
    );
    assert_eq!(
        reply.header("content-security-policy"),
        Some("default-src 'self'")
    );

    let reply = test.get("/pbl/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("pbl index"));

    // The root UI tree serves hashed assets and the shell.
    let reply = test.get("/assets/ui.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("cache-control"),
        Some("max-age=1209600, stale-while-revalidate=86400")
    );

    let reply = test.get("/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("admin ui"));
    assert!(
        reply.header("cache-control").is_none(),
        "the root path is excluded from the cache policy"
    );

    // A missing file is PocketBase's JSON envelope (no SPA fallback on either
    // mount, matching `apis.StaticDirectoryHandler(..., false)` here).
    let reply = test.get("/pbl/missing.js").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.json(),
        json!({"status": 404, "message": "File not found.", "data": {}})
    );

    test.shutdown().await;
}
