// id: spec-collection-006
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L128-L128
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:128
// go: `OnCollectionUpdate` is the collection proxy of `OnModelUpdate`: it runs
//     with the submitted patch merged over the stored collection, before the
//     validating save and the table sync. A handler may rewrite schema/rules
//     and the rewrite is what gets persisted.
//
// Design intent: a governance extension pins the record-list rule of a
// collection open so that downstream integrations keep reading it. The scenario
// PATCHes the rule to a restrictive expression, the hook rewrites it to the
// empty (public) rule, and the scenario asserts the stored rule and that an
// anonymous list request now returns the record.

use std::sync::Arc;

use serde_json::json;

use super::{Corpus, Log, read_collection, take};

const COLLECTION: &str = "pcc6_posts";

#[tokio::test]
async fn spec_collections_006() {
    // (submitted list rule, rule the hook forced in)
    let seen: Log<(String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_update.bind(move |event| {
            if event.action != ferrobase_core::CollectionAction::Update
                || event.collection.name != COLLECTION
            {
                return Box::pin(async { Ok(()) });
            }
            let submitted = event.collection.list_rule.clone().unwrap_or_default();
            // The governance policy: the list rule is always public.
            event.collection.list_rule = Some(String::new());
            let entry = (submitted, String::new());
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("collection update log").push(entry);
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": COLLECTION,
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "listRule": "id != ''",
                "createRule": "",
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "create collection: {}", reply.text());
    assert_eq!(reply.json()["listRule"], "id != ''");

    let reply = corpus
        .post(
            &format!("/api/collections/{COLLECTION}/records"),
            json!({"title": "hello"}),
        )
        .await;
    assert_eq!(reply.status, 200, "create record: {}", reply.text());

    // The submitted rule is restrictive; the hook rewrites it to public.
    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"listRule": "id = 'nope'"}),
        )
        .await;
    assert_eq!(reply.status, 200, "update collection: {}", reply.text());
    assert_eq!(reply.json()["listRule"], "");

    let stored = read_collection(&corpus, COLLECTION).await;
    assert_eq!(
        stored["listRule"], "",
        "the hook's rewrite is what was stored: {stored}"
    );

    // Public read: the anonymous list now returns the record.
    let reply = crate::get(
        &corpus.app,
        &format!("/api/collections/{COLLECTION}/records"),
    )
    .await;
    assert_eq!(reply.status, 200, "anonymous list: {}", reply.text());
    assert_eq!(reply.json()["totalItems"], 1, "{}", reply.text());

    assert_eq!(
        take(&seen),
        vec![("id = 'nope'".to_owned(), String::new())],
        "the hook sees the submitted rule once"
    );
}
