// id: spec-auth-010
// pb_ref: OnRecordConfirmEmailChangeRequest — apis/record_auth_email_change_confirm.go:40
// design intent: confirming an email change fires the hook after the token and
// the account password were verified and before the new address is written. The
// default chain sets the email, marks the record verified, rotates `tokenKey`
// (invalidating the old sessions) and answers `204`. The new address comes from
// the token claim (`newEmail`), never from a request body field.
//
// 场景摘要：用确认 token + 当前密码 POST /confirm-email-change 断言 204；断言
// 记录 email 变为新地址且 verified==true；用旧邮箱登录断言 400、新邮箱断言
// 200。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordConfirmEmailChangeRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    MailLog, TokenLog, capture_and_skip_mails, capture_email_change_tokens, db_text, login,
    login_token, post_json_authorized, register_user,
};

/// Captures the confirmation payload before the address is written.
struct ConfirmEmailChangeCaptureHook {
    log: Arc<Mutex<Vec<(String, String, bool)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-010",
    RecordConfirmEmailChangeRequest,
    tags = ["users"]
)]
impl Hook<RecordConfirmEmailChangeRequestEvent> for ConfirmEmailChangeCaptureHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordConfirmEmailChangeRequestEvent>,
    ) -> Result<(), Error> {
        let event = ctx.event();
        let new_email = event.new_email.clone().unwrap_or_default();
        let current_email = event
            .record
            .as_ref()
            .map(|record| record.get_str("email"))
            .unwrap_or_default();
        let verified = event
            .record
            .as_ref()
            .is_some_and(|record| record.get_bool("verified"));
        self.log.lock().expect("confirm email change log").push((
            new_email,
            current_email,
            verified,
        ));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_010_confirm_email_change_swaps_the_address_and_verifies_the_record() {
    let tokens: TokenLog = Arc::default();
    let mails: MailLog = Arc::default();
    let seen: Arc<Mutex<Vec<(String, String, bool)>>> = Arc::default();
    let (token_sink, mail_sink, seen_sink) =
        (Arc::clone(&tokens), Arc::clone(&mails), Arc::clone(&seen));
    let app = boot_with_app(move |app| {
        capture_email_change_tokens(app.hooks_mut(), token_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        confirm_email_change_capture_hook_with_instance_record_confirm_email_change_request(
            app.hooks_mut(),
            ConfirmEmailChangeCaptureHook { log: seen_sink },
        );
    })
    .await;
    let user = register_user(&app, "users", "before@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let auth_token = login_token(&app, "users", "before@corpus.local", "secret123").await;

    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "after@corpus.local" }),
        &auth_token,
    )
    .await;
    assert_eq!(reply.status, 204, "email change request: {}", reply.text());
    let token = tokens
        .lock()
        .expect("email change token log")
        .first()
        .expect("the change mail carried a token")
        .clone();

    let reply = post_json(
        &app,
        "/api/collections/users/confirm-email-change",
        json!({ "token": token, "password": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, 204, "confirm email change: {}", reply.text());
    assert_eq!(
        db_text(&app, "SELECT email FROM users WHERE id = ?1", &user_id).await,
        "after@corpus.local",
        "the new address is stored"
    );
    assert_eq!(
        db_text(&app, "SELECT verified FROM users WHERE id = ?1", &user_id).await,
        "1",
        "the confirmed address is marked verified"
    );
    {
        let captured = seen.lock().expect("confirm email change log");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, "after@corpus.local");
        assert_eq!(captured[0].1, "before@corpus.local");
        assert!(!captured[0].2, "the record was unverified");
    }

    let reply = login(&app, "users", "before@corpus.local", "secret123").await;
    assert_eq!(
        reply.status,
        400,
        "the old address is gone: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!("Failed to authenticate."));
    let reply = login(&app, "users", "after@corpus.local", "secret123").await;
    assert_eq!(
        reply.status,
        200,
        "the new address logs in: {}",
        reply.text()
    );
    assert_eq!(reply.json()["record"]["id"], json!(user_id));

    // The token key rotated, so the change token cannot be replayed.
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-email-change",
        json!({ "token": token, "password": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, 400, "replayed change token: {}", reply.text());
}
