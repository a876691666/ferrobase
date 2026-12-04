// id: spec-platform-collections-008
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L201-L201
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:201
// go: `GET /api/collections/meta/scaffolds` returns fresh `base`/`auth`/`view`
//     collection templates for the dashboard's create form. Each has an empty
//     id; the auth template carries its default token/options and its default
//     index names are generated from a random per-request id, so repeated calls
//     do not collide. Superuser-only.
//
// Design intent: the create form pre-fills from this endpoint on every open.
// The scenario asserts the three keys, the empty ids, the auth defaults, and
// that two calls produce different auth index names (the property that stops
// the second created auth collection from colliding), plus the guest rejection.

use serde_json::json;

use super::Corpus;

#[tokio::test]
async fn spec_collections_028() {
    let corpus = Corpus::boot(|_| {}).await;

    let reply = corpus.get("/api/collections/meta/scaffolds").await;
    assert_eq!(reply.status, 200, "scaffolds: {}", reply.text());
    let first = reply.json();
    for key in ["base", "auth", "view"] {
        let scaffold = &first[key];
        assert!(scaffold.is_object(), "missing scaffold `{key}`: {first}");
        assert_eq!(
            scaffold["id"], "",
            "the template has no id (the server generates one on create): {first}"
        );
        assert_eq!(scaffold["name"], "", "{first}");
    }
    assert_eq!(first["base"]["type"], "base");
    assert_eq!(first["view"]["type"], "view");
    let auth = &first["auth"];
    assert_eq!(auth["type"], "auth");
    assert_eq!(
        auth["authToken"]["duration"], 432000,
        "the auth template carries the default token config: {first}"
    );
    assert!(
        auth["authToken"].get("secret").is_none(),
        "the scaffold never prints a secret: {first}"
    );
    assert_eq!(auth["passwordAuth"]["enabled"], true, "{first}");
    let indexes = auth["indexes"].as_array().expect("auth indexes");
    assert!(!indexes.is_empty(), "the auth template has its indexes");

    // A second call gets fresh random index names.
    let reply = corpus.get("/api/collections/meta/scaffolds").await;
    assert_eq!(reply.status, 200, "second scaffolds call: {}", reply.text());
    let second = reply.json();
    assert_ne!(
        first["auth"]["indexes"], second["auth"]["indexes"],
        "the auth index names are regenerated per request"
    );
    assert_eq!(second["auth"]["id"], "");

    // Guest: superuser-only.
    let reply = crate::get(&corpus.app, "/api/collections/meta/scaffolds").await;
    assert_eq!(reply.status, 401, "guest scaffolds: {}", reply.text());
    assert_eq!(reply.json()["data"], json!({}));
}
