// id: spec-platform-auth-005
// pb_ref: POST /api/collections/{collection}/auth-with-password — apis/record_auth_with_password.go:17
// design intent: password login resolves the record by identity (email or
// username), verifies the bcrypt hash, enforces the collection `authRule`,
// applies the MFA/login-alert policy and returns `{token, record}` with the
// authenticated record's email visible to its owner. A wrong credential answers
// the generic `400 Failed to authenticate.`; a record that no longer satisfies
// the `authRule` answers `403 The request doesn't satisfy the collection
// requirements to authenticate.` A successful login from a new location is
// mailed the auth-alert notification.
//
// 场景摘要：Correct identity+password → 200, token JWT has `type:'auth'`,
// record.email visible; wrong password → 400 'Failed to authenticate.';
// authRule blocks → 403; new-location login sends the auth-alert mail.

use std::sync::Arc;

use ferrobase_testkit::Reply;
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::json;

use crate::boot_with;

use super::{MailLog, capture_and_skip_mails, configure_users, jwt_claims, login, register_user};

/// Sends a password login with a specific `User-Agent` (the alert origin
/// fingerprint hashes the connection IP and the user agent).
async fn login_with_user_agent(
    app: &ferrobase_testkit::TestApp,
    email: &str,
    password: &str,
    user_agent: &str,
) -> Reply {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_str(user_agent).expect("valid user agent"),
    );
    app.oneshot(
        Method::POST,
        "/api/collections/users/auth-with-password",
        Some(json!({ "identity": email, "password": password })),
        headers,
    )
    .await
}

#[tokio::test]
async fn spec_auth_027_auth_with_password_returns_the_token_enforces_the_rule_and_alerts() {
    let mails: MailLog = Arc::default();
    let mail_sink = Arc::clone(&mails);
    let app = boot_with(move |hooks| capture_and_skip_mails(hooks, mail_sink)).await;
    let user = register_user(&app, "users", "login@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    // Correct credentials: the owner sees the email even though
    // `emailVisibility` is false, and the JWT is a record-auth token.
    let reply = login(&app, "users", "login@corpus.local", "secret123").await;
    assert_eq!(reply.status, 200, "login: {}", reply.text());
    let body = reply.json();
    let token = body["token"].as_str().expect("auth token");
    let claims = jwt_claims(token);
    assert_eq!(claims["type"], json!("auth"));
    assert_eq!(claims["id"], json!(user_id));
    assert_eq!(body["record"]["id"], json!(user_id));
    assert_eq!(body["record"]["email"], json!("login@corpus.local"));

    // Wrong password: the generic, non-enumerating rejection.
    let reply = login(&app, "users", "login@corpus.local", "wrong-password").await;
    assert_eq!(reply.status, 400, "wrong password: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Failed to authenticate."));

    // The authRule is enforced after the credential check.
    configure_users(&app, |options| {
        options.auth_rule = Some("verified = true".to_owned());
    })
    .await;
    let reply = login(&app, "users", "login@corpus.local", "secret123").await;
    assert_eq!(reply.status, 403, "blocked by authRule: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The request doesn't satisfy the collection requirements to authenticate.")
    );
    configure_users(&app, |options| options.auth_rule = Some(String::new())).await;

    // A success from an already-known origin sends nothing; a new origin sends
    // the auth-alert mail.
    let reply = login(&app, "users", "login@corpus.local", "secret123").await;
    assert_eq!(reply.status, 200, "same origin: {}", reply.text());
    assert_eq!(
        mails.lock().expect("mail log").len(),
        0,
        "the first origin is recorded silently"
    );

    let reply =
        login_with_user_agent(&app, "login@corpus.local", "secret123", "spec-alert-device").await;
    assert_eq!(reply.status, 200, "new origin: {}", reply.text());
    {
        let captured = mails.lock().expect("mail log");
        assert_eq!(captured.len(), 1, "a new login origin sends one alert mail");
        assert!(
            captured[0].html.contains("spec-alert-device"),
            "the alert mail names the new device: {}",
            captured[0].html
        );
    }

    // Repeating the same origin does not alert again.
    let reply =
        login_with_user_agent(&app, "login@corpus.local", "secret123", "spec-alert-device").await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        mails.lock().expect("mail log").len(),
        1,
        "an already-known origin is silent"
    );
}
