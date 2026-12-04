//! rt-005 — log request latency with a route middleware (pb-ext).
//!
//! source: magooney-loon/pb-ext
//!         https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/cmd/server/routes.go#L99-L114
//!         (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
//! go: `requestLoggerMW` starts a timer, calls `e.Next()`, then logs the method,
//!     path and elapsed time; it is bound with `.BindFunc(requestLoggerMW)` on
//!     `GET /time` under the `/api/v2` prefix group.
//!
//! Mapping: `Route::layer` is the Ferrobase tower-layer hook for route
//! middleware, but `tower` is not a direct dependency of this corpus package, so
//! the same wrapper is written around the handler: the wrapper observes
//! method + path, awaits the next handler (the extension's `e.Next()`), and only
//! then records the elapsed time. The response is the handler's own JSON,
//! untouched.

use std::sync::Mutex;

use super::*;

type LatencyLog = Arc<Mutex<Vec<(String, String, u128)>>>;

/// The wrapped route, the extension's `timeHandler`.
async fn time_handler(_context: RouteContext) -> Response {
    Response::json(json!({
        "time": "2026-01-01T00:00:00Z",
        "zone": "UTC",
    }))
}

// id: rt-005
#[tokio::test]
async fn rt_005_route_middleware_records_method_path_and_latency() {
    let mut test = RouteTest::boot().await;
    let log: LatencyLog = Arc::default();

    let time_route = {
        let log = Arc::clone(&log);
        move |context: RouteContext| {
            let log = Arc::clone(&log);
            async move {
                // start := time.Now()
                let started = std::time::Instant::now();
                let method = context.method().to_string();
                let path = context.path().to_owned();
                // err := e.Next()
                let response = time_handler(context).await;
                // log.Printf("[v2] %s %s — %s", ...)
                log.lock().expect("latency log").push((
                    method,
                    path,
                    started.elapsed().as_millis(),
                ));
                response
            }
        }
    };

    test.start(|table| {
        table.group("/api/v2").get("/time", time_route);
    })
    .await;

    let reply = test.get("/api/v2/time").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["zone"], "UTC");

    let entries = log.lock().expect("latency log").clone();
    assert_eq!(entries.len(), 1, "one middleware entry per request");
    assert_eq!(entries[0].0, "GET");
    assert_eq!(entries[0].1, "/api/v2/time");
    // The elapsed time is recorded after `e.Next()`, like `time.Since(start)`.
    assert!(entries[0].2 < 10_000, "latency is a millisecond count");

    test.shutdown().await;
}
