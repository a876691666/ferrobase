// id: spec-platform-collections-004
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L118-L118
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:118
// go: `PATCH /api/collections/{collection}` diffs the submitted schema and runs
//     the record-table sync (add/drop/rename columns, rebuild indexes) in one
//     transaction, preserving existing rows. The saved schema is validated
//     first; duplicate index definitions are `400` validation errors.
//
// Design intent: the dashboard's schema editor only ever sends the whole
// `fields` array. The scenario walks the three evolutions it can produce — add
// a column (old rows keep a null), drop a column, rename a column (data
// preserved) — and then a duplicate index definition as the rejection case.

use serde_json::{Value, json};

use super::spec_collections_support::{column_names, table_present};
use super::{Corpus, read_collection};

const COLLECTION: &str = "pcc24_posts";

async fn fields_of(corpus: &Corpus) -> Vec<Value> {
    read_collection(corpus, COLLECTION).await["fields"]
        .as_array()
        .expect("fields array")
        .clone()
}

#[tokio::test]
async fn spec_collections_024() {
    let corpus = Corpus::boot(|_| {}).await;

    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": COLLECTION,
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "listRule": "",
                "createRule": "",
                "viewRule": "",
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "create collection: {}", reply.text());

    let reply = corpus
        .post(
            &format!("/api/collections/{COLLECTION}/records"),
            json!({"title": "hello"}),
        )
        .await;
    assert_eq!(reply.status, 200, "create record: {}", reply.text());
    let record_id = reply.json()["id"].as_str().expect("record id").to_owned();

    // 1. add a column: the existing row survives with a null value.
    let mut fields = fields_of(&corpus).await;
    fields.push(json!({"name": "body", "type": "text"}));
    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"fields": fields}),
        )
        .await;
    assert_eq!(reply.status, 200, "add field: {}", reply.text());
    assert!(
        column_names(corpus.app.app(), COLLECTION)
            .await
            .contains(&"body".to_owned()),
        "the column was added"
    );
    let reply = crate::get(
        &corpus.app,
        &format!("/api/collections/{COLLECTION}/records/{record_id}"),
    )
    .await;
    assert_eq!(reply.status, 200, "old row after add: {}", reply.text());
    assert_eq!(reply.json()["title"], "hello");
    assert_eq!(
        reply.json()["body"],
        "",
        "the old row reads the new text column's empty default: {}",
        reply.text()
    );

    // 2. drop a column.
    let fields: Vec<Value> = fields_of(&corpus)
        .await
        .into_iter()
        .filter(|field| field["name"] != "body")
        .collect();
    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"fields": fields}),
        )
        .await;
    assert_eq!(reply.status, 200, "drop field: {}", reply.text());
    assert!(
        !column_names(corpus.app.app(), COLLECTION)
            .await
            .contains(&"body".to_owned()),
        "the column was dropped"
    );

    // 3. rename a column: the sync renames it and keeps the data.
    let mut fields = fields_of(&corpus).await;
    for field in &mut fields {
        if field["name"] == "title" {
            field["name"] = json!("headline");
        }
    }
    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"fields": fields}),
        )
        .await;
    assert_eq!(reply.status, 200, "rename field: {}", reply.text());
    let columns = column_names(corpus.app.app(), COLLECTION).await;
    assert!(columns.contains(&"headline".to_owned()), "{columns:?}");
    assert!(!columns.contains(&"title".to_owned()), "{columns:?}");
    let reply = crate::get(
        &corpus.app,
        &format!("/api/collections/{COLLECTION}/records/{record_id}"),
    )
    .await;
    assert_eq!(
        reply.json()["headline"],
        "hello",
        "data survived the rename"
    );

    // 4. duplicate index definitions are rejected before the sync.
    let duplicate = format!("CREATE INDEX `idx_dup` ON `{COLLECTION}` (`headline` COLLATE NOCASE)");
    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"indexes": [duplicate, duplicate]}),
        )
        .await;
    assert_eq!(reply.status, 400, "duplicate indexes: {}", reply.text());
    assert_eq!(
        reply.json()["data"]["indexes"]["1"]["code"],
        "validation_duplicated_index_name"
    );
    assert!(
        table_present(corpus.app.app(), COLLECTION).await,
        "the rejected patch keeps the table"
    );
}
