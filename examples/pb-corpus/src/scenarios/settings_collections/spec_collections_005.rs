// id: spec-collection-005
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L110-L110
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:110
// go: `OnCollectionAfterCreateError` fires for every failed create — a validation
//     rejection, a hook abort or a persistence failure — and carries the
//     attempted collection and the original error. A handler cannot mask the
//     original failure (its own error is logged only).
//
// Design intent: an operator-facing alert extension records failed schema
// pushes. The scenario submits a duplicate name (the simplest validation
// rejection), asserts the hook fires once with a non-empty message and the
// create action, that the API still returns its `400` validation envelope, and
// that the failure rolled back with no second `_collections` row.

use std::sync::Arc;

use ferrobase_schema::Field;
use serde_json::json;

use super::spec_collections_support::collection_rows;
use super::{Corpus, Log, take};
use crate::create_base;

#[tokio::test]
async fn spec_collections_005() {
    // (attempted name, action, error message)
    let seen: Log<(String, String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_after_create_error.bind(move |event| {
            let entry = (
                event.collection.name.clone(),
                match event.action {
                    ferrobase_core::CollectionAction::Create => "create",
                    ferrobase_core::CollectionAction::Update => "update",
                    ferrobase_core::CollectionAction::Delete => "delete",
                }
                .to_owned(),
                event.message.clone(),
            );
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("collection after-create-error log")
                    .push(entry);
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, "pcc5_dup", vec![Field::text("title")]).await;
    assert_eq!(
        collection_rows(corpus.app.app(), "pcc5_dup").await,
        1,
        "the baseline collection exists"
    );

    let reply = corpus
        .post(
            "/api/collections",
            json!({"name": "pcc5_dup", "type": "base", "fields": []}),
        )
        .await;
    assert_eq!(reply.status, 400, "duplicate create: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], "Failed to create collection.", "{body}");
    assert_eq!(
        body["data"]["name"]["code"], "validation_collection_name_exists",
        "the failure is the unique-name validation: {body}"
    );

    let seen = take(&seen);
    assert_eq!(seen.len(), 1, "one failure event: {seen:?}");
    assert_eq!(seen[0].0, "pcc5_dup");
    assert_eq!(seen[0].1, "create");
    assert!(
        !seen[0].2.is_empty(),
        "the event carries the original error text"
    );

    assert_eq!(
        collection_rows(corpus.app.app(), "pcc5_dup").await,
        1,
        "the failed create must not leave a second _collections row"
    );
}
