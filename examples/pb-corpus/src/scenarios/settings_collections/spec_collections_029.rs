// id: spec-platform-collections-009
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L225-L225
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:225
// go: `GET /api/collections/meta/oauth2-providers` returns the built-in OAuth2
//     provider metadata (name, display name, logo) used by the dashboard's
//     provider picker. The order is deterministic across calls and the payload
//     carries no secrets. Superuser-only.
//
// Design intent: the auth-collection editor renders its provider grid from this
// endpoint. The scenario pins the stable list, the per-provider fields and the
// guest rejection.

use serde_json::json;

use super::Corpus;

#[tokio::test]
async fn spec_collections_029() {
    let corpus = Corpus::boot(|_| {}).await;

    let reply = corpus.get("/api/collections/meta/oauth2-providers").await;
    assert_eq!(reply.status, 200, "providers: {}", reply.text());
    let providers = reply.json();
    let providers = providers.as_array().expect("providers array");
    let names: Vec<&str> = providers
        .iter()
        .map(|provider| provider["name"].as_str().expect("provider name"))
        .collect();
    for expected in ["google", "github", "oidc"] {
        assert!(
            names.contains(&expected),
            "missing provider {expected}: {names:?}"
        );
    }
    for provider in providers {
        assert!(
            provider["displayName"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "{provider}"
        );
        assert!(
            provider["logo"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "{provider}"
        );
        assert!(
            provider.get("secret").is_none(),
            "the metadata carries no secrets: {provider}"
        );
    }

    // Deterministic order across calls.
    let reply = corpus.get("/api/collections/meta/oauth2-providers").await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.json(),
        json!(providers),
        "the provider order is stable"
    );

    // Guest: superuser-only.
    let reply = crate::get(&corpus.app, "/api/collections/meta/oauth2-providers").await;
    assert_eq!(reply.status, 401, "guest providers: {}", reply.text());
}
