// id: spec-platform-health-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/health.go#L18
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/health.go:18 (`GET /api/health` → `e.JSON(200, map[string]any{
//         "code": 200, "message": "API is healthy.", "data": healthData(e)})`).
//
// design intent (from the PocketBase source): the liveness probe is
// unauthenticated and returns the **same** `{code,message,data}` wrapper as the
// rest of the API, so SDKs can poll it without credentials and without a
// special case. For a guest, `data` is the empty object — the diagnostics keys
// are only added for a superuser token (see `spec-platform-health-002`).
//
// Ferrobase mapping: `ferrobase_api::router::health` — the built-in
// `/api/health` dispatcher. Note the envelope key here is `code`, not the
// error envelope's `status`: that asymmetry is PocketBase's own, and the
// `health_dispatch` method switch reproduces Go's behavior of answering
// unsupported methods with the generic 404 (not axum's 405 + `Allow`).

use super::*;

// id: spec-platform-health-001
#[tokio::test]
async fn spec_platform_health_001_public_liveness_probe_returns_the_health_envelope() {
    let mut test = RouteTest::boot().await;
    test.start(|_| {}).await;

    let reply = test.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("application/json"),
        "the probe is JSON so SDKs can parse it"
    );
    assert_eq!(
        reply.json(),
        json!({
            "code": 200,
            "message": "API is healthy.",
            "data": {},
        }),
        "the guest probe is the stable envelope with an empty data object"
    );
    assert!(
        !reply.body.is_empty(),
        "the liveness probe must carry a body, not just a status"
    );

    // PocketBase's router falls through to the generic 404 for unsupported
    // methods; it must not answer 405 with an `Allow` header.
    let reply = test
        .send(Method::POST, "/api/health", Some(json!({})), &[])
        .await;
    assert_eq!(
        reply.status,
        StatusCode::NOT_FOUND,
        "POST /api/health must be the 404 envelope, not 405: {}",
        reply.text()
    );
    assert!(
        reply.header("allow").is_none(),
        "PocketBase's dispatcher never emits Allow for this route"
    );
    assert_eq!(
        reply.json(),
        json!({
            "status": 404,
            "message": "The requested resource wasn't found.",
            "data": {},
        })
    );

    test.shutdown().await;
}
