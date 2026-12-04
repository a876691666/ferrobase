// id: spec-platform-auth-003
// pb_ref: GET /api/collections/{collection}/auth-methods — apis/record_auth_methods.go:83
// design intent: the endpoint returns the *enabled* auth methods of an auth
// collection: `password` (with its identity fields), `oauth2` (with the
// configured providers and their auth URLs), `otp`, `mfa` (enabled/duration)
// and the legacy `authProviders` array. Methods that are off are still present
// in the body with `enabled: false`, so a client can render a stable form.

use serde_json::json;

use crate::boot_with;

use super::{MockOAuth2Provider, configure_users};

#[tokio::test]
async fn spec_auth_025_auth_methods_reports_every_configured_method() {
    let provider = MockOAuth2Provider::start(Some("Methods User")).await;
    let app = boot_with(|_| {}).await;
    configure_users(&app, |options| {
        options.otp.enabled = true;
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![provider.provider_config()]);
        options.mfa.enabled = false;
    })
    .await;

    let reply = crate::get(&app, "/api/collections/users/auth-methods").await;
    assert_eq!(reply.status, 200, "auth-methods: {}", reply.text());
    let body = reply.json();

    assert_eq!(
        body["password"]["enabled"],
        json!(true),
        "the users collection allows password auth by default"
    );
    assert_eq!(body["password"]["identityFields"], json!(["email"]));
    assert_eq!(body["emailPassword"], json!(true));
    assert_eq!(body["usernamePassword"], json!(false));

    assert_eq!(body["otp"]["enabled"], json!(true));
    assert_eq!(body["otp"]["duration"], json!(180));
    assert_eq!(body["mfa"]["enabled"], json!(false));
    assert_eq!(
        body["mfa"]["duration"],
        json!(0),
        "a disabled MFA reports duration 0"
    );

    assert_eq!(body["oauth2"]["enabled"], json!(true));
    let providers = body["oauth2"]["providers"]
        .as_array()
        .expect("oauth2.providers is an array");
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0]["name"], json!("facebook"));
    assert!(
        providers[0]["authURL"]
            .as_str()
            .is_some_and(|url| url.starts_with(&provider.base_url)),
        "the provider entry carries the configured auth URL: {}",
        providers[0]
    );

    let legacy = body["authProviders"]
        .as_array()
        .expect("authProviders is the legacy array");
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0]["name"], json!("facebook"));
}
