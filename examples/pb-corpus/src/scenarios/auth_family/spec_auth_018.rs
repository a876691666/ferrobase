// id: spec-auth-018
// pb_ref: OnRecordConfirmPasswordResetRequest — apis/record_auth_password_reset_confirm.go:39
// design intent: confirming a reset writes the new password and additionally
// upgrades `verified` only when the reset token's `email` claim still matches
// the record's current email. A token issued before the address changed must
// not verify the new address. The hook observes both the token and the resolved
// record before the default write.
//
// 场景摘要：对未验证记录发重置请求，随后在 confirm 之前改掉记录邮箱，再用原
// token confirm，断言 204 但 verified 仍为 false；未改邮箱的对照组断言
// verified==true。

use std::sync::Arc;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{TokenLog, capture_password_reset_tokens, db_text, db_update, register_user};

#[tokio::test]
async fn spec_auth_018_password_reset_verifies_only_when_the_token_email_still_matches() {
    let tokens: TokenLog = Arc::default();
    let token_sink = Arc::clone(&tokens);
    let app = boot_with(move |hooks| {
        capture_password_reset_tokens(hooks, token_sink);
    })
    .await;

    // -- control: the email did not change, the reset verifies the record --
    let control = register_user(&app, "users", "control@corpus.local", "secret123").await;
    let control_id = control["id"]
        .as_str()
        .expect("registered user id")
        .to_owned();
    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "control@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "control request: {}", reply.text());
    let control_token = tokens
        .lock()
        .expect("password reset token log")
        .last()
        .expect("the control mail carried a token")
        .clone();
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-password-reset",
        json!({
            "token": control_token,
            "password": "control-new-password",
            "passwordConfirm": "control-new-password",
        }),
    )
    .await;
    assert_eq!(reply.status, 204, "control confirm: {}", reply.text());
    assert_eq!(
        db_text(
            &app,
            "SELECT verified FROM users WHERE id = ?1",
            &control_id
        )
        .await,
        "1",
        "a reset with a matching token email verifies the record"
    );

    // -- changed email: the old token must not verify the new address ------
    let moved = register_user(&app, "users", "moved-old@corpus.local", "secret123").await;
    let moved_id = moved["id"].as_str().expect("registered user id").to_owned();
    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "moved-old@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "moved request: {}", reply.text());
    let moved_token = tokens
        .lock()
        .expect("password reset token log")
        .last()
        .expect("the moved mail carried a token")
        .clone();

    // The address changes after the token was issued (a raw write keeps the
    // scenario independent of the email-change confirmation flow).
    db_update(
        &app,
        "UPDATE users SET email = 'moved-new@corpus.local' WHERE id = ?1",
        &moved_id,
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/users/confirm-password-reset",
        json!({
            "token": moved_token,
            "password": "moved-new-password",
            "passwordConfirm": "moved-new-password",
        }),
    )
    .await;
    assert_eq!(reply.status, 204, "moved confirm: {}", reply.text());
    assert_eq!(
        db_text(&app, "SELECT verified FROM users WHERE id = ?1", &moved_id).await,
        "0",
        "a token for the old email must not verify the new address"
    );
    assert_eq!(
        db_text(&app, "SELECT email FROM users WHERE id = ?1", &moved_id).await,
        "moved-new@corpus.local",
        "the reset does not move the address back"
    );
    // Both reset mails were rendered and their tokens captured.
    assert_eq!(tokens.lock().expect("password reset token log").len(), 2);
}
