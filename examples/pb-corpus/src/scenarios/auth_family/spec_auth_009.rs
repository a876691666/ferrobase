// id: spec-auth-009
// pb_ref: OnRecordRequestEmailChangeRequest — apis/record_auth_email_change_request.go:41
// design intent: an authenticated user requests an email change; the hook fires
// after the new address passed validation and before the confirmation mail is
// sent. `event.new_email` is mutable, so a handler can redirect the
// confirmation (the token claim follows the event). The stored record is
// untouched until the confirmation endpoint is called; a taken address is
// rejected before the hook, and a guest never reaches it because the route
// requires a same-collection auth token.
//
// 场景摘要：带 auth POST /request-email-change（newEmail 未被占用）断言 204、
// mailer 1 封且收件人是新邮箱、记录旧邮箱未变；不带头断言 401 且 hook 0 次
// （RequireSameCollectionContextAuth）。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::MailerRecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    TokenLog, capture_email_change_tokens, db_text, login_token, post_json_authorized,
    register_user,
};

/// Captures the email-change mail target and skips the transport.
struct EmailChangeRecipientHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-009",
    MailerRecordEmailChangeSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for EmailChangeRecipientHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        // The mail target is stored on `meta.newEmail`; `event.message` also
        // carries the rendered subject/body.
        let new_email = event
            .meta
            .get("newEmail")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.log
            .lock()
            .expect("email change recipient log")
            .push(new_email);
        event.skip_send = true;
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_009_request_email_change_mails_the_new_address_and_keeps_the_old_one() {
    let tokens: TokenLog = Arc::default();
    let recipients: Arc<Mutex<Vec<String>>> = Arc::default();
    let (token_sink, recipient_sink) = (Arc::clone(&tokens), Arc::clone(&recipients));
    let app = boot_with_app(move |app| {
        capture_email_change_tokens(app.hooks_mut(), token_sink);
        email_change_recipient_hook_with_instance_mailer_record_email_change_send(
            app.hooks_mut(),
            EmailChangeRecipientHook {
                log: recipient_sink,
            },
        );
    })
    .await;
    let user = register_user(&app, "users", "old@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let token = login_token(&app, "users", "old@corpus.local", "secret123").await;

    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "new@corpus.local" }),
        &token,
    )
    .await;
    assert_eq!(reply.status, 204, "email change request: {}", reply.text());
    assert_eq!(
        recipients.lock().expect("recipient log").as_slice(),
        ["new@corpus.local"],
        "the confirmation mail goes to the new address"
    );
    assert_eq!(
        tokens.lock().expect("email change token log").len(),
        1,
        "the mail carries the confirmation token"
    );
    assert_eq!(
        db_text(&app, "SELECT email FROM users WHERE id = ?1", &user_id).await,
        "old@corpus.local",
        "the address only changes on confirmation"
    );

    // A guest is rejected by RequireSameCollectionContextAuth before the hook.
    let reply = post_json(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "guest-attempt@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 401, "guest request: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The request requires valid record authorization token.")
    );
    assert_eq!(
        recipients.lock().expect("recipient log").len(),
        1,
        "the guest attempt never produced a mail"
    );

    // A taken address is rejected during validation, before the hook.
    register_user(&app, "users", "taken@corpus.local", "secret123").await;
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "taken@corpus.local" }),
        &token,
    )
    .await;
    assert_eq!(reply.status, 400, "taken address: {}", reply.text());
    assert_eq!(
        reply.json()["data"]["newEmail"]["code"],
        json!("validation_invalid_new_email")
    );
    assert_eq!(
        recipients.lock().expect("recipient log").len(),
        1,
        "a rejected request sends no mail"
    );
}
