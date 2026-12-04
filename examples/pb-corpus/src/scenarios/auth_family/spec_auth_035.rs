// id: spec-platform-auth-013
// pb_ref: POST /api/collections/{collection}/request-email-change — apis/record_auth_email_change_request.go:12
// design intent: requires the current same-collection auth token, validates the
// requested `newEmail` (format, not the current one, not already taken), stores
// a pending `emailChange` JWT and mails the confirmation link to the new
// address. The record's email is only swapped on confirmation, and the token
// JWT carries `{email, newEmail}` so the confirm endpoint can address both
// sides of the change.
//
// 场景摘要：Authed POST `{newEmail}` → 204 and mail; duplicate newEmail → 400;
// guest → 401; record.email unchanged before confirmation; the token JWT
// carries `newEmail`.

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::MailerRecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    TokenLog, capture_email_change_tokens, db_text, jwt_claims, login_token, post_json_authorized,
    register_user,
};

/// Captures the pending change's recipient and skips the transport.
struct PendingChangeMailHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-035",
    MailerRecordEmailChangeSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for PendingChangeMailHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        if let Some(new_email) = event
            .meta
            .get("newEmail")
            .and_then(serde_json::Value::as_str)
        {
            self.log
                .lock()
                .expect("recipient log")
                .push(new_email.to_owned());
        }
        event.skip_send = true;
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_035_request_email_change_validates_and_mails_a_pending_change() {
    let tokens: TokenLog = Arc::default();
    let recipients: Arc<Mutex<Vec<String>>> = Arc::default();
    let (token_sink, recipient_sink) = (Arc::clone(&tokens), Arc::clone(&recipients));
    let app = boot_with_app(move |app| {
        capture_email_change_tokens(app.hooks_mut(), token_sink);
        pending_change_mail_hook_with_instance_mailer_record_email_change_send(
            app.hooks_mut(),
            PendingChangeMailHook {
                log: recipient_sink,
            },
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
    let change_token = tokens
        .lock()
        .expect("email change token log")
        .first()
        .expect("the change mail carried a token")
        .clone();
    let claims = jwt_claims(&change_token);
    assert_eq!(claims["type"], json!("emailChange"));
    assert_eq!(claims["id"], json!(user_id));
    assert_eq!(claims["email"], json!("before@corpus.local"));
    assert_eq!(claims["newEmail"], json!("after@corpus.local"));
    assert_eq!(
        recipients.lock().expect("recipient log").as_slice(),
        ["after@corpus.local"],
        "the confirmation mail goes to the requested address"
    );
    assert_eq!(recipients.lock().expect("recipient log").len(), 1);
    assert_eq!(
        db_text(&app, "SELECT email FROM users WHERE id = ?1", &user_id).await,
        "before@corpus.local",
        "the change is pending until confirmation"
    );

    // A taken address is a validation error.
    register_user(&app, "users", "taken@corpus.local", "secret123").await;
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "taken@corpus.local" }),
        &auth_token,
    )
    .await;
    assert_eq!(reply.status, 400, "taken address: {}", reply.text());
    assert_eq!(
        reply.json()["data"]["newEmail"]["code"],
        json!("validation_invalid_new_email")
    );

    // A guest never reaches the form.
    let reply = post_json(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "guest@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 401, "guest: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The request requires valid record authorization token.")
    );
    assert_eq!(recipients.lock().expect("recipient log").len(), 1);
}
