// id: spec-collection-013
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L254-L254
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:254
// go: `OnCollectionAfterDeleteError` fires when a collection delete failed —
//     before or inside the drop — and carries the attempted collection, the
//     delete action and the original error. Handler errors are logged only.
//
// Design intent: a cleanup extension learns about a failed drop so it can keep
// its side resources. The scenario injects the failure at the execute stage
// (Ferrobase exposes no filesystem-drop seam), asserts the hook fires once with
// the attempted name and a non-empty error, that the collection and its table
// survive, and that a later successful delete of another collection does not
// fire it again.
//
// Mapping note: PocketBase's example failure is a table-sync/drop error. The
// substitute here is a handler abort at the same stage (`on_collection_delete_
// execute`), which is the observable equivalent: the drop never runs and the
// after-delete-error slot renders the original failure.

use std::sync::Arc;

use ferrobase_core::Error;
use ferrobase_schema::Field;
use serde_json::json;

use super::spec_collections_support::table_present;
use super::{Corpus, Log, take};
use crate::create_base;

#[tokio::test]
async fn spec_collections_013() {
    // (attempted name, action, error message)
    let seen: Log<(String, String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_delete_execute.bind(move |event| {
            let name = event.collection.name.clone();
            Box::pin(async move {
                if name == "pcc13_guarded" {
                    // A simulated drop failure at the execute stage.
                    return Err(Error::api(400, "Simulated drop failure.", json!({})));
                }
                Ok(())
            })
        });
        hooks.on_collection_after_delete_error.bind(move |event| {
            let entry = (
                event.collection.name.clone(),
                match event.action {
                    ferrobase_core::CollectionAction::Create => "create",
                    ferrobase_core::CollectionAction::Update => "update",
                    ferrobase_core::CollectionAction::Delete => "delete",
                }
                .to_owned(),
                event.message.clone(),
            );
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("collection after-delete-error log")
                    .push(entry);
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, "pcc13_guarded", vec![Field::text("title")]).await;
    create_base(&corpus.app, "pcc13_free", vec![Field::text("title")]).await;

    let reply = corpus.delete("/api/collections/pcc13_guarded").await;
    assert_eq!(reply.status, 400, "failed delete: {}", reply.text());
    assert_eq!(reply.json()["message"], "Simulated drop failure.");

    let seen_after_failure = take(&seen);
    assert_eq!(seen_after_failure.len(), 1, "{seen_after_failure:?}");
    assert_eq!(seen_after_failure[0].0, "pcc13_guarded");
    assert_eq!(seen_after_failure[0].1, "delete");
    assert!(
        !seen_after_failure[0].2.is_empty(),
        "the hook carries the original failure text"
    );

    // Failure preserved the configuration and the physical table.
    let reply = corpus.get("/api/collections/pcc13_guarded").await;
    assert_eq!(reply.status, 200, "the guarded collection still exists");
    assert!(corpus.app.app().collection("pcc13_guarded").is_some());
    assert!(table_present(corpus.app.app(), "pcc13_guarded").await);

    // A successful delete does not fire the error slot.
    let reply = corpus.delete("/api/collections/pcc13_free").await;
    assert_eq!(reply.status, 204, "successful delete: {}", reply.text());
    assert_eq!(take(&seen).len(), 1, "errors only fire for failures");
}
