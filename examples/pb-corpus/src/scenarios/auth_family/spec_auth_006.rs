// id: spec-auth-006
// pb_ref: OnRecordConfirmPasswordResetRequest — apis/record_auth_password_reset_confirm.go:39
// design intent: confirming a reset fires the hook after the token and the new
// password/confirmation were validated and before the password is written. The
// default chain sets the new bcrypt hash, rotates the record's `tokenKey` (which
// invalidates other sessions and pending OTPs) and marks an unverified record
// verified when the reset token was issued for its current email.
//
// 场景摘要：用合法 token POST /confirm-password-reset 断言 204；用旧密码登录
// 断言 400、用新密码断言 200；对未验证记录断言重置后 verified==true（token
// email 一致时）。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordConfirmPasswordResetRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    TokenLog, capture_and_skip_mails, capture_password_reset_tokens, login, register_user,
};

/// Captures the plaintext of an applied password reset before the write.
struct ConfirmPasswordResetHook {
    log: Arc<Mutex<Vec<(String, String, bool)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-006",
    RecordConfirmPasswordResetRequest,
    tags = ["users"]
)]
impl Hook<RecordConfirmPasswordResetRequestEvent> for ConfirmPasswordResetHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordConfirmPasswordResetRequestEvent>,
    ) -> Result<(), Error> {
        let event = ctx.event();
        // The plaintext the handler would hash: mutable before `next()`.
        let password = event.password.clone().unwrap_or_default();
        let record_email = event
            .record
            .as_ref()
            .map(|record| record.get_str("email"))
            .unwrap_or_default();
        let verified = event
            .record
            .as_ref()
            .is_some_and(|record| record.get_bool("verified"));
        self.log
            .lock()
            .expect("confirm reset log")
            .push((password, record_email, verified));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_006_confirm_password_reset_applies_the_new_password_and_verifies_the_email() {
    let tokens: TokenLog = Arc::default();
    let mails: super::MailLog = Arc::default();
    let seen: Arc<Mutex<Vec<(String, String, bool)>>> = Arc::default();
    let (token_sink, mail_sink, seen_sink) =
        (Arc::clone(&tokens), Arc::clone(&mails), Arc::clone(&seen));
    let app = boot_with_app(move |app| {
        capture_password_reset_tokens(app.hooks_mut(), token_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        confirm_password_reset_hook_with_instance_record_confirm_password_reset_request(
            app.hooks_mut(),
            ConfirmPasswordResetHook { log: seen_sink },
        );
    })
    .await;
    let user = register_user(&app, "users", "confirm@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    assert_eq!(
        user["verified"],
        json!(false),
        "the HTTP signup leaves the record unverified"
    );

    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "confirm@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "reset request: {}", reply.text());
    let token = tokens
        .lock()
        .expect("password reset token log")
        .first()
        .expect("the reset mail carried a token")
        .clone();

    let reply = post_json(
        &app,
        "/api/collections/users/confirm-password-reset",
        json!({
            "token": token,
            "password": "brand-new-password",
            "passwordConfirm": "brand-new-password",
        }),
    )
    .await;
    assert_eq!(reply.status, 204, "confirm reset: {}", reply.text());

    // The hook observed the plaintext and the resolved record before the write.
    {
        let captured = seen.lock().expect("confirm reset log");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, "brand-new-password");
        assert_eq!(captured[0].1, "confirm@corpus.local");
    }

    let reply = login(&app, "users", "confirm@corpus.local", "secret123").await;
    assert_eq!(
        reply.status,
        400,
        "the old password is gone: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!("Failed to authenticate."));

    let reply = login(&app, "users", "confirm@corpus.local", "brand-new-password").await;
    assert_eq!(
        reply.status,
        200,
        "the new password logs in: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["record"]["verified"],
        json!(true),
        "a reset confirmed with a token for the record's own email verifies it"
    );
    assert_eq!(reply.json()["record"]["id"], json!(user_id));

    // The reset rotated the tokenKey: the same token cannot be replayed.
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-password-reset",
        json!({
            "token": token,
            "password": "replay-password",
            "passwordConfirm": "replay-password",
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "replayed reset token: {}", reply.text());
}
