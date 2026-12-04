// id: spec-capi-004
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L132-L132
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:132
// go: `OnCollectionUpdateRequest` fires after the PATCH body was merged onto the
//     loaded collection and before it is validated/saved. A handler may rewrite
//     the submitted model and the rewrite is what gets persisted.
//
// Design intent: a compliance extension keeps record lists private. The
// scenario PATCHes `listRule` to the empty (public) value, the handler forces a
// non-empty rule back, and the scenario asserts the response and a later read
// both show the forced rule.

use std::sync::Arc;

use ferrobase_core::ChainEvent;

use ferrobase_schema::Field;
use serde_json::json;

use super::{Corpus, Log, read_collection, take};
use crate::create_base;

const COLLECTION: &str = "pcc17_posts";

#[tokio::test]
async fn spec_collections_017() {
    let seen: Log<String> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_update_request.bind(move |event| {
            let submitted = event
                .collection
                .as_ref()
                .and_then(|collection| collection.list_rule.clone())
                .unwrap_or_default();
            if let Some(collection) = event.collection.as_mut()
                && collection.name == COLLECTION
            {
                collection.list_rule = Some("id != ''".to_owned());
            }
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("collection update request log")
                    .push(submitted);
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, COLLECTION, vec![Field::text("title")]).await;
    assert_eq!(
        read_collection(&corpus, COLLECTION).await["listRule"],
        "",
        "the baseline rule is public"
    );

    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"listRule": ""}),
        )
        .await;
    assert_eq!(reply.status, 200, "update request: {}", reply.text());
    assert_eq!(
        reply.json()["listRule"],
        "id != ''",
        "the hook's rewrite is serialized back"
    );

    let stored = read_collection(&corpus, COLLECTION).await;
    assert_eq!(
        stored["listRule"], "id != ''",
        "the hook's rewrite is what was persisted: {stored}"
    );

    assert_eq!(
        take(&seen),
        vec![String::new()],
        "the hook saw the submitted public rule once"
    );
}
