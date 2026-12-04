// id: rt-014
// source: spinspire/pocketbase-sveltekit-starter
//         https://github.com/spinspire/pocketbase-sveltekit-starter/blob/66f6dee6a22f5a604e5376848ea0f5408be1a344/pb/main.go#L120-L129
//         (MIT, 66f6dee6a22f5a604e5376848ea0f5408be1a344)
// license: MIT, commit 66f6dee6a22f5a604e5376848ea0f5408be1a344
// pb_ref: pb/main.go:120-129 (`se.Router.GET("/*", apis.Static(os.DirFS(publicDir),
//         indexFallback))` plus a `se.Router.GET("/api/go-hello", ...)` JSON
//         route).
//
// design intent (from the PocketBase source): a Go binary embeds/serves a SPA
// bundle at the router root, after the API routes, with `indexFallback` on so a
// client-side route (`/collections/abc`) answers the shell. A real Go route
// next to it keeps answering JSON.
//
// Ferrobase mapping: `RouteTable::static_dir_with_index_fallback("", dir, true)`
// mounts the same root catch-all (`GET /` + `GET /{*path}`); specific custom
// routes and the built-in API routes take precedence over the wildcard, exactly
// like Echo's static handler added last. `os.DirFS` becomes a plain directory
// (the doc note on `static_files` records that embedded assets are materialized
// to a directory).
//
// deferred: none — the SPA shell, deep links, real assets, MIME types and the
// sibling JSON route are all observable.

use super::*;

async fn go_hello() -> Response {
    Response::json(json!({ "message": "Hello world from Go!" }))
}

#[tokio::test]
async fn rt_014_root_spa_static_fallback_with_a_sibling_json_route() {
    let mut test = RouteTest::boot().await;
    let public = static_tree(
        test.test_app(),
        "spa",
        &[
            (
                "index.html",
                "<!doctype html><html><body><div id=\"app\">spa shell</div></body></html>",
            ),
            ("assets/app.js", "console.log(\"spa\");\n"),
        ],
    );

    test.start(move |table| {
        // `apis.Static(os.DirFS(publicDir), indexFallback=true)` at the root.
        table.static_dir_with_index_fallback("", public, true);
        // The Go route declared next to the static catch-all.
        table.get("/api/go-hello", go_hello);
    })
    .await;

    // The root renders `index.html`.
    let reply = test.get("/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("spa shell"));
    assert!(
        reply
            .header("content-type")
            .is_some_and(|value| value.starts_with("text/html")),
        "the shell is HTML"
    );

    // A real asset is served with its content type (not the shell).
    let reply = test.get("/assets/app.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(reply.text(), "console.log(\"spa\");\n");

    // `indexFallback=true`: a client-side deep link answers the shell.
    for path in ["/collections/abc", "/settings/deep/link"] {
        let reply = test.get(path).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.text());
        assert!(
            reply.text().contains("spa shell"),
            "{path} must answer the SPA shell"
        );
    }

    // `/index.html` canonicalizes to the directory form.
    let reply = test.get("/index.html").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/"));

    // A specific route still wins over the root wildcard.
    let reply = test.get("/api/go-hello").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["message"], "Hello world from Go!");

    // The built-in API surface is not swallowed by the root static catch-all.
    let reply = test.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["code"], 200);

    test.shutdown().await;
}
