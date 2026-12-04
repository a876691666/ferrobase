// id: spec-capi-005
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L160-L160
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:160
// go: `OnCollectionDeleteRequest` fires after the addressed collection was
//     resolved and before the delete transaction starts; the default `e.Next()`
//     answers `204 No Content`. A handler error keeps the collection.
//
// Design intent: a protection plugin refuses the deletion of the collections its
// jobs still reference. The scenario asserts the refused delete (`400`, row and
// response still there) and an allowed delete (`204`, `GET` is `404`).

use std::sync::Arc;

use ferrobase_core::{ChainEvent, Error};
use ferrobase_schema::Field;
use serde_json::json;

use super::{Corpus, Log, take};
use crate::create_base;

#[tokio::test]
async fn spec_collections_018() {
    let seen: Log<String> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_delete_request.bind(move |event| {
            let name = event
                .collection
                .as_ref()
                .map(|collection| collection.name.clone())
                .unwrap_or_default();
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("collection delete request log")
                    .push(name.clone());
                if name.contains("keep_") {
                    return Err(Error::api(
                        400,
                        "Collections with keep_ in the name are protected.",
                        json!({}),
                    ));
                }
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, "pcc18_keep_posts", vec![Field::text("title")]).await;
    create_base(&corpus.app, "pcc18_free", vec![Field::text("title")]).await;

    let reply = corpus.delete("/api/collections/pcc18_keep_posts").await;
    assert_eq!(reply.status, 400, "protected delete: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "Collections with keep_ in the name are protected."
    );
    let reply = corpus.get("/api/collections/pcc18_keep_posts").await;
    assert_eq!(reply.status, 200, "the protected collection survives");

    let reply = corpus.delete("/api/collections/pcc18_free").await;
    assert_eq!(reply.status, 204, "allowed delete: {}", reply.text());
    let reply = corpus.get("/api/collections/pcc18_free").await;
    assert_eq!(reply.status, 404, "the allowed delete removed it");

    assert_eq!(
        take(&seen),
        vec!["pcc18_keep_posts".to_owned(), "pcc18_free".to_owned()],
        "the request hook fires once per DELETE, before the transaction"
    );
}
