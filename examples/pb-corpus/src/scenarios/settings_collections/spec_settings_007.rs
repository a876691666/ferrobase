// id: spec-platform-settings-007
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/event_request.go#L40-L40
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/event_request.go:40
// go: `RequestEvent.RealIP` walks only the headers listed in
//     `settings.trustedProxy.headers` (taking the last occurrence of each),
//     splits the value on commas, keeps the rightmost valid IP by default and
//     the leftmost when `useLeftmostIP` is set, and otherwise falls back to the
//     connection address. The resolved IP is what the request log stores as
//     `data.userIP` and what rate limiting / superuser IP allowlists use.
//
// Design intent: behind a load balancer every logged request would otherwise
// carry the proxy's address. The scenario runs the real router over loopback,
// sends the `X-Forwarded-For` chain a proxy appends, and reads the resolved IP
// back from `/api/logs` (`data.userIP`) — first rightmost, then leftmost, then
// the connection address once the header is no longer trusted.

use std::time::Duration;

use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::json;

use super::Corpus;
use super::spec_settings_support::{auth_headers, start_server};

/// Sends one probe request with a forwarded chain and returns the resolved
/// `userIP` the request log recorded for it (`remoteIP` is always the peer).
async fn logged_remote_ip(
    server: &ferrobase_testkit::TestServer,
    token: &str,
    marker: &str,
    forwarded_for: Option<&str>,
) -> String {
    let mut headers = HeaderMap::new();
    if let Some(value) = forwarded_for {
        headers.insert(
            header::HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_str(value).expect("forwarded-for header"),
        );
    }
    let reply = server
        .request(
            Method::GET,
            &format!("/api/health?probe={marker}"),
            None,
            headers,
        )
        .await;
    assert_eq!(reply.status, 200, "probe request: {}", reply.text());

    for _ in 0..200 {
        server.flush_logs().await;
        let reply = server
            .request(
                Method::GET,
                "/api/logs?perPage=50",
                None,
                auth_headers(token),
            )
            .await;
        assert_eq!(reply.status, 200, "logs read: {}", reply.text());
        let body = reply.json();
        if let Some(item) = body["items"].as_array().and_then(|items| {
            items.iter().find(|item| {
                item["data"]["url"]
                    .as_str()
                    .is_some_and(|url| url.contains(marker))
            })
        }) {
            return item["data"]["userIP"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the request log never recorded the {marker:?} probe");
}

#[tokio::test]
async fn spec_platform_settings_007() {
    let corpus = Corpus::boot(|_| {}).await;
    let token = corpus.token().to_owned();
    let server = start_server(&corpus.app).await;

    // Only the configured header is trusted; the default is the rightmost IP
    // (the address the nearest proxy appended).
    let reply = corpus
        .patch(
            "/api/settings",
            json!({"trustedProxy": {"headers": ["X-Forwarded-For"]}}),
        )
        .await;
    assert_eq!(reply.status, 200, "trustedProxy PATCH: {}", reply.text());
    let remote_ip = logged_remote_ip(&server, &token, "rightmost", Some("9.9.9.9, 1.1.1.1")).await;
    assert_eq!(
        remote_ip, "1.1.1.1",
        "the rightmost forwarded address is the client by default"
    );

    // `useLeftmostIP` flips the walk to the first address in the chain.
    let reply = corpus
        .patch(
            "/api/settings",
            json!({"trustedProxy": {"useLeftmostIP": true}}),
        )
        .await;
    assert_eq!(reply.status, 200, "useLeftmostIP PATCH: {}", reply.text());
    let remote_ip = logged_remote_ip(&server, &token, "leftmost", Some("9.9.9.9, 1.1.1.1")).await;
    assert_eq!(
        remote_ip, "9.9.9.9",
        "useLeftmostIP selects the first address in the chain"
    );

    // Clearing the trusted list ignores the forwarded header entirely and the
    // connection address (the loopback peer) is used.
    let reply = corpus
        .patch("/api/settings", json!({"trustedProxy": {"headers": []}}))
        .await;
    assert_eq!(
        reply.status,
        200,
        "trustedProxy clear PATCH: {}",
        reply.text()
    );
    let remote_ip = logged_remote_ip(&server, &token, "peer", Some("9.9.9.9, 1.1.1.1")).await;
    assert_eq!(
        remote_ip, "127.0.0.1",
        "an unconfigured forwarded header is ignored"
    );

    server.shutdown().await;
}
