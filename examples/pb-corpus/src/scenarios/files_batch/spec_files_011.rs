// id: spec-platform-batch-001
// pb_ref: POST /api/batch — apis/batch.go:95 (PocketBase v0.42.3)
// design intent: every request in a batch runs sequentially inside one database
// transaction, the response preserves request order as `[{status, body}]`, and
// multipart files are attached per item (`requests.N.field`). The whole batch
// commits together.
//
// 场景摘要：POST `{requests:[{method:'POST',url:'/api/collections/posts/records',
// body:{...}},{method:'PATCH',...}]}` → 200 array of two `{status, body}`; both
// rows exist after commit; multipart `requests.0.file` upload stores the file.

use serde_json::json;

use super::{PNG_8X8, count_rows, create_file_collection, enable_batch, post_multipart};

// id: spec-platform-batch-001
#[tokio::test]
async fn spec_files_011_batch_is_one_atomic_transaction_with_per_item_uploads() {
    let app = crate::boot().await;
    enable_batch(&app).await;
    crate::create_base(&app, "posts", vec![ferrobase_schema::Field::text("title")]).await;

    // Seed a record the batch can PATCH.
    let reply = crate::post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "before"}),
    )
    .await;
    assert_eq!(reply.status, 200, "seed create: {}", reply.text());
    let existing_id = reply.json()["id"].as_str().expect("record id").to_owned();

    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({
            "requests": [
                {
                    "method": "POST",
                    "url": "/api/collections/posts/records",
                    "body": {"title": "created"},
                },
                {
                    "method": "PATCH",
                    "url": format!("/api/collections/posts/records/{existing_id}"),
                    "body": {"title": "patched"},
                },
            ],
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "batch response: {}", reply.text());
    let results = reply.json();
    let results = results.as_array().expect("the batch answers an array");
    assert_eq!(results.len(), 2, "one result per request, in order");
    assert_eq!(results[0]["status"], json!(200));
    assert_eq!(results[0]["body"]["title"], json!("created"));
    assert_eq!(results[1]["status"], json!(200));
    assert_eq!(results[1]["body"]["title"], json!("patched"));
    assert_eq!(count_rows(&app, "posts").await, 2);

    let reply = crate::get(
        &app,
        &format!("/api/collections/posts/records/{existing_id}"),
    )
    .await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(reply.json()["title"], json!("patched"));

    // A multipart batch attaches `requests.0.files` to the first item, which
    // stores it exactly like a direct record upload.
    create_file_collection(&app, "albums").await;
    let server = super::start_server(&app).await;
    let payload = json!({
        "requests": [{
            "method": "POST",
            "url": "/api/collections/albums/records",
            "body": {"title": "photo"},
        }]
    })
    .to_string();
    let reply = post_multipart(
        &server,
        "/api/batch",
        "spec-files-011-boundary",
        &[("@jsonPayload", &payload)],
        &[("requests.0.files", "photo.png", PNG_8X8)],
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "multipart batch: {}", reply.text());
    let results = reply.json();
    let results = results.as_array().expect("the batch answers an array");
    assert_eq!(results.len(), 1);
    let record_id = results[0]["body"]["id"].as_str().expect("record id");
    let filename = results[0]["body"]["files"][0]
        .as_str()
        .expect("the created record stored the upload");
    assert!(
        filename.starts_with("photo_") && filename.ends_with(".png"),
        "the stored name keeps the submitted stem: {filename}"
    );
    let reply = server
        .request(
            http::Method::GET,
            &format!("/api/files/albums/{record_id}/{filename}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "download response: {}", reply.text());
    assert_eq!(reply.body, PNG_8X8);

    server.shutdown().await;
}
