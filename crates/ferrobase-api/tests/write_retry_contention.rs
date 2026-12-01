//! End-to-end HTTP contention tests for PocketBase's busy/locked retry (W26).
//!
//! Each test bootstraps the real router against a temporary `data.db`, then
//! opens a *second* SQLite connection and holds a write transaction
//! (`BEGIN IMMEDIATE`) while an HTTP request runs. The application database is
//! opened with a deliberately short `busy_timeout` so SQLite itself gives up
//! immediately and the request has to rely on the application-level
//! `execLockRetry` schedule (`ferrobase_db::lock_retry_delay`, 12 attempts,
//! 100 ms -> 1 s) to succeed.
//!
//! Covered:
//!
//! * a transient external lock: `POST .../records` succeeds after the retry
//!   loop bridges the lock window and the record is inserted exactly once;
//! * a persistent external lock: the same write exhausts the retry budget and
//!   returns PocketBase's `{"data":{},"message":"Failed to create record.",
//!   "status":400}` envelope, leaving no row behind;
//! * a non-record read path (`auth-with-password`'s auth lookup plus the
//!   `_authOrigins` side row) while an external writer holds the lock.
//!
//! WAL note: SQLite readers are not blocked by a writer, so the read half
//! proves the read path stays live during external contention; the write half
//! is what exercises the retry loop against a real `SQLITE_BUSY`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::router;
use ferrobase_core::{App, Config};
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use tower::ServiceExt;

/// Lock wait used by the application during these tests.
///
/// Production uses PocketBase's fixed 10 s; lowering it makes the
/// application-level retry observable instead of hiding it behind SQLite's own
/// blocking wait.
const TEST_BUSY_TIMEOUT: Duration = Duration::from_millis(20);
/// How long the external writer keeps its transaction open for the transient
/// cases. Longer than the first SQLite lock attempt (20 ms) and shorter than
/// the retry budget (12 attempts, ~7.4 s of backoff).
const TRANSIENT_LOCK: Duration = Duration::from_millis(300);
/// Upper bound for a request that must eventually be answered.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const RECORDS_PATH: &str = "/api/collections/items/records";

fn unique_dir(label: &str) -> PathBuf {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-w26-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

/// Bootstraps an app with a public `items` base collection and an `accounts`
/// auth collection, returning the router and the `data.db` path.
async fn test_router(label: &str) -> (Router, PathBuf) {
    let dir = unique_dir(label);
    let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true)
        .with_db_busy_timeout(TEST_BUSY_TIMEOUT);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");

    let mut items = Collection::new_base("items");
    items.add_field(Field::text("title"));
    // Public collection: the contention tests do not need an auth token.
    items.list_rule = Some(String::new());
    items.create_rule = Some(String::new());
    app.save_collection(&mut items, None)
        .await
        .expect("save items collection");

    let mut accounts = Collection::new_auth("accounts");
    accounts.list_rule = Some(String::new());
    // Programmatic collection creation does not inject the `created`/`updated`
    // autodate fields that the dashboard/system migrations normally send.
    accounts.ensure_timestamps();
    if let Ok(options) = accounts.options.as_auth_mut() {
        options.auth_rule = Some(String::new());
    }
    app.save_collection(&mut accounts, None)
        .await
        .expect("save accounts collection");

    let db_path = dir.join("data.db");
    (router(Arc::new(app)), db_path)
}

/// Opens a competing connection and takes SQLite's write lock.
fn begin_external_write_lock(path: &Path) -> Connection {
    let connection = Connection::open(path).expect("open external connection");
    connection
        .busy_timeout(Duration::from_millis(0))
        .expect("external busy timeout");
    connection
        .execute_batch("BEGIN IMMEDIATE")
        .expect("external writer takes the lock");
    connection
}

async fn send_json(router: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build request");
    let response = router.clone().oneshot(request).await.expect("send request");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json response")
    };
    (status, value)
}

async fn send_get(router: &Router, path: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .body(Body::empty())
        .expect("build request");
    let response = router.clone().oneshot(request).await.expect("send request");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json response")
    };
    (status, value)
}

fn count_rows(path: &Path, table: &str) -> i64 {
    let connection = Connection::open(path).expect("count connection");
    connection
        .query_row(&format!("SELECT COUNT(*) FROM `{table}`"), [], |row| {
            row.get(0)
        })
        .expect("count rows")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_create_succeeds_after_transient_external_write_lock() {
    let (router, db_path) = test_router("transient-write").await;
    let holder = begin_external_write_lock(&db_path);

    // Start the request while the external writer owns the lock, then release
    // it in the middle of the retry window.
    let router_for_request = router.clone();
    let request = tokio::spawn(async move {
        send_json(
            &router_for_request,
            RECORDS_PATH,
            json!({"title": "retried"}),
        )
        .await
    });
    tokio::time::sleep(TRANSIENT_LOCK).await;
    holder
        .execute_batch("COMMIT")
        .expect("external writer releases the lock");

    let (status, body) = tokio::time::timeout(REQUEST_TIMEOUT, request)
        .await
        .expect("request finishes after the lock is released")
        .expect("request task");
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(body["title"], json!("retried"));
    assert_eq!(
        count_rows(&db_path, "items"),
        1,
        "a retried create must insert exactly once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_create_returns_pb_failure_envelope_under_persistent_lock() {
    let (router, db_path) = test_router("persistent-write").await;
    let holder = begin_external_write_lock(&db_path);

    let (status, body) = tokio::time::timeout(
        REQUEST_TIMEOUT,
        send_json(&router, RECORDS_PATH, json!({"title": "blocked"})),
    )
    .await
    .expect("request exhausts the retry budget");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
    assert_eq!(body["status"], json!(400));
    assert_eq!(body["message"], json!("Failed to create record."));
    assert_eq!(body["data"], json!({}));

    holder
        .execute_batch("ROLLBACK")
        .expect("external writer releases the lock");
    assert_eq!(
        count_rows(&db_path, "items"),
        0,
        "an exhausted retry must not leave a partial write"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_and_auth_side_writes_survive_external_contention() {
    let (router, db_path) = test_router("transient-read").await;

    // Seed an auth record and commit it before taking the external lock, so
    // the concurrent auth lookup can see it.
    {
        let seed = Connection::open(&db_path).expect("seed connection");
        let password_hash = ferrobase_auth::password::hash_password_with_cost("Pass123456!", 4)
            .expect("hash password");
        seed.execute(
            "INSERT INTO `accounts`
                (id, email, password, tokenKey, verified, emailVisibility, created, updated)
             VALUES ('acc_retry_1', 'lock@test.local', ?1, 'tokenkey_retry',
                     1, 0, '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
            [password_hash],
        )
        .expect("seed account");
    }

    let holder = begin_external_write_lock(&db_path);

    let router_for_request = router.clone();
    let request = tokio::spawn(async move {
        send_json(
            &router_for_request,
            "/api/collections/accounts/auth-with-password",
            json!({"identity": "lock@test.local", "password": "Pass123456!"}),
        )
        .await
    });
    tokio::time::sleep(TRANSIENT_LOCK).await;
    let (status, body) = tokio::time::timeout(REQUEST_TIMEOUT, send_get(&router, RECORDS_PATH))
        .await
        .expect("collection list read is not blocked by the external writer");
    assert_eq!(status, StatusCode::OK, "{body:?}");
    holder
        .execute_batch("COMMIT")
        .expect("external writer releases the lock");

    let (status, body) = tokio::time::timeout(REQUEST_TIMEOUT, request)
        .await
        .expect("auth request finishes")
        .expect("auth task");
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert!(
        body["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "auth lookup must return a token: {body:?}"
    );
    assert_eq!(
        count_rows(&db_path, "_authOrigins"),
        1,
        "the auth side row is written once after the retry"
    );
}
