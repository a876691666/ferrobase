// id: spec-platform-collections-003
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L61-L61
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:61
// go: `GET /api/collections/{collection}` resolves the path segment as either
//     the collection name or its id, and returns the full schema (fields,
//     indexes, rules, options). An unknown name is the generic `404` row
//     envelope; a guest request is `401`.
//
// Design intent: the dashboard stores both the name and the id and addresses the
// collection either way. The scenario asserts the two lookups return the same
// id, the envelope carries `fields[].type` and `listRule` as a string, a missing
// name is `404`, and a guest is rejected.

use serde_json::json;

use super::Corpus;

const COLLECTION: &str = "pcc23_posts";

#[tokio::test]
async fn spec_collections_023() {
    let corpus = Corpus::boot(|_| {}).await;

    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": COLLECTION,
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "listRule": "",
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "create collection: {}", reply.text());
    let id = reply.json()["id"]
        .as_str()
        .expect("collection id")
        .to_owned();

    let by_name = corpus.get(&format!("/api/collections/{COLLECTION}")).await;
    assert_eq!(by_name.status, 200, "view by name: {}", by_name.text());
    let by_name = by_name.json();

    let by_id = corpus.get(&format!("/api/collections/{id}")).await;
    assert_eq!(by_id.status, 200, "view by id: {}", by_id.text());
    let by_id = by_id.json();

    assert_eq!(
        by_name["id"], by_id["id"],
        "both lookups resolve the same row"
    );
    assert_eq!(by_name["id"], id);
    assert_eq!(by_name["name"], COLLECTION);
    assert_eq!(by_name["listRule"], "", "rules serialize as null/string");
    let fields = by_name["fields"].as_array().expect("fields array");
    assert!(
        fields
            .iter()
            .any(|field| field["name"] == "title" && field["type"] == "text"),
        "{by_name}"
    );
    assert!(
        fields.iter().any(|field| field["type"] == "text"),
        "fields carry their type: {by_name}"
    );

    // Missing collection: the generic row 404.
    let reply = corpus.get("/api/collections/pcc23_missing").await;
    assert_eq!(reply.status, 404, "missing collection: {}", reply.text());
    assert_eq!(reply.json()["status"], 404);
    assert_eq!(reply.json()["data"], json!({}));

    // Guest: superuser-only.
    let reply = crate::get(&corpus.app, &format!("/api/collections/{COLLECTION}")).await;
    assert_eq!(reply.status, 401, "guest view: {}", reply.text());
}
