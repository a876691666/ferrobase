// id: spec-platform-batch-002
// pb_ref: Batch rollback, config guard and per-item error envelope — apis/batch.go:180
// design intent: batch is disabled (or `maxRequests <= 0`) → `403`; more requests
// than `maxRequests` → `400`; any failing item rolls the whole transaction back
// and the error names the failing index via a nested `response`; the whole batch
// shares one all-or-nothing commit.
//
// 场景摘要：Second item violates a unique constraint → 400, no rows from the
// first item persisted, body.data has the failing request index and nested
// response; batch.enabled=false → 403; 51 requests with maxRequests=50 → 400.

use serde_json::json;

use super::{assert_envelope, configure_batch, count_rows, create_unique_collection, enable_batch};

fn create_request(title: &str) -> serde_json::Value {
    json!({
        "method": "POST",
        "url": "/api/collections/notes/records",
        "body": {"title": title},
    })
}

// id: spec-platform-batch-002
#[tokio::test]
async fn spec_files_012_batch_guards_config_and_rolls_back_the_failing_item() {
    let app = crate::boot().await;
    create_unique_collection(&app, "notes").await;

    // 1. The Ferrobase default is "batch disabled" → PocketBase's 403 guard.
    assert!(!app.app().settings().batch.enabled);
    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({"requests": [create_request("never")]}),
    )
    .await;
    assert_envelope(&reply, 403, "Batch requests are not allowed.");

    // 2. `maxRequests` caps the list before anything executes.
    configure_batch(&app, true, 50).await;
    let requests: Vec<serde_json::Value> = (0..51)
        .map(|index| create_request(&format!("title-{index}")))
        .collect();
    let reply = crate::post_json(&app, "/api/batch", json!({ "requests": requests })).await;
    assert_eq!(reply.status, 400, "limit response: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], json!("Invalid batch request data."));
    assert_eq!(
        body["data"]["requests"]["code"],
        json!("validation_length_too_long")
    );
    assert_eq!(body["data"]["requests"]["params"]["max"], json!(50));
    assert_eq!(count_rows(&app, "notes").await, 0);

    // 3. The second item violates the UNIQUE title; the first is rolled back.
    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({"requests": [create_request("dup"), create_request("dup")]}),
    )
    .await;
    assert_eq!(reply.status, 400, "rollback response: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], json!("Batch transaction failed."));
    assert!(
        body["data"]["requests"].get("0").is_none(),
        "the committed-then-rolled-back item is not reported: {body}"
    );
    assert_eq!(
        body["data"]["requests"]["1"]["code"],
        json!("batch_request_failed")
    );
    assert_eq!(
        body["data"]["requests"]["1"]["message"],
        json!("Batch request failed.")
    );
    let inner = &body["data"]["requests"]["1"]["response"];
    assert_eq!(inner["status"], json!(400));
    assert_eq!(inner["message"], json!("Failed to create record."));
    assert_eq!(
        inner["data"]["title"]["code"],
        json!("validation_not_unique")
    );
    assert_eq!(
        count_rows(&app, "notes").await,
        0,
        "the whole batch rolled back"
    );

    // 4. Two valid items commit together.
    enable_batch(&app).await;
    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({"requests": [create_request("one"), create_request("two")]}),
    )
    .await;
    assert_eq!(reply.status, 200, "commit response: {}", reply.text());
    assert_eq!(count_rows(&app, "notes").await, 2);
}
