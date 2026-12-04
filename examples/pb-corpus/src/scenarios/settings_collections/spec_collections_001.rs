// id: spec-collection-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/collection_model.go#L38-L38
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/collection_model.go:38
// go: `OnCollectionValidate` is the collection proxy of `OnModelValidate`: it
//     runs for both creates and updates, after the submitted schema was bound
//     and before the write, and a handler that returns an error aborts the save
//     (a `400` for the admin API).
//
// Design intent: a naming-policy plugin refuses system-looking names. The
// scenario binds a validate hook that rejects names starting with `tmp_`,
// asserts the create fails with the hook's typed envelope pointing at `name`,
// and that the same hook lets a normal name through.
//
// Mapping note: Ferrobase's `on_collection_validate` fires after the API's
// schema validation (PocketBase's model validator runs *after* the collection
// proxy and may override it), so the scenario asserts the hook's typed error
// rather than a validator envelope. An `Error::api` payload is rendered
// verbatim, which is how the extension's own message stays observable.

use std::sync::Arc;

use ferrobase_core::Error;
use serde_json::json;

use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_collections_001() {
    let seen: Log<(String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_validate.bind(move |event| {
            let name = event.collection.name.clone();
            let action = match event.action {
                ferrobase_core::CollectionAction::Create => "create",
                ferrobase_core::CollectionAction::Update => "update",
                ferrobase_core::CollectionAction::Delete => "delete",
            };
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("collection validate log")
                    .push((action.to_owned(), name.clone()));
                if name.starts_with("tmp_") {
                    return Err(Error::api(
                        400,
                        "Collection names must not start with \"tmp_\".",
                        json!({"name": {
                            "code": "validation_name_prefix",
                            "message": "Collection names must not start with \"tmp_\".",
                        }}),
                    ));
                }
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus
        .post(
            "/api/collections",
            json!({"name": "tmp_rejected", "type": "base", "fields": []}),
        )
        .await;
    assert_eq!(reply.status, 400, "reserved prefix: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["message"], "Collection names must not start with \"tmp_\".",
        "the hook's typed envelope reaches the client: {body}"
    );
    assert_eq!(
        body["data"]["name"]["code"], "validation_name_prefix",
        "the error points at the name field: {body}"
    );
    assert!(
        corpus.app.app().collection("tmp_rejected").is_none(),
        "the rejected create must not persist"
    );

    let reply = corpus
        .post(
            "/api/collections",
            json!({"name": "pcc1_allowed", "type": "base", "fields": []}),
        )
        .await;
    assert_eq!(reply.status, 200, "allowed name: {}", reply.text());
    assert_eq!(reply.json()["name"], "pcc1_allowed");

    assert_eq!(
        take(&seen),
        vec![
            ("create".to_owned(), "tmp_rejected".to_owned()),
            ("create".to_owned(), "pcc1_allowed".to_owned()),
        ],
        "the validator sees both attempts, with the action"
    );
}
