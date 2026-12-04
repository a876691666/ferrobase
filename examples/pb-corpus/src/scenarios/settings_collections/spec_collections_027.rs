// id: spec-platform-collections-007
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection_import.go#L11-L11
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection_import.go:11
// go: `PUT /api/collections/import` applies a collection snapshot atomically:
//     upsets by id/name, optionally deletes every non-system collection missing
//     from the payload, saves views after the bases they select from, validates
//     relations/indexes/rules after the saves, and rolls everything back on
//     error (`204` on success).
//
// Design intent: schema-as-code deployments post the whole snapshot. The
// scenario imports an existing base with a new field plus a new view with
// `deleteMissing`, asserts the stale non-system collection is gone while the
// system ones survive, and then pins the rollback on a relation to a missing
// collection.

use serde_json::json;

use super::spec_collections_support::table_present;
use super::{Corpus, read_collection};
use crate::create_base;

const POSTS: &str = "pcc27_posts";
const STALE: &str = "pcc27_stale";

#[tokio::test]
async fn spec_collections_027() {
    let corpus = Corpus::boot(|_| {}).await;

    let posts = create_base(
        &corpus.app,
        POSTS,
        vec![ferrobase_schema::Field::text("title")],
    )
    .await;
    let posts_id = posts.id.clone();
    create_base(
        &corpus.app,
        STALE,
        vec![ferrobase_schema::Field::text("title")],
    )
    .await;

    let reply = corpus
        .put(
            "/api/collections/import",
            json!({
                "collections": [
                    {
                        "id": posts_id,
                        "name": POSTS,
                        "type": "base",
                        "fields": [
                            {"name": "title", "type": "text"},
                            {"name": "body", "type": "text"},
                        ],
                    },
                    {
                        "name": "pcc27_view",
                        "type": "view",
                        "viewQuery": "select id, title, body from pcc27_posts",
                    },
                ],
                "deleteMissing": true,
            }),
        )
        .await;
    assert_eq!(reply.status, 204, "snapshot import: {}", reply.text());

    // The imported base gained the field.
    let stored = read_collection(&corpus, POSTS).await;
    assert!(
        stored["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "body"),
        "{stored}"
    );
    // The view was saved after the base and derived its fields.
    let reply = corpus.get("/api/collections/pcc27_view").await;
    assert_eq!(reply.status, 200, "view import: {}", reply.text());
    let view = reply.json();
    let names: Vec<&str> = view["fields"]
        .as_array()
        .expect("fields array")
        .iter()
        .map(|field| field["name"].as_str().expect("field name"))
        .collect();
    assert!(names.contains(&"title"), "{names:?}");
    assert!(names.contains(&"body"), "{names:?}");

    // deleteMissing removed the stale non-system collection...
    let reply = corpus.get(&format!("/api/collections/{STALE}")).await;
    assert_eq!(reply.status, 404, "stale collection deleted");
    // ...but never a system one.
    assert!(corpus.app.app().collection("_superusers").is_some());

    // A relation to a missing collection aborts the whole import.
    let reply = corpus
        .put(
            "/api/collections/import",
            json!({
                "collections": [{
                    "name": "pcc27_broken",
                    "type": "base",
                    "fields": [{
                        "name": "parent",
                        "type": "relation",
                        "collectionId": "pcc27_missing_target",
                        "maxSelect": 1,
                    }],
                }],
            }),
        )
        .await;
    assert_eq!(
        reply.status,
        400,
        "broken relation import: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["data"]["collections"]["code"],
        "validation_collections_import_failure"
    );
    assert!(
        !table_present(corpus.app.app(), "pcc27_broken").await,
        "the failed import created no partial schema"
    );
    assert!(corpus.app.app().collection("pcc27_broken").is_none());
}
