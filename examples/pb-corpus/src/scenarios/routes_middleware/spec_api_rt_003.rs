// id: rt-003
// source: magooney-loon/pb-ext
//         https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/core/server/server.go#L190-L214
//         (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// license: MIT, commit a70d3f1d0bf95f6a35934f228cfc092e51835b83
// pb_ref: core/server/server.go:190-214 (`e.Router.BindFunc(func(c
//         *core.RequestEvent) error { ...; err := c.Next(); ... })`).
//
// design intent (from the PocketBase source): a middleware bound on the root
// router runs before *every* route (the built-in API surface included, because
// PocketBase binds it on the shared root router). It observes the request
// before `c.Next()`, then the response status and the elapsed time after it.
//
// Ferrobase mapping: `RouteTable::bind_func` installs the same global
// request-level middleware; registration order is execution order and the first
// middleware is the outermost one. The scenario records `(method, path,
// status)` for a built-in route (`/api/health`), a custom route and the router
// fallback, which is the observable contract the extension tracks.
//
// deferred: none — the global middleware surface is fully observable.

use std::sync::{Arc, Mutex};

use super::*;

/// One recorded request: `(method, path, response status)`.
type Metrics = Arc<Mutex<Vec<(String, String, u16)>>>;

async fn ping() -> &'static str {
    "pong"
}

#[tokio::test]
async fn rt_003_global_middleware_collects_request_metrics() {
    let mut test = RouteTest::boot().await;
    let metrics: Metrics = Arc::default();
    let sink = Arc::clone(&metrics);

    test.start_with(move |builder| {
        builder.route_table().bind_func(move |event| {
            let sink = Arc::clone(&sink);
            let method = event.method().to_string();
            let path = event.path().to_owned();
            async move {
                // The extension increments its counters before `c.Next()`.
                let started = std::time::Instant::now();
                let response = event.next().await;
                let elapsed = started.elapsed();
                assert!(elapsed.as_secs() < 10, "the middleware wraps the handler");
                sink.lock()
                    .expect("metrics log")
                    .push((method, path, response.status().as_u16()));
                response
            }
        });
        builder.route_table().get("/custom/ping", ping);
    })
    .await;

    // A built-in route: PocketBase's root router wraps it too.
    let reply = test.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["code"], 200);

    let reply = test.get("/custom/ping").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "pong");

    // The router fallback is still wrapped (there is no route handler).
    let reply = test.get("/definitely/missing").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    let entries = metrics.lock().expect("metrics log").clone();
    assert_eq!(
        entries.len(),
        3,
        "one metrics entry per request: {entries:?}"
    );
    assert_eq!(entries[0].0, "GET");
    assert_eq!(entries[0].1, "/api/health");
    assert_eq!(entries[0].2, 200);
    assert_eq!(entries[1].1, "/custom/ping");
    assert_eq!(entries[1].2, 200);
    assert_eq!(entries[2].1, "/definitely/missing");
    assert_eq!(entries[2].2, 404);

    test.shutdown().await;
}
