// id: auth-009
// source: iamelevich/pocketbase-plugin-telegram-auth
//         https://github.com/iamelevich/pocketbase-plugin-telegram-auth/blob/264ef7d749e54fb5088c93ffbcf1117d543b914e/plugin.go#L150-L158
//         (MIT, 264ef7d749e54fb5088c93ffbcf1117d543b914e)
// license: MIT, commit 264ef7d749e54fb5088c93ffbcf1117d543b914e
// pb_ref: plugin.go:150-158 (`auth.Providers["telegram"] = func()
//         auth.Provider { provider := &telegramProvider{};
//         provider.SetDisplayName("Telegram"); ...; return provider }`).
//
// design intent (from the PocketBase source): PocketBase keeps OAuth2 provider
// kinds in the package-level `auth.Providers` map. A plugin registers its own
// kind under a new name; a collection that enables that provider name then
// resolves the registered kind at request time. An unknown/unregistered name is
// skipped by `/auth-methods` and rejected by `/auth-with-oauth2` (the provider
// entry itself is what enables it).
//
// Ferrobase mapping: `ferrobase_auth::providers::AuthProviders` is the same
// process-global registry and wins over the built-in table
// (`provider_from_config` → `providers::resolve`). The scenario registers a
// `telegram` kind whose endpoints point at the scenario's loopback OAuth2 mock,
// then:
//  * `/auth-methods` hides the configured provider while the kind is
//    unregistered, and lists it (display name + auth URL) once registered;
//  * `/auth-with-oauth2` completes a real code exchange/user-info/login through
//    the registered kind (`meta.isNew` true for the first login, false for the
//    returning provider account);
//  * an unconfigured/unregistered provider name answers the PocketBase 400
//    `validation_invalid_provider` envelope.
//
// deferred: the Telegram provider's own network validation (the plugin's
// custom endpoint); this row's subject is the provider registry.

use ferrobase_auth::oauth2::{OAuth2Provider, ProviderDefaults};
use ferrobase_auth::providers::AuthProviders;
use ferrobase_core::ChainEvent;
use ferrobase_schema::OAuth2ProviderConfig;
use serde_json::{Map, Value, json};

use std::sync::{Arc, Mutex};

use crate::{boot_with, get, post_json};

use super::{MockOAuth2Provider, create_auth_collection};

/// Unregisters the scenario's provider even when an assertion panics (the
/// registry is process-global, like PocketBase's map).
struct ProvidersGuard;

impl Drop for ProvidersGuard {
    fn drop(&mut self) {
        AuthProviders::unregister("telegram");
    }
}

/// The provider kind a Telegram-style plugin would register.
fn telegram_kind() -> OAuth2Provider {
    OAuth2Provider::from_defaults(&ProviderDefaults {
        name: "telegram",
        display_name: "Telegram",
        auth_url: "",
        token_url: "",
        user_info_url: "",
        scopes: &["profile"],
        pkce: false,
        order: 200,
        upstream: false,
    })
}

/// Collection-side config pointing the registered kind at the loopback mock.
fn telegram_config(mock: &MockOAuth2Provider) -> OAuth2ProviderConfig {
    OAuth2ProviderConfig {
        pkce: None,
        name: "telegram".to_owned(),
        client_id: "corpus-telegram-client".to_owned(),
        client_secret: "corpus-telegram-secret".to_owned(),
        auth_url: format!("{}/authorize", mock.base_url),
        token_url: format!("{}/token", mock.base_url),
        user_info_url: format!("{}/user", mock.base_url),
        display_name: String::new(),
        extra: Map::new(),
    }
}

/// Reads the `oauth2.providers` array of `/auth-methods`.
fn oauth2_providers(body: &Value) -> Vec<Value> {
    body["oauth2"]["providers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

// id: auth-009
#[tokio::test]
async fn auth_009_custom_provider_registry_drives_methods_and_oauth2_login() {
    let mock = MockOAuth2Provider::start(Some("Telegram User")).await;
    // Capture the provider user info the registered kind produced.
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with(move |hooks| {
        hooks.on_record_auth_with_oauth2_request.bind(move |event| {
            let sink = Arc::clone(&sink);
            sink.lock().expect("oauth2 meta").push(event.meta.clone());
            Box::pin(async move { event.next().await })
        });
    })
    .await;

    // An auth collection that enables a `telegram` provider entry.
    let mut collection = (*create_auth_collection(&app, "accounts").await).clone();
    let old = collection.clone();
    {
        let options = collection
            .options
            .as_auth_mut()
            .expect("accounts is an auth collection");
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![telegram_config(&mock)]);
    }
    app.app()
        .save_collection(&mut collection, Some(&old))
        .await
        .expect("enable the telegram provider on accounts");

    // Configured but unregistered: PocketBase skips the kind it cannot init.
    let reply = get(&app, "/api/collections/accounts/auth-methods").await;
    assert_eq!(reply.status, 200, "auth-methods: {}", reply.text());
    assert_eq!(reply.json()["oauth2"]["enabled"], json!(true));
    assert!(
        oauth2_providers(&reply.json()).is_empty(),
        "an unregistered provider kind is not listed: {}",
        reply.json()["oauth2"]
    );

    // Register the custom kind, exactly like the plugin's map assignment.
    let replaced = AuthProviders::register_provider("telegram", telegram_kind());
    assert!(!replaced, "a brand-new provider name");
    let _guard = ProvidersGuard;

    let reply = get(&app, "/api/collections/accounts/auth-methods").await;
    assert_eq!(reply.status, 200, "auth-methods: {}", reply.text());
    let body = reply.json();
    let providers = oauth2_providers(&body);
    assert_eq!(providers.len(), 1, "the registered kind is listed: {body}");
    assert_eq!(providers[0]["name"], json!("telegram"));
    assert_eq!(
        providers[0]["displayName"],
        json!("Telegram"),
        "the registered kind supplies the display name"
    );
    assert!(
        providers[0]["authURL"]
            .as_str()
            .is_some_and(|url| url.starts_with(&mock.base_url)),
        "the collection config supplies the endpoints: {}",
        providers[0]
    );
    let legacy = body["authProviders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0]["name"], json!("telegram"));

    // The real login flow uses the registered kind: token exchange + user info.
    let reply = post_json(
        &app,
        "/api/collections/accounts/auth-with-oauth2",
        json!({
            "provider": "telegram",
            "code": "telegram-code-1",
            // PocketBase merges `createData` into the record payload. The
            // custom provider kind's user info is trusted for `id`/`name`; the
            // email-trust gate denies unknown provider names, so the profile
            // email travels through the form value (the plugin's own endpoint
            // would submit it the same way).
            "createData": { "email": "oauth@corpus.local" },
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "oauth2 login: {}", reply.text());
    let first = reply.json();
    assert_eq!(first["meta"]["isNew"], json!(true));
    assert_eq!(first["record"]["email"], json!("oauth@corpus.local"));
    let record_id = first["record"]["id"]
        .as_str()
        .expect("the response carries the created record")
        .to_owned();
    assert!(
        first["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "the custom provider login issues a record token"
    );

    // The registered kind supplied the provider user info the flow used.
    let metas = seen.lock().expect("oauth2 meta").clone();
    assert_eq!(metas.len(), 1, "the hook fires once for the first login");
    assert_eq!(metas[0]["id"], json!("provider-user-1"));
    assert_eq!(metas[0]["name"], json!("Telegram User"));
    assert_eq!(metas[0]["rawUser"]["email"], json!("oauth@corpus.local"));

    // A returning provider account resolves the linked record.
    let reply = post_json(
        &app,
        "/api/collections/accounts/auth-with-oauth2",
        json!({
            "provider": "telegram",
            "code": "telegram-code-2",
            "createData": { "email": "oauth@corpus.local" },
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "second login: {}", reply.text());
    assert_eq!(reply.json()["meta"]["isNew"], json!(false));
    assert_eq!(reply.json()["record"]["id"], record_id);

    // A name that is not configured/enabled is PocketBase's 400 envelope; this
    // is also the unregistered-name path when the collection does not list it.
    let reply = post_json(
        &app,
        "/api/collections/accounts/auth-with-oauth2",
        json!({ "provider": "not-registered", "code": "x" }),
    )
    .await;
    assert_eq!(reply.status, 400, "body: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        "An error occurred while loading the submitted data."
    );
    assert_eq!(
        reply.json()["data"]["provider"]["code"],
        "validation_invalid_provider"
    );
    assert_eq!(
        reply.json()["data"]["provider"]["message"],
        "Provider with name not-registered is missing or is not enabled."
    );
}
