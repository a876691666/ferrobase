// id: spec-batch-002
// pb_ref: OnBatchRequest — apis/batch.go:155 (PocketBase v0.42.3)
// design intent: the whole batch runs in a single database transaction. Any
// failing sub-request aborts the run, the transaction rolls back every item
// that already executed, and the endpoint answers `400 Batch transaction failed.`
// with the failing index under `data.requests.<n>`. An extension bound to
// `OnBatchRequest` must therefore treat the event's items and the final commit
// as all-or-nothing.
//
// 场景摘要：构造 2 条子请求其中第 2 条必然失败，断言 400、错误消息含 batch
// transaction 失败、第 1 条也没有落库（整批回滚）；两条都合法时断言 200 且两条
// 都落库。

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{count_rows, create_unique_collection, enable_batch};

// id: spec-batch-002
#[tokio::test]
async fn spec_files_005_batch_rolls_back_every_item_on_the_first_failure() {
    let triggers = Arc::new(Mutex::new(Vec::<usize>::new()));
    let log = Arc::clone(&triggers);
    let app = crate::boot_with(move |hooks| {
        hooks.on_batch_request.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("batch hook log").push(event.items.len());
                event.next().await
            })
        });
    })
    .await;

    enable_batch(&app).await;
    create_unique_collection(&app, "notes").await;

    // 1. The second create duplicates the first: the first insert is rolled
    //    back and the indexed nested envelope names the failing item.
    let duplicate = json!({
        "method": "POST",
        "url": "/api/collections/notes/records",
        "body": {"title": "dup"},
    });
    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({ "requests": [duplicate.clone(), duplicate] }),
    )
    .await;
    assert_eq!(reply.status, 400, "rollback response: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], json!("Batch transaction failed."));
    assert_eq!(
        body["data"]["requests"]["1"]["code"],
        json!("batch_request_failed"),
        "the nested error names the failing index"
    );
    let inner = &body["data"]["requests"]["1"]["response"];
    assert_eq!(inner["status"], json!(400));
    assert_eq!(inner["message"], json!("Failed to create record."));
    assert_eq!(
        inner["data"]["title"]["code"],
        json!("validation_not_unique"),
        "the nested envelope keeps the item's own validation error"
    );
    assert_eq!(
        count_rows(&app, "notes").await,
        0,
        "the earlier item disappeared with the rollback"
    );

    // 2. Two valid items commit together.
    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({
            "requests": [
                {"method": "POST", "url": "/api/collections/notes/records", "body": {"title": "one"}},
                {"method": "POST", "url": "/api/collections/notes/records", "body": {"title": "two"}},
            ],
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "commit response: {}", reply.text());
    let results = reply.json();
    let results = results.as_array().expect("the batch answers an array");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["body"]["title"], json!("one"));
    assert_eq!(results[1]["body"]["title"], json!("two"));
    assert_eq!(count_rows(&app, "notes").await, 2);

    let triggers = triggers.lock().expect("batch hook log").clone();
    assert_eq!(
        triggers,
        vec![2, 2],
        "the hook fires once per HTTP request, with the full item list"
    );
}
