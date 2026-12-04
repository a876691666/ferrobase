//! End-to-end smoke tests for the testkit helpers themselves.
//!
//! These are intentionally small: the crate's consumers exercise the real
//! product contract; here we only prove the setup/teardown and assertions do
//! what they claim.

use axum::http::{HeaderMap, Method, StatusCode};
use ferrobase_testkit::{
    Fixture, Reply, TempDir, TestApp, TestServer, assert_envelope, assert_json_eq,
    assert_no_open_write_txn, json_pointer_diff,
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
    assert_envelope(&reply, 404, "File not found.");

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
    assert_envelope(&reply, 400, "Bad.");
}

/// Builds a `Reply` around a JSON body (no headers) for assertion tests.
fn reply_with(status: u16, body: &str) -> Reply {
    Reply {
        status: StatusCode::from_u16(status).expect("valid status"),
        headers: HeaderMap::new(),
        body: body.as_bytes().to_vec(),
    }
}

#[test]
fn reply_assertions_chain_over_the_contract() {
    let reply = reply_with(
        400,
        r#"{"status":400,"message":"Failed to authenticate.","data":{"email":{"code":"validation_invalid_email","message":"Invalid email."}}}"#,
    );
    reply
        .assert_envelope(400, "Failed to authenticate.")
        .assert_field_error("email", "validation_invalid_email")
        .assert_no_token();
}

#[test]
fn subset_data_allows_extra_keys() {
    let reply = reply_with(200, r#"{"status":200,"data":{"title":"x","extra":1}}"#);
    reply.assert_ok().assert_data(json!({ "title": "x" }));
}

#[test]
#[should_panic(expected = "/data/title")]
fn subset_data_mismatch_reports_the_pointer() {
    let reply = reply_with(200, r#"{"status":200,"data":{"title":"y"}}"#);
    reply.assert_ok().assert_data(json!({ "title": "x" }));
}

#[test]
fn header_assertion_reads_the_wire_value() {
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/json".parse().expect("header"));
    let reply = Reply {
        status: StatusCode::OK,
        headers,
        body: br#"{"status":200,"data":{}}"#.to_vec(),
    };
    reply.assert_header("content-type", "application/json");
}

#[tokio::test]
async fn fixture_with_hooks_registers_before_bootstrap() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let setup_calls = Arc::clone(&calls);
    let fixture = Fixture::with_hooks(move |hooks| {
        hooks.on_bootstrap.bind(move |_| {
            setup_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
    })
    .await
    .expect("fixture boots");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the setup hook must fire during bootstrap, not after it"
    );
    drop(fixture);
}

#[test]
fn reply_assertions_accept_a_null_token() {
    reply_with(200, r#"{"status":200,"data":{},"token":null}"#).assert_no_token();
}

#[test]
#[should_panic(expected = "unexpected envelope message")]
fn envelope_mismatch_reports_the_message() {
    reply_with(400, r#"{"status":400,"message":"A","data":{}}"#).assert_envelope(400, "B");
}

#[test]
#[should_panic(expected = "envelope data must be a JSON object")]
fn envelope_requires_a_data_object() {
    reply_with(200, r#"{"status":200,"message":"OK","data":[]}"#).assert_envelope(200, "OK");
}

#[test]
#[should_panic(expected = "expected field error")]
fn field_error_reports_the_missing_field() {
    reply_with(400, r#"{"status":400,"message":"Bad.","data":{}}"#)
        .assert_field_error("email", "validation_invalid_email");
}

#[test]
#[should_panic(expected = "must not carry a token")]
fn no_token_rejects_a_present_token() {
    reply_with(200, r#"{"status":200,"data":{},"token":"abc"}"#).assert_no_token();
}

#[test]
#[should_panic(expected = "unexpected content-type header")]
fn header_mismatch_reports_the_header() {
    reply_with(200, r#"{"status":200,"data":{}}"#).assert_header("content-type", "text/plain");
}

#[test]
#[should_panic(expected = "unexpected HTTP status")]
fn status_mismatch_reports_the_body() {
    reply_with(404, "nope").assert_status(200);
}

#[tokio::test]
async fn fixture_with_hooks_runs_a_record_handler_through_the_fixture() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    use ferrobase_core::ChainEvent;

    let fixture = Fixture::with_hooks(move |hooks| {
        hooks
            .on_record_create
            .bind(ferrobase_core::hook!(|event| [seen] {
                seen.fetch_add(1, Ordering::SeqCst);
                event.next().await
            }));
    })
    .await
    .expect("fixture");
    let context = fixture
        .collection("posts", |fields| {
            fields.text("title").required();
        })
        .run()
        .await
        .expect("fixture");

    let reply = context
        .app
        .oneshot(
            Method::POST,
            "/api/collections/posts/records",
            Some(json!({"title": "x"})),
            HeaderMap::new(),
        )
        .await;
    reply.assert_ok();
    assert!(
        calls.load(Ordering::SeqCst) >= 1,
        "the with_hooks record handler must run for a fixture-created record"
    );
}

#[tokio::test]
async fn fixture_with_hooks_keeps_registration_order() {
    use std::sync::{Arc, Mutex};

    let order = Arc::new(Mutex::new(Vec::new()));
    let first = Arc::clone(&order);
    let second = Arc::clone(&order);
    use ferrobase_core::ChainEvent;

    let fixture = Fixture::with_hooks(move |hooks| {
        hooks
            .on_record_create
            .bind(ferrobase_core::hook!(|event| [first] {
                first.lock().unwrap().push("first");
                event.next().await
            }));
        hooks
            .on_record_create
            .bind(ferrobase_core::hook!(|event| [second] {
                second.lock().unwrap().push("second");
                event.next().await
            }));
    })
    .await
    .expect("fixture");
    let context = fixture
        .collection("posts", |fields| {
            fields.text("title").required();
        })
        .run()
        .await
        .expect("fixture");

    context
        .app
        .oneshot(
            Method::POST,
            "/api/collections/posts/records",
            Some(json!({"title": "x"})),
            HeaderMap::new(),
        )
        .await
        .assert_ok();

    let order = order.lock().unwrap();
    assert!(
        order.len() >= 2,
        "both with_hooks handlers must run, got {order:?}"
    );
    assert_eq!(
        &order[..2],
        &["first", "second"],
        "handlers run in registration order"
    );
}
