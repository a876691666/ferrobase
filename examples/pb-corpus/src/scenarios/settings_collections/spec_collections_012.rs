// id: spec-collection-012
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L236-L236
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:236
// go: `OnCollectionAfterDeleteSuccess` fires once the collection row and its
//     record table were dropped and the cache was reloaded. Extensions clean up
//     their own side resources (files, search index entries) from the removed
//     collection's id.
//
// Design intent: a storage janitor deletes the collection's uploaded files in
// this stage. The scenario asserts the payload is the removed collection, that
// the app cache no longer knows it, and that the hook fires exactly once.

use std::sync::Arc;

use ferrobase_schema::Field;

use super::{Corpus, Log, take};
use crate::create_base;

#[tokio::test]
async fn spec_collections_012() {
    // (removed id, removed name, cache still knows it)
    let seen: Log<(String, String, bool)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_after_delete_success.bind(move |event| {
            let id = event.collection.id.clone();
            let name = event.collection.name.clone();
            let app = event.app.as_ref().and_then(|handle| handle.upgrade());
            let log = Arc::clone(&log);
            Box::pin(async move {
                let cached = app
                    .as_ref()
                    .is_some_and(|app| app.collection(&id).is_some());
                log.lock()
                    .expect("collection after-delete log")
                    .push((id, name, cached));
                Ok(())
            })
        });
    })
    .await;

    let collection = create_base(&corpus.app, "pcc12_posts", vec![Field::text("title")]).await;
    let id = collection.id.clone();

    let reply = corpus.delete("/api/collections/pcc12_posts").await;
    assert_eq!(reply.status, 204, "delete collection: {}", reply.text());
    assert!(
        corpus.app.app().collection("pcc12_posts").is_none(),
        "the deleted collection is out of the cache"
    );

    let seen = take(&seen);
    assert_eq!(seen.len(), 1, "one after-delete event: {seen:?}");
    assert_eq!(seen[0].0, id, "the event carries the removed id");
    assert_eq!(seen[0].1, "pcc12_posts");
    assert!(
        !seen[0].2,
        "the cache lookup already fails when the hook runs"
    );
}
