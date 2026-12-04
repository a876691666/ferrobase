// id: spec-platform-auth-009
// pb_ref: POST /api/collections/{collection}/request-password-reset — apis/record_auth_password_reset_request.go:16
// design intent: for a known email the endpoint creates a short-lived
// `passwordReset` JWT, renders the collection's reset template with `{TOKEN}`
// and answers `204`; it also arms the 2 minute resend lock. For an unknown
// email it answers the same `204` and sends nothing, so the endpoint cannot be
// used to enumerate accounts.
//
// 场景摘要：Known email → 204 and one mail whose body contains a token; unknown
// email → 204 with no mail.

use std::sync::Arc;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{TokenLog, capture_password_reset_tokens, jwt_claims, register_user};

#[tokio::test]
async fn spec_auth_031_request_password_reset_mails_a_reset_token_and_hides_unknown_emails() {
    let tokens: TokenLog = Arc::default();
    let token_sink = Arc::clone(&tokens);
    let app = boot_with(move |hooks| {
        capture_password_reset_tokens(hooks, token_sink);
    })
    .await;
    let user = register_user(&app, "users", "reset@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "reset@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "known email: {}", reply.text());
    let token = tokens
        .lock()
        .expect("password reset token log")
        .first()
        .expect("the reset mail carried a token")
        .clone();
    let claims = jwt_claims(&token);
    assert_eq!(claims["type"], json!("passwordReset"));
    assert_eq!(claims["id"], json!(user_id));
    assert_eq!(claims["email"], json!("reset@corpus.local"));
    assert_eq!(
        tokens.lock().expect("password reset token log").len(),
        1,
        "the reset mail carried exactly one token"
    );

    // Unknown email: the same 204, no mail.
    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "missing@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "unknown email: {}", reply.text());
    assert_eq!(
        tokens.lock().expect("password reset token log").len(),
        1,
        "an unknown email is not mailed"
    );
}
