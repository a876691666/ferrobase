//! files-004 — run a whole batch in one transaction.
//!
//! source: pocketbase/pocketbase
//!         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/batch.go#L193-L212
//!         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//!         api_generation: v0.23+
//! go: every sub-request runs inside one `App.RunInTransaction`; the first
//!     failure stops the run and is reported under an indexed
//!     `batch_request_failed` entry, so the earlier items disappear with the
//!     rollback:
//!
//!     return p.app.RunInTransaction(func(txApp core.App) error {
//!         routine.FireAndForget(func() {
//!             err := p.process(txApp, batch, 0)
//!             if err != nil {
//!                 err = validation.Errors{
//!                     "requests": validation.Errors{
//!                         strconv.Itoa(p.failedIndex): &BatchResponseError{
//!                             code:    "batch_request_failed",
//!                             message: "Batch request failed.",
//!                             err:     router.ToApiError(err),
//!                         },
//!                     },
//!                 }
//!             }
//!     ...
//!
//! rust: `RunInTransaction` maps to `App::transaction`; `/api/batch` opens one
//!     database transaction scope and runs every item on that connection, so
//!     the observable contract is the same: all-or-nothing plus the indexed
//!     error envelope. The scenario pins both directions — a failing item rolls
//!     back the creates before it, and a clean batch commits every item.

use ferrobase_schema::Collection;
use serde_json::{Value, json};

use super::{count_rows, enable_batch};

/// A public base collection whose `title` is required (the failing item).
async fn create_notes_collection(app: &ferrobase_testkit::TestApp) {
    let mut collection = Collection::new_base("notes");
    collection.add_field(ferrobase_schema::Field::text("title").with_required(true));
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the notes collection");
}

fn create_item(title: &str) -> Value {
    json!({
        "method": "POST",
        "url": "/api/collections/notes/records",
        "body": {"title": title},
    })
}

// id: files-004
#[tokio::test]
async fn files_004_batch_runs_in_one_transaction_and_reports_the_failed_index() {
    let app = crate::boot().await;
    enable_batch(&app).await;
    create_notes_collection(&app).await;

    // 1. A failing third item rolls the two earlier creates back.
    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({
            "requests": [
                create_item("first"),
                create_item("second"),
                // A missing required value makes the create item fail.
                {
                    "method": "POST",
                    "url": "/api/collections/notes/records",
                    "body": {},
                },
            ],
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "batch response: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], json!("Batch transaction failed."));
    assert!(
        body["data"]["requests"].get("0").is_none(),
        "items before the failure are not reported individually: {body}"
    );
    assert!(body["data"]["requests"].get("1").is_none());
    assert_eq!(
        body["data"]["requests"]["2"]["code"],
        json!("batch_request_failed")
    );
    assert_eq!(
        body["data"]["requests"]["2"]["message"],
        json!("Batch request failed.")
    );
    let inner = &body["data"]["requests"]["2"]["response"];
    assert_eq!(inner["status"], json!(400));
    assert_eq!(inner["message"], json!("Failed to create record."));
    assert_eq!(
        inner["data"]["title"]["code"],
        json!("validation_required"),
        "the indexed entry keeps the item's own envelope"
    );
    assert_eq!(
        count_rows(&app, "notes").await,
        0,
        "the whole batch rolled back: no partial write survives"
    );

    // 2. A clean batch commits every item and reports one result per request.
    let reply = crate::post_json(
        &app,
        "/api/batch",
        json!({
            "requests": [create_item("committed-one"), create_item("committed-two")],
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
    assert_eq!(count_rows(&app, "notes").await, 2);
}
