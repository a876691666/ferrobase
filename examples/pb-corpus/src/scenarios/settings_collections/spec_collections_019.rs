// id: spec-capi-006
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection_import.go#L29-L29
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection_import.go:29
// go: `OnCollectionsImportRequest` fires after the import form was bound and
//     before `ImportCollections` applies it. The event carries the submitted
//     collections and `deleteMissing`, both mutable: the default `e.Next()`
//     imports exactly what the handler left behind.
//
// Design intent: an environment guard drops collections that must not exist in
// this instance (here: everything whose name is on a deny list) without failing
// the whole import. The scenario imports two collections first, then submits a
// payload whose second entry the hook removes and asserts only the allowed one
// was applied.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_collections_019() {
    // (submitted names, deleteMissing, names the default import received)
    let seen: Log<(Vec<String>, bool, Vec<String>)> = Log::default();
    let log = Arc::clone(&seen);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collections_import_request.bind(move |event| {
            let submitted: Vec<String> = event
                .collections
                .iter()
                .map(|collection| collection.name.clone())
                .collect();
            let delete_missing = event.delete_missing;
            let call = counter.fetch_add(1, Ordering::SeqCst);
            if call == 1 {
                // The guard's deny list: never create this name here.
                event
                    .collections
                    .retain(|collection| collection.name != "pcc19_c");
            }
            let imported: Vec<String> = event
                .collections
                .iter()
                .map(|collection| collection.name.clone())
                .collect();
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("collections import log").push((
                    submitted,
                    delete_missing,
                    imported,
                ));
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus
        .put(
            "/api/collections/import",
            json!({
                "collections": [
                    {"name": "pcc19_a", "type": "base", "fields": [{"name": "title", "type": "text"}]},
                    {"name": "pcc19_b", "type": "base", "fields": [{"name": "title", "type": "text"}]},
                ],
                "deleteMissing": false,
            }),
        )
        .await;
    assert_eq!(reply.status, 204, "first import: {}", reply.text());
    assert!(corpus.app.app().collection("pcc19_a").is_some());
    assert!(corpus.app.app().collection("pcc19_b").is_some());

    let reply = corpus
        .put(
            "/api/collections/import",
            json!({
                "collections": [
                    {"name": "pcc19_a", "type": "base", "fields": [{"name": "title", "type": "text"}]},
                    {"name": "pcc19_c", "type": "base", "fields": [{"name": "title", "type": "text"}]},
                ],
                "deleteMissing": false,
            }),
        )
        .await;
    assert_eq!(reply.status, 204, "guarded import: {}", reply.text());
    assert!(
        corpus.app.app().collection("pcc19_c").is_none(),
        "the hook's removal kept the denied collection out"
    );
    assert!(
        corpus.app.app().collection("pcc19_a").is_some(),
        "the allowed collection was still imported"
    );

    assert_eq!(
        take(&seen),
        vec![
            (
                vec!["pcc19_a".to_owned(), "pcc19_b".to_owned()],
                false,
                vec!["pcc19_a".to_owned(), "pcc19_b".to_owned()]
            ),
            (
                vec!["pcc19_a".to_owned(), "pcc19_c".to_owned()],
                false,
                vec!["pcc19_a".to_owned()]
            ),
        ],
        "each hook sees the submitted payload and leaves the filtered list"
    );
}
