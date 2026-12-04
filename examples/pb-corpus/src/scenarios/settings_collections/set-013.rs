// id: set-013
// source: Vogeslu/pocketbase-ts-generator
//   https://github.com/Vogeslu/pocketbase-ts-generator/blob/768ccd7b773a11f1adf1c78ebcde17d5716e2b5d/pkg/pocketbase-ts-generator/hook.go#L26-L42
//   (MIT, 768ccd7b773a11f1adf1c78ebcde17d5716e2b5d)
// go:
//   app.OnCollectionAfterCreateSuccess().BindFunc(func(e *pbcore.CollectionEvent) error {
//       _ = processFileGeneration(app, generatorFlags)
//       return e.Next()
//   })
//   app.OnCollectionAfterUpdateSuccess().BindFunc(func(e *pbcore.CollectionEvent) error {
//       _ = processFileGeneration(app, generatorFlags)
//       return e.Next()
//   })
//   app.OnCollectionAfterDeleteSuccess().BindFunc(func(e *pbcore.CollectionEvent) error {
//       _ = processFileGeneration(app, generatorFlags)
//       return e.Next()
//   })
//
// Mapping: the three `OnCollectionAfter*Success` slots →
//   `hooks.on_collection_after_{create,update,delete}_success`. Ferrobase fires
//   them once per committed save/delete, after the cache was refreshed, which is
//   the property the type generator relies on: the handler re-reads the schema
//   (`app.Collections()`) and regenerates its files from the committed state.
//   The "write the generated files" work becomes a recorded side effect here;
//   the scenario asserts the stage, the order and the post-commit visibility.

use std::sync::Arc;

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{Corpus, Log, take};

/// One recorded after-success event: (action, collection name, visible through
/// the app after the write).
type Entry = (&'static str, String, bool);

#[tokio::test]
async fn collection_after_success_hooks_see_the_committed_schema() {
    let seen: Log<Entry> = Log::default();

    let create_log = Arc::clone(&seen);
    let update_log = Arc::clone(&seen);
    let delete_log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_after_create_success.bind(move |event| {
            let entry = record("create", event);
            let log = Arc::clone(&create_log);
            Box::pin(async move {
                log.lock().expect("collection after log").push(entry);
                event.next().await?;
                Ok(())
            })
        });
        hooks.on_collection_after_update_success.bind(move |event| {
            let entry = record("update", event);
            let log = Arc::clone(&update_log);
            Box::pin(async move {
                log.lock().expect("collection after log").push(entry);
                event.next().await?;
                Ok(())
            })
        });
        hooks.on_collection_after_delete_success.bind(move |event| {
            let entry = record("delete", event);
            let log = Arc::clone(&delete_log);
            Box::pin(async move {
                log.lock().expect("collection after log").push(entry);
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    // create
    let reply = corpus
        .post(
            "/api/collections",
            json!({"name": "set013_widgets", "type": "base", "fields": []}),
        )
        .await;
    assert_eq!(reply.status, 200, "create collection: {}", reply.text());
    assert_eq!(reply.json()["name"], "set013_widgets");

    // update
    let reply = corpus
        .patch("/api/collections/set013_widgets", json!({"listRule": ""}))
        .await;
    assert_eq!(reply.status, 200, "update collection: {}", reply.text());

    // delete
    let reply = corpus.delete("/api/collections/set013_widgets").await;
    assert_eq!(reply.status, 204, "delete collection: {}", reply.text());
    assert!(corpus.app.app().collection("set013_widgets").is_none());

    assert_eq!(
        take(&seen),
        vec![
            ("create", "set013_widgets".to_owned(), true),
            ("update", "set013_widgets".to_owned(), true),
            ("delete", "set013_widgets".to_owned(), false),
        ],
        "each after-success slot fires exactly once, in order, after the write \
         committed and the cache was refreshed"
    );
}

/// Captures the collection name and whether the app already serves it — the
/// after-success stage runs post-commit, so create/update are visible and the
/// deleted collection is gone.
fn record(action: &'static str, event: &mut ferrobase_core::CollectionEvent) -> Entry {
    let visible = event
        .app
        .as_ref()
        .and_then(|handle| handle.upgrade())
        .is_some_and(|app| app.collection(&event.collection.id).is_some());
    (action, event.collection.name.clone(), visible)
}
