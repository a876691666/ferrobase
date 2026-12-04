// id: spec-platform-security-001
// pb_ref: JWT sign/verify and constant-time comparisons — tools/security/jwt.go:46
// design intent: every auth/file/verification/reset token is an HS256 JWT with
// an expiry. The server signs it after a successful auth and verifies the
// signature and expiry on every later request: a token whose signature was
// tampered with is rejected (`401`), and a token past its `exp` is rejected
// even though its signature is valid. The comparison is constant time on the
// HMAC (not observable at the HTTP layer); the corpus pins the two observable
// halves — tamper and expiry.
//
// 场景摘要：NewJWT(payload, secret, 1m) verifies and exposes claims; tampering
// one byte → verify error; an expired token → error.
//
// Deviation: the corpus package does not depend on `ferrobase-auth`, so the
// scenario exercises the same JWT surface through the real endpoints (a login
// signs the token; `load_auth` verifies it) instead of calling `sign`/`verify`
// directly.

use std::time::Duration;

use serde_json::json;

use crate::boot;

use super::{configure_users, get_authorized, jwt_claims, login_token, register_user};

#[tokio::test]
async fn spec_auth_039_signed_tokens_verify_and_expire() {
    let app = boot().await;
    let user = register_user(&app, "users", "jwt@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let token = login_token(&app, "users", "jwt@corpus.local", "secret123").await;

    // The signed token exposes its claims and is accepted.
    let claims = jwt_claims(&token);
    assert_eq!(claims["id"], json!(user_id));
    assert_eq!(claims["type"], json!("auth"));
    assert!(
        claims["exp"].as_i64().is_some_and(|exp| exp > 0),
        "the token carries an expiry: {claims}"
    );
    let path = format!("/api/collections/users/records/{user_id}");
    let reply = get_authorized(&app, &path, &token).await;
    assert_eq!(reply.status, 200, "valid token: {}", reply.text());

    // Tampering with the signature invalidates it.
    let mut tampered = token.clone();
    let last = tampered.pop().expect("token has a signature segment");
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    let reply = get_authorized(&app, &path, &tampered).await;
    assert_eq!(reply.status, 401, "tampered token: {}", reply.text());

    // A token whose `exp` passed is rejected even with a valid signature.
    configure_users(&app, |options| options.auth_token.duration = 1).await;
    let short_lived = login_token(&app, "users", "jwt@corpus.local", "secret123").await;
    assert_eq!(
        jwt_claims(&short_lived)["id"],
        json!(user_id),
        "the short-lived token was signed for the record"
    );
    let reply = get_authorized(&app, &path, &short_lived).await;
    assert_eq!(reply.status, 200, "the fresh short token is valid");
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    let reply = get_authorized(&app, &path, &short_lived).await;
    assert_eq!(reply.status, 401, "expired token: {}", reply.text());
}
