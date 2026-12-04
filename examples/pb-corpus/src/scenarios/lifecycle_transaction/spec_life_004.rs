// id: spec-platform-sql-001
// pb_ref: POST /api/sql — apis/sql.go:27 (PocketBase v0.42.3)
// design intent: a superuser can run arbitrary SQLite through `POST /api/sql`.
// The wire shape is `{execTime, affectedRows, columns:[{name,type,nullable}],
// rows:[[...]]}`; every value is scanned through Go's `*string`, so integers
// and reals are JSON strings and SQL NULL is JSON null. Reads cap at 1000 rows
// and the submitted query at 5000 bytes; only a superuser reaches the executor.
//
// 场景摘要：`SELECT 1 AS a, NULL AS b` → 200、rows `[["1", null]]`、column a；
// 写语句 → affectedRows 且 rows/columns 为空；>5000 字节 → 400；普通用户 token
// → 403；无 token → 401。

use http::StatusCode;
use serde_json::json;

use crate::boot;
use crate::post_json;
use crate::scenarios::auth_family::{
    login_token, post_json_authorized, register_user, seed_superuser,
};

#[tokio::test]
async fn spec_life_004_api_sql_is_a_superuser_raw_sql_executor_with_go_wire_shape() {
    let app = boot().await;

    // Unauthenticated and non-superuser callers never reach the executor.
    let reply = post_json(&app, "/api/sql", json!({"query": "SELECT 1"})).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The request requires valid record authorization token.")
    );

    register_user(&app, "users", "plain@corpus.local", "plain-password").await;
    let user_token = login_token(&app, "users", "plain@corpus.local", "plain-password").await;
    let reply =
        post_json_authorized(&app, "/api/sql", json!({"query": "SELECT 1"}), &user_token).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The authorized record is not allowed to perform this action.")
    );

    seed_superuser(&app, "root@corpus.local", "secret123").await;
    let token = login_token(&app, "_superusers", "root@corpus.local", "secret123").await;

    // Read: the last statement's result set, stringified values, NULL as null.
    let reply = post_json_authorized(
        &app,
        "/api/sql",
        json!({"query": "SELECT 1 AS a, NULL AS b"}),
        &token,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["rows"], json!([["1", null]]));
    assert_eq!(body["columns"].as_array().map(Vec::len), Some(2));
    assert_eq!(body["columns"][0]["name"], json!("a"));
    assert!(
        body["columns"][0]["type"].is_string(),
        "the column carries the driver's declared type: {}",
        body["columns"][0]
    );
    assert_eq!(body["columns"][0]["nullable"], json!(true));
    assert!(
        body["execTime"].is_number(),
        "execTime is part of the envelope: {}",
        body["execTime"]
    );

    // Write: executed in one transaction, reports affectedRows, no result set.
    let reply = post_json_authorized(
        &app,
        "/api/sql",
        json!({
            "query": "CREATE TABLE spec_sql_probe (id INTEGER); \
                      INSERT INTO spec_sql_probe (id) VALUES (7)"
        }),
        &token,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["affectedRows"],
        json!(1),
        "sqlite3_changes after the last write"
    );
    assert_eq!(body["rows"], json!([]));
    assert_eq!(body["columns"], json!([]));
    let stored: i64 = app
        .app()
        .db()
        .with_conn(|conn| conn.query_row("SELECT id FROM spec_sql_probe", [], |row| row.get(0)))
        .await
        .expect("the write was committed");
    assert_eq!(stored, 7);

    // The 5000-byte validation limit is checked before execution.
    let long_query = format!("SELECT '{}'", "a".repeat(5000));
    assert!(long_query.len() > 5000);
    let reply =
        post_json_authorized(&app, "/api/sql", json!({ "query": long_query }), &token).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(
        reply.json()["data"]["query"]["code"],
        json!("validation_length_too_long")
    );
    assert_eq!(
        reply.json()["data"]["query"]["params"],
        json!({"max": 5000, "min": 0})
    );
}
