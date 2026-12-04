// id: spec-collection-004
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L92-L92
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:92
// go: `OnCollectionAfterCreateSuccess` fires after the collection *and* its
//     record table were committed and the cache was refreshed. Extensions use
//     it to create indexes or record a migration, so the table must already be
//     queryable inside the handler.
//
// Design intent: a migration-log extension captures the committed collection id
// and asserts the table exists at callback time. The scenario pins the stage,
// the payload (non-empty generated id, matching name) and once-per-create
// cardinality.

use std::sync::Arc;

use serde_json::json;

use super::spec_collections_support::table_present;
use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_collections_004() {
    // (committed id, committed name, record table already present)
    let seen: Log<(String, String, bool)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_after_create_success.bind(move |event| {
            let id = event.collection.id.clone();
            let name = event.collection.name.clone();
            let app = event.app.as_ref().and_then(|handle| handle.upgrade());
            let log = Arc::clone(&log);
            Box::pin(async move {
                let present = match app {
                    Some(app) => table_present(&app, &name).await,
                    None => false,
                };
                log.lock()
                    .expect("collection after-create log")
                    .push((id, name, present));
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc4_widgets",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "create collection: {}", reply.text());
    let created = reply.json();
    let id = created["id"].as_str().expect("collection id").to_owned();

    let first = take(&seen);
    assert_eq!(first.len(), 1, "one after-create event, after commit");
    assert_eq!(first[0].0, id, "the event carries the committed id");
    assert_eq!(first[0].1, "pcc4_widgets");
    assert!(
        first[0].2,
        "the record table exists when the after-create-success hook runs"
    );

    // A later create fires again, once.
    let reply = corpus
        .post(
            "/api/collections",
            json!({"name": "pcc4_more", "type": "base", "fields": []}),
        )
        .await;
    assert_eq!(reply.status, 200, "second create: {}", reply.text());
    assert_eq!(take(&seen).len(), 2);
}
