// id: spec-collection-008
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L164-L164
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:164
// go: `OnCollectionAfterUpdateSuccess` fires after the collection row and the
//     synchronized record table were committed and the collection cache was
//     reloaded. Extensions use it to rebuild derived state (indexes, generated
//     types) from the committed schema.
//
// Design intent: a type generator re-reads the schema the app serves. The
// scenario adds a field, then asserts the hook fired once and that
// `app.collection(name)` — the cache, not the database — already exposes the
// new field inside the handler.

use std::sync::Arc;

use ferrobase_schema::Field;
use serde_json::json;

use super::{Corpus, Log, read_collection, take};
use crate::create_base;

const COLLECTION: &str = "pcc8_posts";

#[tokio::test]
async fn spec_collections_008() {
    // (committed name, cache already exposes the new field)
    let seen: Log<(String, bool)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_after_update_success.bind(move |event| {
            let name = event.collection.name.clone();
            let app = event.app.as_ref().and_then(|handle| handle.upgrade());
            let log = Arc::clone(&log);
            Box::pin(async move {
                let cached = app
                    .as_ref()
                    .and_then(|app| app.collection(&name))
                    .is_some_and(|collection| collection.field("body").is_some());
                log.lock()
                    .expect("collection after-update log")
                    .push((name, cached));
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, COLLECTION, vec![Field::text("title")]).await;

    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"fields": [
                {"name": "title", "type": "text"},
                {"name": "body", "type": "text"},
            ]}),
        )
        .await;
    assert_eq!(reply.status, 200, "add field: {}", reply.text());
    assert_eq!(
        reply.json()["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .filter(|field| field["name"] == "body")
            .count(),
        1
    );

    let stored = read_collection(&corpus, COLLECTION).await;
    assert!(
        stored["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "body"),
        "{stored}"
    );

    let seen = take(&seen);
    assert_eq!(seen.len(), 1, "one after-update event: {seen:?}");
    assert_eq!(seen[0].0, COLLECTION);
    assert!(
        seen[0].1,
        "the cache the hook reads already carries the committed schema"
    );
}
