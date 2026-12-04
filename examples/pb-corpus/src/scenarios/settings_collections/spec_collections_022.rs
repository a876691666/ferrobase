// id: spec-platform-collections-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L78-L78
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:78
// go: `POST /api/collections` validates the submitted schema (field names,
//     types, options, indexes, rules), generates the collection id when absent,
//     creates the physical table for `base`/`auth` collections and answers `200`
//     with the saved collection. Duplicate names and incomplete schemas are
//     `400` validation envelopes; an auth collection is materialised with its
//     default token/option set.
//
// Design intent: the dashboard's "new collection" form posts exactly these
// three shapes. The scenario creates a base (usable records endpoint
// immediately), rejects a duplicate name, rejects a view without a query, and
// pins the auth defaults the form relies on.

use serde_json::json;

use super::Corpus;

#[tokio::test]
async fn spec_collections_022() {
    let corpus = Corpus::boot(|_| {}).await;

    // base: a 200 with the generated id and a working record table.
    let reply = corpus
        .post(
            "/api/collections",
            json!({
                "name": "pcc22_posts",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "listRule": "",
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "base create: {}", reply.text());
    let created = reply.json();
    let id = created["id"].as_str().expect("generated collection id");
    assert!(id.starts_with("pbc_") && id.len() > 4, "id: {id:?}");
    assert_eq!(created["name"], "pcc22_posts");
    assert_eq!(created["type"], "base");
    assert_eq!(created["system"], false);
    assert_eq!(created["listRule"], "");
    assert!(
        created["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "title" && field["type"] == "text"),
        "{created}"
    );

    let reply = crate::get(&corpus.app, "/api/collections/pcc22_posts/records").await;
    assert_eq!(
        reply.status,
        200,
        "record list after create: {}",
        reply.text()
    );
    assert_eq!(reply.json()["totalItems"], 0);

    // duplicate name: the unique-name validation.
    let reply = corpus
        .post(
            "/api/collections",
            json!({"name": "pcc22_posts", "type": "base", "fields": []}),
        )
        .await;
    assert_eq!(reply.status, 400, "duplicate name: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], "Failed to create collection.", "{body}");
    assert_eq!(
        body["data"]["name"]["code"], "validation_collection_name_exists",
        "{body}"
    );

    // view without a query: required-field validation on the view options.
    let reply = corpus
        .post(
            "/api/collections",
            json!({"name": "pcc22_view", "type": "view", "viewQuery": ""}),
        )
        .await;
    assert_eq!(reply.status, 400, "empty view: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["viewQuery"]["code"], "validation_required",
        "{body}"
    );

    // auth: the form relies on the default token/options being materialised.
    let reply = corpus
        .post(
            "/api/collections",
            json!({"name": "pcc22_members", "type": "auth"}),
        )
        .await;
    assert_eq!(reply.status, 200, "auth create: {}", reply.text());
    let created = reply.json();
    assert_eq!(created["type"], "auth");
    // The auth options are flattened onto the collection object. The token
    // secret is generated server-side and redacted from the response; the
    // token *config* is what the form reads.
    assert_eq!(created["authToken"]["duration"], 432000, "{created}");
    assert!(
        created["authToken"].get("secret").is_none(),
        "the token secret is never serialized: {created}"
    );
    assert_eq!(created["passwordResetToken"]["duration"], 1800, "{created}");
    assert_eq!(created["passwordAuth"]["enabled"], true, "{created}");
    let fields: Vec<&str> = created["fields"]
        .as_array()
        .expect("fields array")
        .iter()
        .map(|field| field["name"].as_str().expect("field name"))
        .collect();
    for expected in ["id", "email", "password", "tokenKey", "verified"] {
        assert!(fields.contains(&expected), "missing {expected}: {fields:?}");
    }
}
