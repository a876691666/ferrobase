//! End-to-end smoke tests for the testkit helpers themselves.
//!
//! These are intentionally small: the crate's consumers exercise the real
//! product contract; here we only prove the setup/teardown and assertions do
//! what they claim.

use axum::http::{HeaderMap, Method, StatusCode};
use ferrobase_testkit::{
    Reply, TempDir, TestApp, TestServer, assert_envelope, assert_json_eq, assert_no_open_write_txn,
    json_pointer_diff,
};
use serde_json::json;

#[tokio::test]
async fn oneshot_bootstraps_the_real_router() {
    let mut app = TestApp::new().await;
    app.events().assert_contains("on_bootstrap");

    let reply = app
        .oneshot(Method::GET, "/api/health", None, HeaderMap::new())
        .await;
    assert_eq!(reply.status, 200);
    let body = reply.json();
    assert_json_eq(&body["code"], &json!(200));
    assert_json_eq(&body["data"], &json!({}));
    assert_no_open_write_txn(app.app());
    assert!(
        app.shutdown().await,
        "the in-process writer must release the app"
    );
    app.events().assert_order(&["on_bootstrap", "on_terminate"]);
}

#[tokio::test]
async fn server_serves_the_real_router_and_shuts_down() {
    let mut app = TestApp::new().await;
    let server = TestServer::start(&app).await.expect("start test server");
    assert!(
        server.base_url().starts_with("http://127.0.0.1:"),
        "unexpected base URL {}",
        server.base_url()
    );

    let reply = server
        .request(Method::GET, "/api/nope", None, HeaderMap::new())
        .await;
    assert_envelope(&reply, 404, "File not found.", 404);

    server.shutdown().await;
    assert!(
        app.shutdown().await,
        "temp app must be uniquely owned after the server stopped"
    );
    app.events().assert_order(&["on_bootstrap", "on_terminate"]);
}

#[test]
fn temp_dir_raii_removes_the_directory() {
    let path = {
        let dir = TempDir::new("ferrobase-testkit-smoke").expect("create temp dir");
        let path = dir.path().to_path_buf();
        std::fs::write(dir.join("data.db"), b"not a database").expect("write marker");
        path
    };
    if std::env::var("FERROBASE_TESTKIT_KEEP").as_deref() == Ok("1") {
        return;
    }
    assert!(!path.exists(), "TempDir must be removed on drop");
}

#[test]
fn json_pointer_diff_is_actionable() {
    let actual = json!({"data": [{"id": "a"}, {"id": "wrong"}]});
    let expected = json!({"data": [{"id": "a"}, {"id": "b"}]});
    let diffs = json_pointer_diff(&actual, &expected);
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].pointer, "/data/1/id");
    assert_eq!(diffs[0].actual, "\"wrong\"");
}

#[test]
fn envelope_assertion_reports_the_body() {
    let reply = Reply {
        status: StatusCode::BAD_REQUEST,
        headers: HeaderMap::new(),
        body: br#"{"status":400,"message":"Bad.","data":{}}"#.to_vec(),
    };
    assert_envelope(&reply, 400, "Bad.", 400);
}
