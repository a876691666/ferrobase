//! files-003 — observe and mutate batch requests.
//!
//! source: pocketbase/pocketbase
//!         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/batch.go#L151-L167
//!         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//!         api_generation: v0.23+
//! go: `POST /api/batch` binds the parsed sub-requests onto `OnBatchRequest`
//!     before the transaction runs:
//!
//!     event := new(core.BatchRequestEvent)
//!     event.Batch = form.Requests
//!     return e.App.OnBatchRequest().Trigger(event, func(e *core.BatchRequestEvent) error {
//!         bp := batchProcessor{app: e.App, baseEvent: e.RequestEvent, ...}
//!         if err := bp.Process(e.Batch, txTimeout); err != nil {
//!             return firstApiError(err, e.BadRequestError("Batch transaction failed.", err))
//!         }
//!         return e.JSON(http.StatusOK, bp.results)
//!     })
//!
//! rust: `event.items` is the mutable batch list (`event.Batch`). A handler may
//!     rewrite a method/url/body/header, reorder or drop items, and may replace
//!     the bytes of `item.uploads` — the scenario rewrites the JSON body, drops
//!     the second item and stages replacement bytes for the uploaded file while
//!     asserting the multipart field is preserved. The rewritten list is what
//!     the transaction executes, so the observable result is one record whose
//!     file contains the replacement bytes.

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use http::Method;
use serde_json::{Value, json};

use super::{count_rows, create_file_collection, enable_batch, post_multipart, start_server};

// id: files-003
#[tokio::test]
async fn files_003_batch_hook_rewrites_items_and_upload_bytes() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&log);
    let app = crate::boot_with(move |hooks| {
        hooks.on_batch_request.bind(move |event| {
            let sink = Arc::clone(&sink);
            Box::pin(async move {
                // Observe the parsed sub-requests and the `e.Request` snapshot
                // (including the staged uploads keyed by their multipart field).
                let request = event.request.as_ref();
                let staged = request
                    .as_ref()
                    .map(|request| request.find_uploaded_files("files").len())
                    .unwrap_or(0);
                sink.lock().expect("batch log").push(format!(
                    "request {} {} items={} staged={staged}",
                    request.map(|request| request.method()).unwrap_or_default(),
                    request.map(|request| request.path()).unwrap_or_default(),
                    event.items.len(),
                ));
                for item in &event.items {
                    let body = item
                        .body
                        .as_ref()
                        .map(|body| Value::Object(body.clone()).to_string())
                        .unwrap_or_else(|| "null".to_owned());
                    sink.lock()
                        .expect("batch log")
                        .push(format!("item {} {} body={body}", item.method, item.url));
                }

                // PocketBase's `event.Batch` is mutable: drop the second item...
                event.items.truncate(1);

                let item = &mut event.items[0];
                // ...rewrite the JSON body the sub-request submits...
                if let Some(body) = item.body.as_mut() {
                    body.insert("title".to_owned(), json!("rewritten"));
                }
                // ...and replace the uploaded bytes. `set_bytes` keeps the
                // descriptor's field/name, so the sub-request still targets the
                // same multipart upload slot.
                for upload in &mut item.uploads {
                    let field = upload.field.clone();
                    let name = upload.name.clone();
                    upload
                        .set_bytes(b"rewritten bytes")
                        .expect("stage the replacement upload bytes");
                    assert_eq!(
                        upload.field, field,
                        "rewriting the bytes must preserve the multipart field"
                    );
                    assert_eq!(
                        upload.name, name,
                        "rewriting the bytes must preserve the submitted name"
                    );
                    sink.lock().expect("batch log").push(format!(
                        "upload field={:?} name={name} size={}",
                        upload.field, upload.size
                    ));
                }

                // The transaction/sub-request run is the chain's terminal
                // default; without `next()` no item would execute.
                event.next().await
            })
        });
    })
    .await;

    enable_batch(&app).await;
    create_file_collection(&app, "uploads").await;
    let server = start_server(&app).await;

    let payload = json!({
        "requests": [
            {
                "method": "POST",
                "url": "/api/collections/uploads/records",
                "body": {"title": "original"},
            },
            {
                "method": "POST",
                "url": "/api/collections/uploads/records",
                "body": {"title": "dropped"},
            },
        ]
    })
    .to_string();

    let reply = post_multipart(
        &server,
        "/api/batch",
        "files-003-boundary",
        &[("@jsonPayload", &payload)],
        &[("requests.0.files", "photo.txt", b"original bytes")],
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "batch response: {}", reply.text());

    let results = reply.json();
    let results = results.as_array().expect("the batch answers an array");
    assert_eq!(
        results.len(),
        1,
        "the hook dropped the second item before execution"
    );
    assert_eq!(results[0]["status"], json!(200));
    assert_eq!(
        results[0]["body"]["title"],
        json!("rewritten"),
        "the rewritten body is what the sub-request created"
    );
    let record_id = results[0]["body"]["id"].as_str().expect("record id");
    let filename = results[0]["body"]["files"][0]
        .as_str()
        .expect("the created record stored the upload");
    assert!(
        filename.starts_with("photo_") && filename.ends_with(".txt"),
        "the stored name keeps the submitted file name: {filename}"
    );

    // The replacement bytes are what was stored and served.
    let reply = server
        .request(
            Method::GET,
            &format!("/api/files/uploads/{record_id}/{filename}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "download: {}", reply.text());
    assert_eq!(reply.body, b"rewritten bytes");

    // Exactly one row: the dropped item never ran.
    assert_eq!(count_rows(&app, "uploads").await, 1);

    let log = log.lock().expect("batch log").clone();
    assert_eq!(log[0], "request POST /api/batch items=2 staged=1");
    assert!(log[1].contains("POST /api/collections/uploads/records"));
    assert!(log[1].contains(r#""title":"original""#));
    assert!(
        log[2].contains("POST /api/collections/uploads/records")
            && log[2].contains(r#""title":"dropped""#),
        "the second item is observed before the hook drops it: {}",
        log[2]
    );
    assert!(
        log[3].contains("field=Some(\"files\")")
            && log[3].contains("size=15")
            && log[3].contains("photo_"),
        "the staged descriptor keeps its multipart field through the rewrite: {}",
        log[3]
    );

    server.shutdown().await;
}
