// id: spec-collection-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L56-L56
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:56
// go: `OnCollectionCreate` is the collection proxy of `OnModelCreate` (priority
//     `-99`). The default half runs after the hook: the submitted schema is
//     validated, the record table is created and the `_collections` row is
//     written. A handler that mutates `e.Collection` before `e.Next()` changes
//     what is persisted, and after `e.Next()` the table exists.
//
// Design intent: a schema-convention extension injects an audit field into
// every new collection. The scenario appends a field in `on_collection_create`
// and asserts it in the POST response, in a later GET and in the physical
// table, plus the `_collections` row the default half wrote.

use std::sync::Arc;

use ferrobase_schema::Field;
use serde_json::json;

use super::spec_collections_support::collection_rows;
use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_collections_002() {
    let seen: Log<(String, Vec<String>)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_create.bind(move |event| {
            // PocketBase's proxy mutation: what the default half sees.
            event
                .collection
                .add_field(Field::text("injected_by_create"));
            let entry = (
                event.collection.name.clone(),
                event
                    .collection
                    .fields
                    .iter()
                    .map(|field| field.name.clone())
                    .collect(),
            );
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("collection create log").push(entry);
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc2_posts",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "create collection: {}", reply.text());
    let created = reply.json();
    let names: Vec<&str> = created["fields"]
        .as_array()
        .expect("fields array")
        .iter()
        .filter_map(|field| field["name"].as_str())
        .collect();
    assert!(
        names.contains(&"injected_by_create"),
        "the hook's field is what the create persisted: {created}"
    );

    let name = created["name"].as_str().expect("collection name");
    let stored = super::read_collection(&corpus, name).await;
    assert!(
        stored["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "injected_by_create"),
        "a later read reports the injected field: {stored}"
    );

    assert_eq!(
        collection_rows(corpus.app.app(), name).await,
        1,
        "the default half wrote the _collections row"
    );
    assert!(
        corpus
            .app
            .app()
            .collection(name)
            .is_some_and(|collection| collection.field("injected_by_create").is_some())
    );

    let seen = take(&seen);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "pcc2_posts");
    assert!(
        seen[0].1.contains(&"title".to_owned()),
        "the submitted field plus the injected one: {:?}",
        seen[0].1
    );
}
