// id: spec-platform-superuser-001
// pb_ref: Superuser IP allowlist enforcement — core/settings_model.go:125
// design intent: when `settings.superuserIPs` is non-empty, every
// superuser-authenticated request (including file/backup tokens) must come from
// a listed IP or CIDR. The check runs after the auth token is loaded: a
// superuser token from an unlisted address is `403` with the raw
// `superuser IP is not whitelisted` payload. The real client IP comes from the
// trusted-proxy headers when configured, so a proxy-resolved `10.x` address is
// accepted; guests are unaffected by the allowlist.
//
// 场景摘要：settings.superuserIPs=['10.0.0.0/8']; superuser request from
// 127.0.0.1 → 403; with a trusted-proxy header resolving to 10.1.2.3 → 200; a
// guest request is unaffected (401, not 403).

use ferrobase_testkit::TestServer;
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::json;

use crate::boot;

use super::{login_token, seed_superuser};

/// A `GET` carrying an optional bearer token and extra headers.
async fn get(
    server: &TestServer,
    path: &str,
    token: Option<&str>,
    forwarded_for: Option<&str>,
) -> ferrobase_testkit::Reply {
    let mut headers = HeaderMap::new();
    if let Some(token) = token {
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(token).expect("valid token header"),
        );
    }
    if let Some(ip) = forwarded_for {
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_str(ip).expect("valid forwarded-for header"),
        );
    }
    server.request(Method::GET, path, None, headers).await
}

#[tokio::test]
async fn spec_auth_041_superuser_ip_allowlist_rejects_unlisted_addresses() {
    let app = boot().await;
    seed_superuser(&app, "root@corpus.local", "secret123").await;
    let superuser_token = login_token(&app, "_superusers", "root@corpus.local", "secret123").await;

    let mut settings = (*app.app().settings()).clone();
    settings.superuser_ips = vec!["10.0.0.0/8".to_owned()];
    // Keep the scenario independent of the deployment defaults.
    settings.trusted_proxy.headers = vec!["X-Forwarded-For".to_owned()];
    app.app()
        .save_settings(settings)
        .await
        .expect("save the superuser IP allowlist");

    let server = TestServer::start(&app)
        .await
        .expect("start the test server");

    // Loopback is not in 10.0.0.0/8: the loaded superuser token is rejected.
    let reply = get(&server, "/api/settings", Some(&superuser_token), None).await;
    assert_eq!(reply.status, 403, "unlisted superuser IP: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("You are not allowed to perform this request.")
    );

    // A trusted proxy header resolves to an allowed address.
    let reply = get(
        &server,
        "/api/settings",
        Some(&superuser_token),
        Some("10.1.2.3"),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "whitelisted superuser IP: {}",
        reply.text()
    );
    assert!(
        reply.json().get("meta").is_some(),
        "the settings response is the real one"
    );

    // The allowlist only applies to superusers: a guest is still a plain 401.
    let reply = get(&server, "/api/settings", None, None).await;
    assert_eq!(reply.status, 401, "guest: {}", reply.text());

    server.shutdown().await;
}
