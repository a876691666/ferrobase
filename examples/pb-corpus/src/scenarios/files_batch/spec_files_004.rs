// id: spec-batch-001
// pb_ref: OnBatchRequest — apis/batch.go:155 (PocketBase v0.42.3)
// design intent: `POST /api/batch` parses and validates every sub-request
// (including staged uploads) and then fires `OnBatchRequest` with the whole
// `event.Batch` slice. The handler may rewrite, reorder, add or drop items, and
// the resulting slice is what the transaction executes. The response order
// follows the executed items.
//
// 场景摘要：POST /api/batch（2 个 create 子请求）断言 200 且返回 2 个结果；在
// hook 里把 `event.batch` 截断为 1 条断言响应只有 1 个结果、库中只多了 1 行。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{count_rows, enable_batch};

fn create_request(title: &str) -> serde_json::Value {
    json!({
        "method": "POST",
        "url": "/api/collections/posts/records",
        "body": {"title": title},
    })
}

// id: spec-batch-001
#[tokio::test]
async fn spec_files_004_batch_hook_truncates_the_executed_items() {
    let observed: Arc<Mutex<Vec<String>>> = Arc::default();
    let truncate = Arc::new(AtomicBool::new(true));
    let log = Arc::clone(&observed);
    let should_truncate = Arc::clone(&truncate);
    let app = crate::boot_with(move |hooks| {
        hooks.on_batch_request.bind(move |event| {
            let log = Arc::clone(&log);
            let should_truncate = Arc::clone(&should_truncate);
            Box::pin(async move {
                let urls: Vec<String> = event
                    .items
                    .iter()
                    .map(|item| format!("{} {}", item.method, item.url))
                    .collect();
                log.lock()
                    .expect("batch hook log")
                    .push(format!("items={} urls={urls:?}", event.items.len()));
                if should_truncate.load(Ordering::SeqCst) {
                    // PocketBase's `event.Batch` is mutable: the list left here
                    // is what the transaction runs.
                    event.items.truncate(1);
                }
                event.next().await
            })
        });
    })
    .await;

    enable_batch(&app).await;
    crate::create_base(&app, "posts", vec![ferrobase_schema::Field::text("title")]).await;

    // 1. The hook drops the second item: one result, one row.
    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({
            "requests": [create_request("first"), create_request("dropped")],
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "batch response: {}", reply.text());
    let results = reply.json();
    let results = results.as_array().expect("the batch answers an array");
    assert_eq!(
        results.len(),
        1,
        "only the surviving item is executed and reported"
    );
    assert_eq!(results[0]["status"], json!(200));
    assert_eq!(results[0]["body"]["title"], json!("first"));
    assert_eq!(
        count_rows(&app, "posts").await,
        1,
        "the dropped item never ran"
    );

    // 2. Without the truncation both items run, in request order.
    truncate.store(false, Ordering::SeqCst);
    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({
            "requests": [create_request("committed-one"), create_request("committed-two")],
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "batch response: {}", reply.text());
    let results = reply.json();
    let results = results.as_array().expect("the batch answers an array");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["status"], json!(200));
    assert_eq!(results[0]["body"]["title"], json!("committed-one"));
    assert_eq!(results[1]["status"], json!(200));
    assert_eq!(results[1]["body"]["title"], json!("committed-two"));
    assert_eq!(count_rows(&app, "posts").await, 3);

    let log = observed.lock().expect("batch hook log").clone();
    assert_eq!(log.len(), 2, "one hook trigger per batch request");
    assert_eq!(
        log[0],
        r#"items=2 urls=["POST /api/collections/posts/records", "POST /api/collections/posts/records"]"#
    );
    assert_eq!(log[1], log[0], "the handler can observe both items");
}
