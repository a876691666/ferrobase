// id: spec-collection-009
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L182-L182
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:182
// go: `OnCollectionAfterUpdateError` fires when an update failed — a validation
//     rejection, a hook abort or a table-sync failure — and carries the attempted
//     collection plus the original error. Handler errors are logged, never
//     allowed to mask the original failure.
//
// Design intent: an operator alerting extension notices a rejected rename. The
// scenario renames a collection onto an existing name (the update pipeline's
// uniqueness check rejects it), asserts the hook fires once with a non-empty
// error and that neither collection changed.

use std::sync::Arc;

use ferrobase_schema::Field;
use serde_json::json;

use super::{Corpus, Log, read_collection, take};
use crate::create_base;

#[tokio::test]
async fn spec_collections_009() {
    // (attempted name, action, error message)
    let seen: Log<(String, String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_after_update_error.bind(move |event| {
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
                    .expect("collection after-update-error log")
                    .push(entry);
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, "pcc9_alpha", vec![Field::text("title")]).await;
    create_base(&corpus.app, "pcc9_beta", vec![Field::text("title")]).await;

    let reply = corpus
        .patch("/api/collections/pcc9_alpha", json!({"name": "pcc9_beta"}))
        .await;
    assert_eq!(reply.status, 400, "colliding rename: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], "Failed to update collection.", "{body}");
    assert_eq!(
        body["data"]["name"]["code"], "validation_collection_name_exists",
        "{body}"
    );

    let seen = take(&seen);
    assert_eq!(seen.len(), 1, "one update-error event: {seen:?}");
    assert_eq!(seen[0].0, "pcc9_beta");
    assert_eq!(seen[0].1, "update");
    assert!(!seen[0].2.is_empty(), "the original error text is carried");

    // Nothing moved: the old name still serves the original schema.
    let alpha = read_collection(&corpus, "pcc9_alpha").await;
    assert_eq!(alpha["name"], "pcc9_alpha");
    assert!(corpus.app.app().collection("pcc9_beta").is_some());
    assert_eq!(
        corpus
            .app
            .app()
            .collection("pcc9_alpha")
            .expect("alpha cached")
            .fields
            .iter()
            .filter(|field| field.name == "title")
            .count(),
        1
    );
}
