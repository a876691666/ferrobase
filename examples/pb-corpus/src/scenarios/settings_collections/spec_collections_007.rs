// id: spec-collection-007
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L146-L146
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:146
// go: `OnCollectionUpdateExecute` runs after the update passed validation and
//     before the schema diff is applied to the record table. It is the last
//     place to refuse a dangerous change: a handler error aborts the update and
//     the old schema stays in place.
//
// Design intent: a data-safety extension refuses updates that drop a named
// field, because the column and its data would be lost. The scenario removes
// the field (blocked, `400`, old schema intact) and then renames the collection
// without touching the fields (allowed, `200`).

use std::sync::Arc;

use ferrobase_core::Error;
use ferrobase_schema::Field;
use serde_json::json;

use super::{Corpus, Log, read_collection, take};
use crate::create_base;

const COLLECTION: &str = "pcc7_posts";

#[tokio::test]
async fn spec_collections_007() {
    // (action, collection name, field names when the execute stage ran)
    let seen: Log<(String, String, Vec<String>)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_update_execute.bind(move |event| {
            let names: Vec<String> = event
                .collection
                .fields
                .iter()
                .map(|field| field.name.clone())
                .collect();
            let entry = (
                match event.action {
                    ferrobase_core::CollectionAction::Create => "create",
                    ferrobase_core::CollectionAction::Update => "update",
                    ferrobase_core::CollectionAction::Delete => "delete",
                }
                .to_owned(),
                event.collection.name.clone(),
                names.clone(),
            );
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("collection update execute log")
                    .push(entry);
                if !names.contains(&"subtitle".to_owned()) {
                    return Err(Error::api(
                        400,
                        "Dropping the subtitle field is forbidden.",
                        json!({}),
                    ));
                }
                Ok(())
            })
        });
    })
    .await;

    create_base(
        &corpus.app,
        COLLECTION,
        vec![Field::text("title"), Field::text("subtitle")],
    )
    .await;

    // Dropping a field is refused before the table sync.
    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"fields": [{"name": "title", "type": "text"}]}),
        )
        .await;
    assert_eq!(reply.status, 400, "field drop: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "Dropping the subtitle field is forbidden."
    );
    let stored = read_collection(&corpus, COLLECTION).await;
    assert!(
        stored["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "subtitle"),
        "the refused update leaves the schema untouched: {stored}"
    );

    // A rename that keeps the fields is allowed.
    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"name": "pcc7_renamed"}),
        )
        .await;
    assert_eq!(reply.status, 200, "rename: {}", reply.text());
    assert_eq!(reply.json()["name"], "pcc7_renamed");
    let renamed = read_collection(&corpus, "pcc7_renamed").await;
    assert!(
        renamed["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "subtitle"),
        "the allowed rename keeps the schema: {renamed}"
    );

    let seen = take(&seen);
    assert_eq!(
        seen.len(),
        2,
        "one execute stage per update attempt: {seen:?}"
    );
    assert_eq!(seen[0].0, "update");
    assert!(!seen[0].2.contains(&"subtitle".to_owned()));
    assert!(seen[1].2.contains(&"subtitle".to_owned()));
    assert_eq!(seen[1].1, "pcc7_renamed");
}
