// id: spec-auth-020
// pb_ref: OnRecordConfirmEmailChangeRequest — apis/record_auth_email_change_confirm.go:40
// design intent: the confirmation hook can rewrite `event.new_email`, and the
// default chain stores the value read back after the chain — a handler may
// therefore redirect the confirmed address (PocketBase's mutable
// `e.NewEmail`). The new address used by the flow comes from the signed token
// claim (`newEmail`), never from the request body, so a client cannot override
// it by submitting its own `newEmail` field.
//
// 场景摘要：在 hook 里改写 event.new_email，断言落库 email 就是改写值（可改）；
// 再在请求体里塞 newEmail 字段，断言它被忽略（仍以 token claim 为准）。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordConfirmEmailChangeRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    MailLog, TokenLog, capture_and_skip_mails, capture_email_change_tokens, db_text, login_token,
    post_json_authorized, register_user,
};

/// Rewrites the confirmed address before the default write.
struct ConfirmEmailChangeRewriteHook {
    log: Arc<Mutex<Vec<(String, String)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-020",
    RecordConfirmEmailChangeRequest,
    tags = ["users"]
)]
impl Hook<RecordConfirmEmailChangeRequestEvent> for ConfirmEmailChangeRewriteHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordConfirmEmailChangeRequestEvent>,
    ) -> Result<(), Error> {
        let token_new_email = ctx.event().new_email.clone().unwrap_or_default();
        // The rewrite a handler is allowed to make.
        ctx.event_mut().new_email = Some("rewritten@corpus.local".to_owned());
        let rewritten = ctx.event().new_email.clone().unwrap_or_default();
        self.log
            .lock()
            .expect("confirm email change log")
            .push((token_new_email, rewritten));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_020_confirm_email_change_stores_the_hook_rewrite_and_ignores_the_body() {
    let tokens: TokenLog = Arc::default();
    let mails: MailLog = Arc::default();
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let (token_sink, mail_sink, seen_sink) =
        (Arc::clone(&tokens), Arc::clone(&mails), Arc::clone(&seen));
    let app = boot_with_app(move |app| {
        capture_email_change_tokens(app.hooks_mut(), token_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        confirm_email_change_rewrite_hook_with_instance_record_confirm_email_change_request(
            app.hooks_mut(),
            ConfirmEmailChangeRewriteHook { log: seen_sink },
        );
    })
    .await;
    let user = register_user(&app, "users", "token@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let auth_token = login_token(&app, "users", "token@corpus.local", "secret123").await;
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "claim@corpus.local" }),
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

    // The body's `newEmail` is not part of the confirm form; the handler's
    // rewrite is what the default writes.
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-email-change",
        json!({
            "token": token,
            "password": "secret123",
            "newEmail": "body@corpus.local",
        }),
    )
    .await;
    assert_eq!(reply.status, 204, "confirm email change: {}", reply.text());
    assert_eq!(
        seen.lock().expect("confirm email change log").as_slice(),
        [(
            "claim@corpus.local".to_owned(),
            "rewritten@corpus.local".to_owned()
        )],
        "the hook observes the token claim and its rewrite"
    );
    assert_eq!(
        db_text(&app, "SELECT email FROM users WHERE id = ?1", &user_id).await,
        "rewritten@corpus.local",
        "the handler's rewrite is the stored address"
    );
    assert_ne!(
        db_text(&app, "SELECT email FROM users WHERE id = ?1", &user_id).await,
        "body@corpus.local",
        "the request body field is ignored"
    );
}
