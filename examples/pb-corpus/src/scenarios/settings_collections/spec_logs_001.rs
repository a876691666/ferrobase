// id: spec-platform-logs-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/logs.go#L30-L30
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/logs.go:30
// go: `GET /api/logs` reads the auxiliary database with the standard
//     paging/filter contract: `id`, `created`, `level`, `message`, `data` and
//     `data.<path>` JSON paths are filterable; the response is the usual
//     `{items, page, perPage, totalItems, totalPages}` envelope. It is
//     superuser-only and does not log itself.
//
// Design intent: operators triage a failing request from the request log. The
// scenario makes a real failing request through the loopback router, flushes
// the asynchronous request-log writer and reads the entry back — including the
// level filter and the `data.status` JSON-path filter.

use std::time::Duration;

use http::Method;

use super::Corpus;
use super::spec_settings_support::{auth_headers, start_server};

#[tokio::test]
async fn spec_platform_logs_001() {
    let corpus = Corpus::boot(|_| {}).await;

    // Guest: the endpoint is superuser-only.
    let reply = crate::get(&corpus.app, "/api/logs").await;
    assert_eq!(reply.status, 401, "guest logs GET: {}", reply.text());

    let token = corpus.token().to_owned();
    let server = start_server(&corpus.app).await;

    // One failing request (404) and one accepted request (200) are logged.
    let reply = server
        .request(Method::GET, "/api/nope", None, http::HeaderMap::new())
        .await;
    assert_eq!(reply.status, 404, "failing probe: {}", reply.text());
    let reply = server
        .request(Method::GET, "/api/health", None, http::HeaderMap::new())
        .await;
    assert_eq!(reply.status, 200, "successful probe: {}", reply.text());

    // Wait for the async writer to persist the entries, then read the list.
    let mut entry = None;
    for _ in 0..200 {
        server.flush_logs().await;
        let reply = server
            .request(
                Method::GET,
                "/api/logs?perPage=100",
                None,
                auth_headers(&token),
            )
            .await;
        assert_eq!(reply.status, 200, "logs list: {}", reply.text());
        let body = reply.json();
        assert_eq!(body["page"], 1);
        assert_eq!(body["perPage"], 100);
        entry = body["items"].as_array().and_then(|items| {
            items
                .iter()
                .find(|item| item["data"]["url"] == "/api/nope")
                .cloned()
        });
        if entry.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let entry = entry.expect("the failing request was written to the request log");
    assert_eq!(entry["level"], 8, "a >=400 status is logged at error level");
    assert_eq!(entry["message"], "GET /api/nope");
    assert_eq!(entry["data"]["method"], "GET");
    assert_eq!(entry["data"]["status"], 404);
    assert_eq!(entry["data"]["type"], "request");
    assert!(
        entry["id"].as_str().is_some_and(|id| id.starts_with('r')),
        "log ids keep PocketBase's `r<...>` shape: {entry}"
    );

    // `level>=8` narrows to the error rows and keeps the 404 (PocketBase log
    // levels are 0/4/8, not HTTP statuses).
    let reply = server
        .request(
            Method::GET,
            "/api/logs?filter=level%3E%3D8&perPage=100",
            None,
            auth_headers(&token),
        )
        .await;
    assert_eq!(reply.status, 200, "level filter: {}", reply.text());
    let body = reply.json();
    let items = body["items"].as_array().expect("filtered items");
    assert!(!items.is_empty(), "the error entry matches: {body}");
    assert!(
        items.iter().all(|item| item["level"].as_i64() >= Some(8)),
        "level>=8 only returns errors: {body}"
    );
    assert!(
        items
            .iter()
            .any(|item| item["data"]["status"] == 404 && item["data"]["url"] == "/api/nope"),
        "the failing request stays visible: {body}"
    );

    // `data.status=404` resolves through SQLite's JSON path.
    let reply = server
        .request(
            Method::GET,
            "/api/logs?filter=data.status%3D404&perPage=100",
            None,
            auth_headers(&token),
        )
        .await;
    assert_eq!(reply.status, 200, "data filter: {}", reply.text());
    let body = reply.json();
    let items = body["items"].as_array().expect("filtered items");
    assert!(
        items
            .iter()
            .any(|item| item["data"]["status"] == 404 && item["data"]["url"] == "/api/nope"),
        "the JSON-path filter finds the request: {body}"
    );
    assert!(
        items.iter().all(|item| item["data"]["status"] == 404),
        "only 404 rows match: {body}"
    );

    server.shutdown().await;
}
