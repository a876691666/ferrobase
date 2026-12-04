// id: spec-capi-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L71-L71
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:71
// go: `OnCollectionViewRequest` fires after the addressed collection was loaded
//     and before it is serialized. A handler may replace `e.Collection` (for
//     example to redact an internal rule) and the replacement is what the client
//     receives; the stored row is untouched.
//
// Design intent: an API-gateway extension hides the real schema name from
// clients that only need its shape. The scenario rewrites the name in the view
// hook and asserts both the response override and the untouched stored
// collection.

use std::sync::Arc;

use ferrobase_core::ChainEvent;

use super::{Corpus, Log, take};
use crate::create_base;

const COLLECTION: &str = "pcc15_posts";

#[tokio::test]
async fn spec_collections_015() {
    let seen: Log<String> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_view_request.bind(move |event| {
            let original = event
                .collection
                .as_ref()
                .map(|collection| collection.name.clone())
                .unwrap_or_default();
            if let Some(collection) = event.collection.as_mut() {
                collection.name = "redacted_collection".to_owned();
            }
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("collection view log").push(original);
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    create_base(
        &corpus.app,
        COLLECTION,
        vec![ferrobase_schema::Field::text("title")],
    )
    .await;

    let reply = corpus.get(&format!("/api/collections/{COLLECTION}")).await;
    assert_eq!(reply.status, 200, "collection view: {}", reply.text());
    assert_eq!(
        reply.json()["name"],
        "redacted_collection",
        "the hook's replacement is what the client receives"
    );

    // The cache still serves the real name and schema. A follow-up API read
    // would route through this same hook, so the stored state is asserted
    // through the cache.
    let cached = corpus
        .app
        .app()
        .collection(COLLECTION)
        .expect("the stored collection is cached under its real name");
    assert_eq!(cached.name, COLLECTION);
    assert!(
        corpus.app.app().collection("redacted_collection").is_none(),
        "the override is response-only"
    );

    assert_eq!(take(&seen), vec![COLLECTION.to_owned()]);
}
