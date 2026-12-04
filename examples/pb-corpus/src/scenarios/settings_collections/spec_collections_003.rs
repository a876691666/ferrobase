// id: spec-collection-003
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L74-L74
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:74
// go: `OnCollectionCreateExecute` fires after the collection passed validation
//     and before the create SQL. The generated id and fields are already in
//     place, so a handler can finalize the schema; a field the validator would
//     reject never reaches this stage. Whatever the handler leaves in
//     `e.Collection` is what the table gets.
//
// Design intent: a policy extension tightens a field option at the last safe
// moment. The scenario flips `title.required` on in the execute hook and asserts
// both the persisted field and the physical `NOT NULL` column, and that an
// invalid field name is rejected *before* the hook runs.

use std::sync::Arc;

use serde_json::json;

use super::spec_collections_support::column_not_null;
use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_collections_003() {
    // (collection id, field names as validated when the execute stage ran)
    let seen: Log<(String, Vec<String>)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_create_execute.bind(move |event| {
            let entry = (
                event.collection.id.clone(),
                event
                    .collection
                    .fields
                    .iter()
                    .map(|field| field.name.clone())
                    .collect(),
            );
            // Final schema decision: the last stage before the DDL.
            let mut fields = std::mem::take(&mut event.collection.fields);
            for field in &mut fields {
                if field.name == "title" {
                    field.required = Some(true);
                }
            }
            event.collection.fields = fields;
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("collection execute log").push(entry);
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc3_posts",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "create collection: {}", reply.text());
    let created = reply.json();
    let title = created["fields"]
        .as_array()
        .expect("fields array")
        .iter()
        .find(|field| field["name"] == "title")
        .expect("title field");
    assert_eq!(
        title["required"], true,
        "the execute hook's option is what was persisted: {created}"
    );
    assert!(
        column_not_null(corpus.app.app(), "pcc3_posts", "title").await,
        "the physical column is NOT NULL after the execute-stage change"
    );

    // An invalid field name is rejected by validation, so the execute stage
    // never sees it (and no table is created).
    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc3_bad",
                "type": "base",
                "fields": [{"name": "bad name", "type": "text"}],
            }),
        )
        .await;
    assert_eq!(reply.status, 400, "invalid field name: {}", reply.text());

    let first = take(&seen);
    assert_eq!(
        first.len(),
        1,
        "the invalid schema never reached the execute stage: {seen:?}"
    );
    assert!(!first[0].0.is_empty(), "the generated collection id exists");
    assert!(first[0].1.contains(&"id".to_owned()));
    assert!(first[0].1.contains(&"title".to_owned()));

    // A second create proves the execute stage really did run for a valid one.
    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc3_other",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "second create: {}", reply.text());
    assert_eq!(take(&seen).len(), 2);
}
