// id: spec-capi-007
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection_import.go#L29-L29
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection_import.go:29
// go: `ImportCollections` failures arrive through two shapes: a model-validation
//     failure is rendered as the per-collection `validation.Errors` tree inside
//     `data.collections`, while any other (SQL/schema) failure keeps the generic
//     `validation_collections_import_failure` code with the raw error text. Both
//     roll the whole import back.
//
// Design intent: an import tool must tell "your schema is invalid" from "the
// database rejected the write". The scenario submits an invalid field name and
// then a valid base plus a view whose query targets a missing table, and pins
// the two distinguishable envelopes and the rollback.

use serde_json::json;

use super::Corpus;
use super::spec_collections_support::{collection_rows, table_present};

#[tokio::test]
async fn spec_collections_020() {
    let corpus = Corpus::boot(|_| {}).await;

    // Validation failure: the field name is rejected before any write.
    let reply = corpus
        .put(
            "/api/collections/import",
            json!({
                "collections": [{
                    "name": "pcc20_bad",
                    "type": "base",
                    "fields": [{"name": "bad name", "type": "text"}],
                }],
            }),
        )
        .await;
    assert_eq!(reply.status, 400, "invalid schema: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], "Failed to import collections.", "{body}");
    assert_eq!(
        body["data"]["collections"]["code"], "validation_collections_import_failure",
        "{body}"
    );
    let message = body["data"]["collections"]["message"]
        .as_str()
        .expect("the import failure carries a message");
    assert!(
        message.starts_with("Data validations failed for collection"),
        "the validation path is the per-collection errors tree: {message}"
    );
    assert!(
        collection_rows(corpus.app.app(), "pcc20_bad").await == 0,
        "the invalid import wrote nothing"
    );

    // Write failure: a valid collection first, then a view whose query cannot
    // run. The whole transaction rolls back.
    let reply = corpus
        .put(
            "/api/collections/import",
            json!({
                "collections": [
                    {
                        "name": "pcc20_new",
                        "type": "base",
                        "fields": [{"name": "title", "type": "text"}],
                    },
                    {
                        "name": "pcc20_broken_view",
                        "type": "view",
                        "viewQuery": "select id from pcc20_missing_table",
                    },
                ],
            }),
        )
        .await;
    assert_eq!(reply.status, 400, "broken view import: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["collections"]["code"], "validation_collections_import_failure",
        "{body}"
    );
    let message = body["data"]["collections"]["message"]
        .as_str()
        .expect("the import failure carries a message");
    assert!(
        !message.starts_with("Data validations failed for collection"),
        "the write-failure path is the raw error, not the validation tree: {message}"
    );
    assert!(!message.is_empty());

    // Everything the transaction wrote before the failure was rolled back.
    assert!(
        !table_present(corpus.app.app(), "pcc20_new").await,
        "the earlier base table must be rolled back"
    );
    assert!(
        collection_rows(corpus.app.app(), "pcc20_new").await == 0,
        "the earlier _collections row must be rolled back"
    );
    assert!(
        corpus.app.app().collection("pcc20_broken_view").is_none(),
        "the broken view was never published"
    );
}
