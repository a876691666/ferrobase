// id: set-009
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase
//   (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// path: apis/collection_import.go:24-41
// go:
//   event := new(core.CollectionsImportRequestEvent)
//   event.RequestEvent = e
//   event.CollectionsData = form.Collections
//   event.DeleteMissing = form.DeleteMissing
//   return event.App.OnCollectionsImportRequest().Trigger(event, func(e *core.CollectionsImportRequestEvent) error {
//       importErr := e.App.ImportCollections(e.CollectionsData, form.DeleteMissing)
//       if importErr == nil {
//           return execAfterSuccessTx(true, e.App, func() error {
//               return e.NoContent(http.StatusNoContent)
//           })
//       }
//       // validation failure
//       var validationErrors validation.Errors
//       if errors.As(importErr, &validationErrors) {
//           return e.BadRequestError("Failed to import collections.", validationErrors)
//       }
//
// Mapping: `event.CollectionsData` / `event.DeleteMissing` are the mutable
// payload the hook hands to the import; Ferrobase exposes the same pair as
// `CollectionsImportRequestEvent::{collections, delete_missing}` and the
// terminal `next()` runs the import and answers `204 No Content`.
//
// Documented deviation (verified against the v0.42.3 oracle): PocketBase assigns
// `event.DeleteMissing = form.DeleteMissing` (apis/collection_import.go:27) but
// the terminal callback reads the *form* value again —
// `e.App.ImportCollections(e.CollectionsData, form.DeleteMissing)`
// (apis/collection_import.go:30) — so a handler's `event.DeleteMissing` write is
// invisible to the import. Ferrobase's terminal reads `event.delete_missing`
// (collections.rs:3013), i.e. the documented mutable event field. The rename
// half of this scenario is 1:1 with the Go handler (`e.CollectionsData` is the
// slice that is imported); the `delete_missing` flip asserts Ferrobase's event
// contract and is called out as the divergence, not claimed as Go behaviour.

use std::sync::Arc;

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{Corpus, Log, take};
use crate::create_base;

const INCOMING: &str = "set009_incoming";
const IMPORTED: &str = "set009_imported";
const STALE: &str = "set009_stale";

#[tokio::test]
async fn collections_import_request_mutates_the_payload() {
    // (collection names submitted, delete_missing as submitted)
    let seen: Log<(Vec<String>, bool)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collections_import_request.bind(move |event| {
            let entry = (
                event
                    .collections
                    .iter()
                    .map(|collection| collection.name.clone())
                    .collect::<Vec<_>>(),
                event.delete_missing,
            );
            // The extension's post-process step: rename the incoming schema and
            // force the stale-schema cleanup on, then let the default import run.
            for collection in &mut event.collections {
                if collection.name == INCOMING {
                    collection.name = IMPORTED.to_owned();
                }
            }
            event.delete_missing = true;
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("collections import log").push(entry);
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, STALE, vec![]).await;

    let reply = corpus
        .put(
            "/api/collections/import",
            json!({
                "collections": [{"name": INCOMING, "type": "base", "fields": []}],
                "deleteMissing": false,
            }),
        )
        .await;
    assert_eq!(reply.status, 204, "import response: {}", reply.text());

    // The replacement name is what got imported.
    assert!(
        corpus.app.app().collection(IMPORTED).is_some(),
        "the hook's rename must be what the import creates"
    );
    assert!(
        corpus.app.app().collection(INCOMING).is_none(),
        "the original submitted name must not exist"
    );
    // The flipped delete_missing removed the collection missing from the payload.
    assert!(
        corpus.app.app().collection(STALE).is_none(),
        "delete_missing was flipped on, so the stale schema is gone"
    );

    assert_eq!(
        take(&seen),
        vec![(vec![INCOMING.to_owned()], false)],
        "the hook sees the submitted payload before its own mutation"
    );

    // A follow-up import keeps the collection when the payload contains it.
    let reply = corpus
        .put(
            "/api/collections/import",
            json!({
                "collections": [{"name": IMPORTED, "type": "base", "fields": []}],
                "deleteMissing": true,
            }),
        )
        .await;
    assert_eq!(reply.status, 204, "second import: {}", reply.text());
    assert!(corpus.app.app().collection(IMPORTED).is_some());
}
