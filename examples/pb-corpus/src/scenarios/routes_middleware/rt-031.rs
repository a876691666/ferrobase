//! rt-031 — rate-limit a monitoring route with `Retry-After` (opensoho, AGPL).
//!
//! source: rubenbe/opensoho
//!         https://github.com/rubenbe/opensoho (AGPL-3.0-only, aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664)
//!         opensoho.go#L3626-L3649
//! go (behaviour summary only, AGPL): the monitoring route consults its limiter;
//!     an exhausted window answers `e.TooManyRequestsError` (429 with the
//!     PocketBase envelope) and sets a `Retry-After` header.
//!
//! Mapping: Ferrobase has no route-middleware rate-limit builder, so the
//! equivalent lives in the handler: a request counter allows the first call and
//! answers `ApiError::too_many_requests()` plus the `Retry-After` response header
//! for later calls within the window.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

// id: rt-031
#[tokio::test]
async fn rt_031_rate_limited_monitoring_route_sets_retry_after() {
    let mut test = RouteTest::boot().await;
    let hits = Arc::new(AtomicUsize::new(0));

    let monitor = {
        let hits = Arc::clone(&hits);
        move |_context: RouteContext| {
            let hits = Arc::clone(&hits);
            async move {
                let seen = hits.fetch_add(1, Ordering::SeqCst);
                if seen == 0 {
                    Response::json(json!({ "ok": true, "remaining": 0 }))
                } else {
                    Response::error(ApiError::too_many_requests()).header("Retry-After", "3")
                }
            }
        }
    };

    test.start(|table| {
        table.get("/api/monitor", monitor);
    })
    .await;

    let reply = test.get("/api/monitor").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["ok"], true);

    let reply = test.get("/api/monitor").await;
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(reply.header("retry-after"), Some("3"));
    assert_eq!(
        reply.json(),
        json!({
            "status": 429,
            "message": "Too Many Requests.",
            "data": {},
        })
    );

    test.shutdown().await;
}
