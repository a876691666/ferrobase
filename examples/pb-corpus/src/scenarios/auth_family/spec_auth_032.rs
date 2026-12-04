// id: spec-platform-auth-010
// pb_ref: POST /api/collections/{collection}/confirm-password-reset — apis/record_auth_password_reset_confirm.go:13
// design intent: validates `{token,password,passwordConfirm}` (length bounds
// from the password field, confirmation equality), applies the new bcrypt hash,
// rotates `tokenKey` (which also clears pending OTPs) and answers `204`. The
// confirmation token is single-use: a replayed token is rejected after the key
// rotation and the old password no longer authenticates.
//
// 场景摘要：Valid reset token + matching passwords → 204; old password no
// longer authenticates and the new one does; reused token → 400.

use std::sync::Arc;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{
    MailLog, TokenLog, capture_and_skip_mails, capture_password_reset_tokens, login, register_user,
};

#[tokio::test]
async fn spec_auth_032_confirm_password_reset_validates_and_is_single_use() {
    let tokens: TokenLog = Arc::default();
    let mails: MailLog = Arc::default();
    let (token_sink, mail_sink) = (Arc::clone(&tokens), Arc::clone(&mails));
    let app = boot_with(move |hooks| {
        capture_password_reset_tokens(hooks, token_sink);
        capture_and_skip_mails(hooks, mail_sink);
    })
    .await;
    register_user(&app, "users", "confirm@corpus.local", "secret123").await;
    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "confirm@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "request reset: {}", reply.text());
    let token = tokens
        .lock()
        .expect("password reset token log")
        .first()
        .expect("the reset mail carried a token")
        .clone();

    // Field validation happens before the write.
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-password-reset",
        json!({
            "token": token,
            "password": "new-password-1",
            "passwordConfirm": "mismatched-password",
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "mismatch: {}", reply.text());
    assert_eq!(
        reply.json()["data"]["passwordConfirm"]["code"],
        json!("validation_values_mismatch")
    );

    let reply = post_json(
        &app,
        "/api/collections/users/confirm-password-reset",
        json!({
            "token": token,
            "password": "new-password-1",
            "passwordConfirm": "new-password-1",
        }),
    )
    .await;
    assert_eq!(reply.status, 204, "confirm reset: {}", reply.text());

    let reply = login(&app, "users", "confirm@corpus.local", "secret123").await;
    assert_eq!(reply.status, 400, "old password: {}", reply.text());
    let reply = login(&app, "users", "confirm@corpus.local", "new-password-1").await;
    assert_eq!(reply.status, 200, "new password: {}", reply.text());

    // Single use: the tokenKey rotated, so the same token is rejected now.
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-password-reset",
        json!({
            "token": token,
            "password": "another-password-2",
            "passwordConfirm": "another-password-2",
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "reused token: {}", reply.text());
    assert_eq!(
        reply.json()["data"]["token"]["code"],
        json!("validation_invalid_token")
    );
}
