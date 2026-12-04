// id: spec-collection-011
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L218-L218
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:218
// go: `OnCollectionDeleteExecute` is the last gate before the table drop; by the
//     time it fires the reference-integrity check already passed, so a
//     collection another schema points at never reaches it.
//
// Design intent: a cleanup extension hooks the drop stage to release its own
// resources. The scenario pins the stage ordering — deleting a referenced
// collection is refused *before* this slot, deleting a free one reaches it with
// the collection still cached and then drops the table.
//
// Mapping note: Ferrobase's collection execute slots are plain triggers
// (mutation/abort), not `e.Next()`-gated chains, so the "call next or skip the
// drop" half of the Go contract is not observable here. The stage ordering and
// the abort path are; an abort is covered by spec-collection-013.

use std::sync::Arc;

use ferrobase_schema::Field;
use serde_json::json;

use super::spec_collections_support::table_present;
use super::{Corpus, Log, take};
use crate::create_base;

#[tokio::test]
async fn spec_collections_011() {
    // (collection name, still in the cache when the execute stage ran)
    let seen: Log<(String, bool)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_delete_execute.bind(move |event| {
            let name = event.collection.name.clone();
            let app = event.app.as_ref().and_then(|handle| handle.upgrade());
            let log = Arc::clone(&log);
            Box::pin(async move {
                let cached = app
                    .as_ref()
                    .is_some_and(|app| app.collection(&name).is_some());
                log.lock()
                    .expect("collection delete execute log")
                    .push((name, cached));
                Ok(())
            })
        });
    })
    .await;

    // A referenced collection: another schema points at it.
    let target = create_base(&corpus.app, "pcc11_target", vec![Field::text("title")]).await;
    let target_id = target.id.clone();
    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc11_ref",
                "type": "base",
                "fields": [{
                    "name": "parent",
                    "type": "relation",
                    "collectionId": target_id,
                    "maxSelect": 1,
                }],
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "create relation: {}", reply.text());

    let reply = corpus.delete("/api/collections/pcc11_target").await;
    assert_eq!(reply.status, 400, "referenced delete: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "Failed to delete collection probably due to existing reference in pcc11_ref."
    );
    assert!(
        table_present(corpus.app.app(), "pcc11_target").await,
        "the refused delete keeps the table"
    );
    assert!(
        take(&seen).is_empty(),
        "the reference check runs before the execute stage"
    );

    // A free collection reaches the execute stage and is dropped.
    create_base(&corpus.app, "pcc11_free", vec![Field::text("title")]).await;
    let reply = corpus.delete("/api/collections/pcc11_free").await;
    assert_eq!(reply.status, 204, "free delete: {}", reply.text());
    assert!(!table_present(corpus.app.app(), "pcc11_free").await);
    assert_eq!(
        take(&seen),
        vec![("pcc11_free".to_owned(), true)],
        "the execute stage sees the collection before the drop"
    );
}
