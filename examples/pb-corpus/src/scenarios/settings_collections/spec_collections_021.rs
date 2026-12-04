// id: spec-platform-collections-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L34-L34
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:34
// go: `GET /api/collections` is the superuser list endpoint. It runs the same
//     `search.Provider` contract as the record lists (`page`, `perPage`,
//     `skipTotal`, `sort`, `filter`) against the six allowed collection columns
//     and answers the standard `{page, perPage, totalItems, totalPages, items}`
//     envelope; default order is the SQLite row order (creation order). A guest
//     request fails the superuser middleware with `401`.
//
// Design intent: the dashboard's schema explorer calls this endpoint for its
// first paint with no query at all, then narrows/sorts. The scenario pins the
// untouched default page (the six bootstrap collections in creation order), a
// `filter` that narrows to the base collections, a `sort` + `perPage` page, and
// the guest rejection.

use serde_json::json;

use super::Corpus;

#[tokio::test]
async fn spec_collections_021() {
    let corpus = Corpus::boot(|_| {}).await;

    // Guest: superuser-only.
    let reply = crate::get(&corpus.app, "/api/collections").await;
    assert_eq!(reply.status, 401, "guest list: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "The request requires valid record authorization token."
    );

    // Default page: every bootstrap collection, in creation (rowid) order.
    let reply = corpus.get("/api/collections").await;
    assert_eq!(reply.status, 200, "collections list: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["perPage"], 30);
    assert_eq!(body["totalItems"], 6);
    assert_eq!(body["totalPages"], 1);
    let items = body["items"].as_array().expect("items array");
    let names: Vec<&str> = items
        .iter()
        .map(|item| item["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        [
            "_mfas",
            "_otps",
            "_externalAuths",
            "_authOrigins",
            "_superusers",
            "users"
        ],
        "default order is the creation order"
    );
    // The envelope carries the full schema, not just an id.
    let users = items.last().expect("users last");
    assert_eq!(users["type"], "auth");
    assert_eq!(users["system"], false);
    assert!(
        users["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "email"),
        "{users}"
    );

    // filter narrows to the base collections.
    let reply = corpus.get("/api/collections?filter=type%3D'base'").await;
    assert_eq!(reply.status, 200, "filtered list: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["totalItems"], 4, "{body}");
    let names: Vec<&str> = body["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| item["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        ["_mfas", "_otps", "_externalAuths", "_authOrigins"],
        "type='base' excludes the auth collections"
    );

    // sort + perPage produce a deterministic page.
    let reply = corpus.get("/api/collections?sort=-name&perPage=2").await;
    assert_eq!(reply.status, 200, "sorted list: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["perPage"], 2);
    assert_eq!(body["totalItems"], 6);
    assert_eq!(body["totalPages"], 3);
    let names: Vec<&str> = body["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| item["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        ["users", "_superusers"],
        "descending name order, first page only"
    );

    // An unknown sort field is the provider's generic 400.
    let reply = corpus.get("/api/collections?sort=nosuchfield").await;
    assert_eq!(reply.status, 400, "bad sort: {}", reply.text());
    assert_eq!(reply.json()["data"], json!({}));
}
