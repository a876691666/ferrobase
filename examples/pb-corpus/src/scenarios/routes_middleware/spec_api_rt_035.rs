// id: rt-035
// source: pocketonehq/pocketone
//         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/pages/pages.go#L97-L106
//         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// license: MIT, commit 66e478fac0cc847d05b7ba9c0d5144f033e88096
// pb_ref: ext/pages/pages.go:97-106 (`p.router = se.Router;
//         se.Router.Bind(&hook.Handler[...]{Id: MiddlewareID, Priority:
//         MiddlewarePriority, Func: p.serve})`).
//
// design intent (from the PocketBase source): the page renderer binds one
// middleware on the root router at the extension's priority. The middleware
// looks the request path up in the extension's page registry and either serves
// the rendered HTML directly (short-circuit) or calls `e.Next()`. Because it is
// a root middleware it runs before the route table, so a registered API route
// with the same path would never run for a page path.
//
// Ferrobase mapping: `RouteTable::bind_func` is the root `Bind`. The middleware
// returns `Response::bytes(OK, "text/html", page)` for a known page (without
// calling `event.next()`) and continues otherwise. The scenario proves both the
// short-circuit and that non-page routes still reach the real router.
//
// deferred: none — middleware short-circuit vs. pass-through is observable.

use super::*;

/// The extension's page registry.
fn page(path: &str) -> Option<&'static str> {
    match path {
        "/" => Some("<!doctype html><html><body><h1>home page</h1></body></html>"),
        "/about" => Some("<!doctype html><html><body><h1>about page</h1></body></html>"),
        "/blog/hello" => Some("<!doctype html><html><body><h1>blog post</h1></body></html>"),
        _ => None,
    }
}

async fn route_handler_that_must_not_run() -> &'static str {
    "route-handler-ran"
}

#[tokio::test]
async fn rt_035_page_middleware_serves_registered_pages_before_routes() {
    let mut test = RouteTest::boot().await;

    test.start(move |table| {
        table.bind_func(|event| async move {
            // `p.serve` only handles GET page paths.
            if event.method() == Method::GET
                && let Some(html) = page(event.path())
            {
                return Response::bytes(StatusCode::OK, "text/html; charset=utf-8", html)
                    .into_axum();
            }
            event.next().await
        });
        // Same path as a page: the root middleware wins, the handler is dead
        // code for `/about`.
        table.get("/about", route_handler_that_must_not_run);
    })
    .await;

    for (path, marker) in [
        ("/", "home page"),
        ("/about", "about page"),
        ("/blog/hello", "blog post"),
    ] {
        let reply = test.get(path).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.text());
        assert!(
            reply.text().contains(marker),
            "{path} must be served by the page middleware: {}",
            reply.text()
        );
        assert!(
            !reply.text().contains("route-handler-ran"),
            "{path} must short-circuit before the route handler"
        );
        assert_eq!(
            reply.header("content-type"),
            Some("text/html; charset=utf-8")
        );
    }

    // Every other path passes through to the real router.
    let reply = test.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["code"], 200);

    let reply = test.get("/missing-page").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    test.shutdown().await;
}
