// id: spec-capi-003
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L100-L100
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:100
// go: `OnCollectionCreateRequest` fires once the submitted body was bound into
//     `e.Collection` and before it is saved. A handler may add schema/rules and
//     the change is persisted, or return an error to reject the request before
//     anything is written.
//
// Design intent: a tenant extension stamps a field onto every new schema, and a
// policy rule refuses one particular create. The scenario exercises both ends:
// the injected field lands in the response and in a later read, and the
// rejected request leaves no collection behind.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_core::{ChainEvent, Error};
use ferrobase_schema::Field;
use serde_json::json;

use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_collections_016() {
    let seen: Log<Option<String>> = Log::default();
    let log = Arc::clone(&seen);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_create_request.bind(move |event| {
            let name = event
                .collection
                .as_ref()
                .map(|collection| collection.name.clone());
            let call = counter.fetch_add(1, Ordering::SeqCst);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("collection create request log")
                    .push(name);
                if call == 0 {
                    if let Some(collection) = event.collection.as_mut() {
                        collection.add_field(Field::text("tenant"));
                    }
                    event.next().await?;
                    return Ok(());
                }
                // The second request is refused before the save.
                Err(Error::api(
                    400,
                    "Collection creation is closed for this tenant.",
                    json!({}),
                ))
            })
        });
    })
    .await;

    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc16_first",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "first create: {}", reply.text());
    let created = reply.json();
    assert!(
        created["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "tenant"),
        "the hook's field is persisted: {created}"
    );
    let stored = super::read_collection(&corpus, "pcc16_first").await;
    assert!(
        stored["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "tenant"),
        "{stored}"
    );

    let reply = corpus
        .post(
            "/api/collections",
            json!({"name": "pcc16_blocked", "type": "base", "fields": []}),
        )
        .await;
    assert_eq!(reply.status, 400, "refused create: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "Collection creation is closed for this tenant."
    );
    let reply = corpus.get("/api/collections/pcc16_blocked").await;
    assert_eq!(reply.status, 404, "the refused create wrote nothing");

    assert_eq!(
        take(&seen),
        vec![
            Some("pcc16_first".to_owned()),
            Some("pcc16_blocked".to_owned())
        ],
        "the hook sees both bound bodies"
    );
}
