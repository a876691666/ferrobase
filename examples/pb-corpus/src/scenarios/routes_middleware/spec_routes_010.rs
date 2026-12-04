// id: spec-platform-static-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/serve.go#L84
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/serve.go:84 (`pbRouter.GET("/_/{path...}",
//         Static(ui.DistDirFS, false))` plus the `uiCacheControl` bind: non-root
//         dashboard files get `max-age=1209600,
//         stale-while-revalidate=86400` outside dev mode, and every response
//         gets the dashboard CSP).
//
// design intent (from the PocketBase source): the dashboard is a static SPA
// bundle served from an embedded FS under `/_/`, next to (not inside) the JSON
// API. The shell has no cache header, hashed assets are cacheable for 14 days
// outside dev, `/_` canonicalizes to `/_/`, and a missing file keeps the JSON
// `File not found.` envelope — the API 404 shape, not an HTML error page.
//
// Ferrobase mapping: `ferrobase_ui::router_with` is merged into the built-in
// router at `/_/`; the built-in composition pins `UiOptions::pocketbase()`
// (upstream v0.42.3 headers, no SPA fallback, CSP on every response) and flips
// the cache policy to `Development` when `app.config().dev` is set, exactly
// like Go's `!e.App.IsDev()` guard. The scenario therefore boots a non-dev app
// to observe the cacheable asset header.
//
// deferred (deliberate differences reported by the manifest, not reachable
// from `ferrobase_api`'s composed router):
// * `GET /_/assets/<hash>.js` is cacheable for 14 days, not `immutable`; the
//   immutable policy is `ferrobase_ui::UiOptions::default()` and pb-corpus does
//   not depend on `ferrobase-ui`.
// * `GET /_/collections` answers the JSON 404 (upstream `Static(dir, false)`),
//   not the SPA `index.html`; `spa_fallback` exists in `UiOptions` but the
//   built-in router keeps upstream parity.

use ferrobase_testkit::TestApp;

use super::*;

// id: spec-platform-static-001
#[tokio::test]
async fn spec_platform_static_001_dashboard_is_served_under_the_mount() {
    // Non-dev: the cache-control bind only emits the 14-day header outside dev.
    let app = TestApp::builder()
        .expect("create the dashboard scenario app")
        .with_config(|config| config.dev = false)
        .build()
        .await
        .expect("bootstrap the dashboard scenario app");
    let mut test = RouteTest::from_app(app);
    test.start(|_| {}).await;

    // `/_/`: the dashboard shell, HTML, and no cache header (Go excludes the
    // root path from `uiCacheControl`).
    let reply = test.get("/_/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let content_type = reply.header("content-type").expect("content type");
    assert!(
        content_type.starts_with("text/html"),
        "the dashboard shell is HTML, got {content_type}"
    );
    assert!(
        reply.header("cache-control").is_none(),
        "the `/_/` shell must not be cached (upstream parity)"
    );
    assert!(
        reply.header("content-security-policy").is_some(),
        "every dashboard response carries the CSP"
    );
    let shell = reply.text();
    assert!(
        shell.contains("<title>Ferrobase</title>"),
        "the served HTML is the built dashboard shell"
    );

    // Discover a real hashed asset from the shell instead of hard-coding a
    // build hash.
    let asset = {
        let marker = shell
            .find("./assets/")
            .expect("the shell references its hashed bundle");
        let rest = &shell[marker + 2..];
        let end = rest.find('"').expect("the asset reference is quoted");
        rest[..end].to_owned()
    };
    assert!(
        asset.ends_with(".js"),
        "the discovered bundle is a script: {asset}"
    );

    let reply = test.get(&format!("/_/{asset}")).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "asset {asset}: {}",
        reply.text()
    );
    let content_type = reply.header("content-type").expect("asset content type");
    assert!(
        content_type.starts_with("text/javascript"),
        "the JS bundle keeps its mime type, got {content_type}"
    );
    assert_eq!(
        reply.header("cache-control"),
        Some("max-age=1209600, stale-while-revalidate=86400"),
        "non-dev dashboard assets carry PocketBase's 14-day cache header"
    );

    // `/_/index.html` canonicalizes to its directory form.
    let reply = test.get("/_/index.html").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/_/"));

    // Directory canonicalization: `/`-less directory URLs redirect.
    let reply = test.get("/_/assets").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/_/assets/"));

    // A missing *file* (extension present) is the JSON envelope, never HTML.
    let reply = test.get("/_/missing.js").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(
        reply.json(),
        json!({"status": 404, "message": "File not found.", "data": {}})
    );

    // `/_` (the bare mount) is a 307 to the canonical `/_/` form.
    let reply = test.get("/_").await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(reply.header("location"), Some("/_/"));
    assert!(
        reply.body.is_empty() || reply.text().contains("Temporary Redirect"),
        "Go's ServeMux redirect body is informational"
    );

    test.shutdown().await;
}
