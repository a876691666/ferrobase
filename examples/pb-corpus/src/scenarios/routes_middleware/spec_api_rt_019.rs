// id: rt-019
// source: j-wil/pocket-nuxt
//         https://github.com/j-wil/pocket-nuxt/blob/f798c72481ce230ebb7264fe99ac1bdc1ba5967c/pocketbase/main.go#L13-L22
//         (Unlicense, f798c72481ce230ebb7264fe99ac1bdc1ba5967c)
// license: Unlicense, commit f798c72481ce230ebb7264fe99ac1bdc1ba5967c
// source api_generation: v0.22- (`//go:embed all:.output/public` + echo `MustSubFS`)
// pb_ref: pocketbase/main.go:13-22 (`//go:embed all:.output/public` + `var public
//         embed.FS` + `e.Router.GET("/*",
//         apis.StaticDirectoryHandler(echo.MustSubFS(public, ".output/public"),
//         true))`).
//
// design intent (from the PocketBase source, forwarded to the v0.42.3 API): the
// Nuxt build output is embedded in the Go binary and served from a sub-filesystem
// (`.output/public`) at the root, with the SPA index fallback. No file is read
// from disk at runtime; the embedded tree is the entire web surface next to the
// API.
//
// Ferrobase mapping: `static_files` has no `embed.FS` type; its module doc says
// embedded assets are materialized to a directory and mounted with
// `static_dir_with_index_fallback("", dir, true)` — the exact
// `MustSubFS(public, ".output/public")` shape. The scenario materializes the
// `.output/public` tree and asserts the same observable contract: nested build
// assets keep their MIME type, deep links answer the shell, and `/index.html`
// canonicalizes.
//
// deferred: the `embed.FS` packaging itself (a build-time artifact), recorded in
// the manifest note; the runtime serving contract is the one asserted here.

use std::path::PathBuf;

use super::*;

/// Writes the materialized `.output/public` tree and returns it.
fn write_nuxt_output(test: &TestApp) -> PathBuf {
    static_tree(
        test,
        ".output/public",
        &[
            (
                "index.html",
                "<!doctype html><html><body><div id=\"__nuxt\">nuxt shell</div></body></html>",
            ),
            ("favicon.ico", "\u{0}\u{0}\u{1}\u{0}"),
            ("_nuxt/entry.4f1c2a.js", "export const entry = 1;\n"),
            ("_nuxt/style.9b2d.css", ":root{--nuxt:1}\n"),
        ],
    )
}

#[tokio::test]
async fn rt_019_embedded_spa_output_is_served_from_the_root() {
    let mut test = RouteTest::boot().await;
    let output = write_nuxt_output(test.test_app());

    test.start(move |table| {
        // `echo.MustSubFS(public, ".output/public")` == mounting that directory.
        table.static_dir_with_index_fallback("", output, true);
    })
    .await;

    // Nested build assets are served with their own content type.
    let reply = test.get("/_nuxt/entry.4f1c2a.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(reply.text(), "export const entry = 1;\n");

    let reply = test.get("/_nuxt/style.9b2d.css").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header("content-type"),
        Some("text/css; charset=utf-8")
    );

    let reply = test.get("/favicon.ico").await;
    assert_eq!(reply.status, StatusCode::OK);

    // The root and any client-side route render the shell.
    for path in ["/", "/collections", "/collections/abc/records?id=1"] {
        let reply = test.get(path).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.text());
        assert!(
            reply.text().contains("nuxt shell"),
            "{path} must answer the embedded shell"
        );
    }

    // `.../index.html` is canonicalized to the directory form.
    let reply = test.get("/index.html").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/"));

    test.shutdown().await;
}
