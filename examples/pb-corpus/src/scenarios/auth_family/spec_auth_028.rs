// id: spec-platform-auth-006
// pb_ref: POST /api/collections/{collection}/auth-with-oauth2 — apis/record_auth_with_oauth2.go:30
// design intent: OAuth2 login exchanges the submitted provider `code` for a
// profile, links it to (or creates) the local auth record, enforces the
// collection `authRule` and returns `{token, record, meta}` (the provider user
// info, `meta.isNew` and the provider id). Provider validation happens before
// any provider call: an unknown/disabled provider name is `400` with the
// `validation_invalid_provider` field error, and a record that no longer
// satisfies the `authRule` is `403`.
//
// 场景摘要：Mock provider returns a profile; POST `{provider,code,codeVerifier}`
// → 200 `{token,record,meta}`; unknown provider → 400; AuthRule mismatch → 403.

use serde_json::json;

use crate::{boot_with, post_json};

use super::{MockOAuth2Provider, configure_users};

#[tokio::test]
async fn spec_auth_028_auth_with_oauth2_returns_the_profile_and_rejects_unknown_providers() {
    let provider = MockOAuth2Provider::start(Some("OAuth Profile")).await;
    let app = boot_with(|_| {}).await;
    configure_users(&app, |options| {
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![provider.provider_config()]);
    })
    .await;

    // Unknown provider: rejected during form validation, before the exchange.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "myspace", "code": "corpus-code" }),
    )
    .await;
    assert_eq!(reply.status, 400, "unknown provider: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["message"],
        json!("An error occurred while loading the submitted data.")
    );
    assert_eq!(
        body["data"]["provider"]["code"],
        json!("validation_invalid_provider")
    );

    // A valid provider code completes the profile link.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({
            "provider": "facebook",
            "code": "corpus-code",
            "codeVerifier": "",
            "redirectURL": "https://app.example.com/api/oauth2-redirect",
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "oauth2 login: {}", reply.text());
    let body = reply.json();
    assert!(
        body["token"].as_str().is_some_and(|token| token.len() > 20),
        "the login answers a signed token: {body}"
    );
    assert_eq!(body["record"]["email"], json!("oauth@corpus.local"));
    assert_eq!(body["record"]["name"], json!("OAuth Profile"));
    assert_eq!(body["record"]["verified"], json!(true));
    assert_eq!(body["meta"]["isNew"], json!(true));
    assert_eq!(body["meta"]["id"], json!("provider-user-1"));
    assert_eq!(body["meta"]["email"], json!("oauth@corpus.local"));

    // The authRule is re-checked on a returning login.
    configure_users(&app, |options| {
        options.auth_rule = Some("email = 'not-this@corpus.local'".to_owned());
    })
    .await;
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "facebook", "code": "second-code" }),
    )
    .await;
    assert_eq!(reply.status, 403, "blocked by authRule: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The request doesn't satisfy the collection requirements to authenticate.")
    );
}
