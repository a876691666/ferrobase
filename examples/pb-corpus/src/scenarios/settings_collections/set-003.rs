// id: set-003
// source: pedrozadotdev/pocketblocks
//   https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L180-L186
//   (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go: AGPL source — behaviour summary only, never quoted code.
//   PocketBlocks binds `OnCollectionBeforeDeleteRequest` and inspects
//   `e.Collection.System`: when the addressed collection is a system collection
//   the handler answers `apis.NewBadRequestError(...)`, so the delete is aborted
//   before anything is dropped and the admin gets a `400`.
//
// v0.22- → v0.42.3 mapping:
//   `app.OnCollectionBeforeDeleteRequest().Add` → `hooks.on_collection_delete_request.bind`
//     (Ferrobase triggers it after the collection was resolved and before the
//     delete transaction — the same pre-delete stage).
//   `e.Collection` → `event.collection`.
//   `apis.NewBadRequestError(message, nil)` → `Error::api(400, message, json!({}))`.
//
// Deviation (documented, not silent): Ferrobase already refuses to delete a
// `system: true` collection one layer earlier (`collections.rs` answers
// `400 Failed to delete collection` *before* the request hook runs), so a
// scenario that deleted `_superusers` would observe the built-in guard rather
// than the hook. To keep the evidence about the hook itself, the runnable
// equivalent applies PocketBlocks' guard to a collection name the extension
// protects (a user collection), which is the case the hook is actually
// responsible for here.

use ferrobase_core::{ChainEvent, Error};
use ferrobase_schema::Field;
use serde_json::json;

use super::{Corpus, Log, take};
use crate::create_base;

const PROTECTED: &str = "set003_protected";

#[tokio::test]
async fn collection_delete_request_protects_a_named_collection() {
    // (collection name seen by the hook, target id, outcome)
    let seen: Log<String> = Log::default();
    let log = std::sync::Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_delete_request.bind(move |event| {
            let name = event
                .collection
                .as_ref()
                .map(|collection| collection.name.clone())
                .unwrap_or_default();
            let reject = name == PROTECTED;
            let log = std::sync::Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("collection delete log").push(name);
                if reject {
                    return Err(Error::api(
                        400,
                        "System collections cannot be deleted.",
                        json!({}),
                    ));
                }
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, PROTECTED, vec![Field::text("title")]).await;
    create_base(&corpus.app, "set003_free", vec![Field::text("title")]).await;

    // The protected collection is refused by the hook, with its own envelope.
    let reply = corpus
        .delete(&format!("/api/collections/{PROTECTED}"))
        .await;
    assert_eq!(reply.status, 400, "protected delete: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["status"], 400);
    assert_eq!(body["message"], "System collections cannot be deleted.");
    assert_eq!(body["data"], json!({}));
    assert!(
        corpus.app.app().collection(PROTECTED).is_some(),
        "the rejected delete must leave the collection in place"
    );
    let reply = corpus.get(&format!("/api/collections/{PROTECTED}")).await;
    assert_eq!(reply.status, 200, "still readable: {}", reply.text());

    // A collection the hook lets through is deleted normally (204).
    let reply = corpus.delete("/api/collections/set003_free").await;
    assert_eq!(reply.status, 204, "allowed delete: {}", reply.text());
    assert!(
        corpus.app.app().collection("set003_free").is_none(),
        "the allowed delete must have removed the collection"
    );

    // The deviation above, made explicit: a real `system: true` collection is
    // refused by the built-in guard *before* the request hook, so the hook never
    // sees it. PocketBlocks' handler is the only guard in Go; Ferrobase keeps
    // both layers.
    let reply = corpus.delete("/api/collections/_superusers").await;
    assert_eq!(
        reply.status,
        400,
        "a system collection is refused: {}",
        reply.text()
    );
    assert!(
        reply.json()["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("Failed to delete collection")),
        "the built-in guard answers first: {}",
        reply.text()
    );
    assert!(corpus.app.app().collection("_superusers").is_some());

    assert_eq!(
        take(&seen),
        vec![PROTECTED.to_owned(), "set003_free".to_owned()],
        "the hook sees every user-collection delete, and only the protected one is refused"
    );
}
