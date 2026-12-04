// id: spec-collection-010
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L200-L200
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:200
// go: `OnCollectionDelete` is the collection proxy of `OnModelDelete` and fires
//     at the start of `App.Delete(collection)`, before the reference integrity
//     check and before the table is dropped. A handler error aborts the delete
//     and the collection keeps existing.
//
// Design intent: a guardrail extension protects a well-known collection from
// accidental deletion. The scenario rejects the delete of one collection
// (`400`, still readable), then deletes another one (`204`, `GET` is `404`, the
// physical table is gone).

use std::sync::Arc;

use ferrobase_core::Error;
use ferrobase_schema::Field;
use serde_json::json;

use super::spec_collections_support::table_present;
use super::{Corpus, Log, take};
use crate::create_base;

#[tokio::test]
async fn spec_collections_010() {
    let seen: Log<(String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_delete.bind(move |event| {
            let name = event.collection.name.clone();
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("collection delete log").push((
                    match event.action {
                        ferrobase_core::CollectionAction::Create => "create",
                        ferrobase_core::CollectionAction::Update => "update",
                        ferrobase_core::CollectionAction::Delete => "delete",
                    }
                    .to_owned(),
                    name.clone(),
                ));
                if name == "pcc10_posts" {
                    return Err(Error::api(
                        400,
                        "The posts collection cannot be deleted.",
                        json!({}),
                    ));
                }
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, "pcc10_posts", vec![Field::text("title")]).await;
    create_base(&corpus.app, "pcc10_scratch", vec![Field::text("title")]).await;

    let reply = corpus.delete("/api/collections/pcc10_posts").await;
    assert_eq!(reply.status, 400, "protected delete: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "The posts collection cannot be deleted."
    );
    let reply = corpus.get("/api/collections/pcc10_posts").await;
    assert_eq!(reply.status, 200, "the protected collection still exists");
    assert!(table_present(corpus.app.app(), "pcc10_posts").await);

    let reply = corpus.delete("/api/collections/pcc10_scratch").await;
    assert_eq!(reply.status, 204, "allowed delete: {}", reply.text());
    let reply = corpus.get("/api/collections/pcc10_scratch").await;
    assert_eq!(reply.status, 404, "the deleted collection is gone");
    assert!(
        !table_present(corpus.app.app(), "pcc10_scratch").await,
        "the physical table was dropped"
    );

    assert_eq!(
        take(&seen),
        vec![
            ("delete".to_owned(), "pcc10_posts".to_owned()),
            ("delete".to_owned(), "pcc10_scratch".to_owned()),
        ],
        "the proxy fires for both deletes, before the drop"
    );
}
