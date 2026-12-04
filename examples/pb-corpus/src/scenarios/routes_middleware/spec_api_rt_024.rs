// id: rt-024
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/middlewares_rate_limit.go#L178-L189
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
// pb_ref: apis/middlewares_rate_limit.go:178-189 (`key := e.RealIP()` ... `if
//         !rt.isAllowed(key) { return e.TooManyRequestsError(...) }`).
//
// design intent (from the PocketBase source): every rate-limit rule is a fixed
// window keyed by `RequestEvent.RealIP()` (the trusted-proxy-aware client IP,
// falling back to the socket address). A request whose key cannot be resolved is
// allowed and logged, not rejected. Exceeding the window answers PocketBase's
// `429 Too Many Requests.` envelope.
//
// Ferrobase mapping: `Route::rate_limit(max_requests, window)` applies the same
// fixed-window rule with `request_log::client_ip` (trusted proxies, then the
// socket address). The scenario throttles one custom route and proves a sibling
// route is unaffected.
//
// deferred: none — per-route rate limiting is fully observable.

use std::time::Duration;

use super::*;

async fn limited() -> &'static str {
    "limited-ok"
}

async fn unlimited() -> &'static str {
    "unlimited-ok"
}

#[tokio::test]
async fn rt_024_rate_limit_is_keyed_by_real_ip_and_answers_429() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table
            .get("/custom/limited", limited)
            .rate_limit(2, Duration::from_secs(60));
        table.get("/custom/unlimited", unlimited);
    })
    .await;

    // Two requests fit the window.
    for _ in 0..2 {
        let reply = test.get("/custom/limited").await;
        assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
        assert_eq!(reply.text(), "limited-ok");
    }

    // The third request from the same client (the loopback socket address) is
    // over the fixed window.
    let reply = test.get("/custom/limited").await;
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "body: {}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({"status": 429, "message": "Too Many Requests.", "data": {}}),
        "PocketBase's 429 envelope"
    );

    // The window is per rule/route, not global: a sibling route still answers.
    let reply = test.get("/custom/unlimited").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.text(), "unlimited-ok");

    test.shutdown().await;
}
