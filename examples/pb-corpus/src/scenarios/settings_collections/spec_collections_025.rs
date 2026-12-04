// id: spec-platform-collections-005
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L150-L150
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:150
// go: `DELETE /api/collections/{collection}` drops the collection's table,
//     records, indexes and cache entries and answers `204`. It is refused for
//     system collections and for collections another schema references; a guest
//     request is `401`.
//
// Design intent: the dashboard's delete button is the only path that can destroy
// a schema, so every refusal must be a clean `400` that leaves the data intact.
// The scenario pins the success path, the two refusals and the guest rejection.

use serde_json::json;

use super::Corpus;
use super::spec_collections_support::table_present;

#[tokio::test]
async fn spec_collections_025() {
    let corpus = Corpus::boot(|_| {}).await;

    // A user collection with a record: delete drops table and cache.
    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc25_posts",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "createRule": "",
                "viewRule": "",
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "create collection: {}", reply.text());
    let reply = corpus
        .post(
            "/api/collections/pcc25_posts/records",
            json!({"title": "bye"}),
        )
        .await;
    assert_eq!(reply.status, 200, "create record: {}", reply.text());

    let reply = corpus.delete("/api/collections/pcc25_posts").await;
    assert_eq!(reply.status, 204, "delete collection: {}", reply.text());
    assert!(reply.text().is_empty(), "204 carries no body");
    let reply = corpus.get("/api/collections/pcc25_posts").await;
    assert_eq!(reply.status, 404, "the collection is gone");
    assert!(
        !table_present(corpus.app.app(), "pcc25_posts").await,
        "the physical table was dropped"
    );
    assert!(corpus.app.app().collection("pcc25_posts").is_none());

    // A system collection cannot be deleted.
    let reply = corpus.delete("/api/collections/_superusers").await;
    assert_eq!(reply.status, 400, "system delete: {}", reply.text());
    assert_eq!(reply.json()["message"], "Failed to delete collection.");
    assert!(corpus.app.app().collection("_superusers").is_some());

    // A referenced collection cannot be deleted.
    let target = corpus
        .post(
            "/api/collections",
            json!({"name": "pcc25_target", "type": "base", "fields": []}),
        )
        .await;
    assert_eq!(target.status, 200, "target create: {}", target.text());
    let target_id = target.json()["id"].as_str().expect("target id").to_owned();
    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc25_ref",
                "type": "base",
                "fields": [{
                    "name": "parent",
                    "type": "relation",
                    "collectionId": target_id,
                    "maxSelect": 1,
                }],
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "relation create: {}", reply.text());

    let reply = corpus.delete("/api/collections/pcc25_target").await;
    assert_eq!(reply.status, 400, "referenced delete: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "Failed to delete collection probably due to existing reference in pcc25_ref."
    );
    assert!(table_present(corpus.app.app(), "pcc25_target").await);

    // Guest: superuser-only.
    let reply = corpus.delete("/api/collections/pcc25_ref").await;
    assert_eq!(reply.status, 204, "the unreferenced holder can be deleted");
    let reply = corpus
        .app
        .oneshot(
            http::Method::DELETE,
            "/api/collections/pcc25_target",
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 401, "guest delete: {}", reply.text());
}
