// id: spec-platform-static-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/examples/base/main.go#L110
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: examples/base/main.go:110 (`e.Router.GET("/*",
//         apis.Static(os.DirFS(publicDir), indexFallback))`).
//
// design intent (from the PocketBase source): the default executable mounts the
// `--publicDir` directory as the router's last route, after every API route.
// Files are served with MIME detection, `index.html` canonicalizes to its
// directory form, a directory renders its `index.html`, a missing path is the
// JSON `File not found.` envelope unless `--indexFallback` is enabled (then the
// root `index.html` answers SPA deep links), and `..` can never escape the
// public root.
//
// Ferrobase mapping: `ferrobase_api::public_static` is the built-in
// `public_or_not_found` fallback installed by `router()`/`ServerBuilder`. It
// reads `config.public_dir` and `config.index_fallback` live, runs the same
// `http.ServeContent` negotiation as the API file handler, and rejects
// NUL/backslash/above-root paths before touching the filesystem. The scenario
// uses two apps because `indexFallback` is a startup config knob.
//
// deferred: none — the public fallback contract is fully observable.

use std::path::Path;

use ferrobase_testkit::TestApp;

use super::*;

/// Writes the tiny `pb_public` tree both apps share.
fn create_public_tree(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create pb_public");
    std::fs::write(
        dir.join("index.html"),
        "<!doctype html><html><body><h1 id=\"index\">public index</h1></body></html>",
    )
    .expect("write pb_public/index.html");
    std::fs::write(dir.join("app.js"), "console.log(\"pb_public app\");\n")
        .expect("write pb_public/app.js");
}

// id: spec-platform-static-002
#[tokio::test]
async fn spec_platform_static_002_public_directory_serves_files_with_index_fallback() {
    // App 1: the default `--indexFallback` behavior.
    let mut with_fallback = RouteTest::boot().await;
    let public_dir = with_fallback.app().config().public_dir.clone();
    create_public_tree(&public_dir);
    with_fallback.start(|_| {}).await;

    // A real file is served with its MIME type.
    let reply = with_fallback.get("/app.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let content_type = reply.header("content-type").expect("content type");
    assert!(
        content_type.contains("javascript"),
        "`.js` keeps its mime type, got {content_type}"
    );
    assert_eq!(reply.text(), "console.log(\"pb_public app\");\n");
    assert_eq!(
        reply.header("accept-ranges"),
        Some("bytes"),
        "static files are served through `http.ServeContent`"
    );

    // `/index.html` canonicalizes to its directory form.
    let reply = with_fallback.get("/index.html").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/"));

    // The directory root renders `index.html`.
    let reply = with_fallback.get("/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("public index"));

    // A missing SPA path falls back to the root `index.html`.
    let reply = with_fallback.get("/deep/link").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(
        reply.text().contains("public index"),
        "indexFallback answers a deep link with the root shell"
    );

    // App 2: the same tree with `indexFallback = false` (the `apis.Static`
    // default used by embedders that do not want SPA routing).
    let app = TestApp::builder()
        .expect("create the no-fallback app")
        .with_config(|config| config.index_fallback = false)
        .build()
        .await
        .expect("bootstrap the no-fallback app");
    let mut strict = RouteTest::from_app(app);
    let strict_public_dir = strict.app().config().public_dir.clone();
    create_public_tree(&strict_public_dir);
    strict.start(|_| {}).await;

    // A real file still works…
    let reply = strict.get("/app.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    // …but a missing path is the JSON envelope, not the SPA shell.
    let reply = strict.get("/missing").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(
        reply.json(),
        json!({"status": 404, "message": "File not found.", "data": {}}),
        "without indexFallback a miss is PocketBase's JSON 404"
    );

    let reply = strict.get("/deep/link").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    // Path traversal above the public root is refused before any fs access
    // (percent-encoded so the client cannot normalize it away).
    let reply = strict.get("/%2e%2e%2fsecret").await;
    assert_eq!(
        reply.status,
        StatusCode::NOT_FOUND,
        "`..` must not escape the public directory: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], "File not found.");

    with_fallback.shutdown().await;
    strict.shutdown().await;
}
