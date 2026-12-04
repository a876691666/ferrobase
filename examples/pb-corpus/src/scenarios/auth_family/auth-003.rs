// id: auth-003
// source: pedrozadotdev/pocketblocks
//   https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L159-L168
//   (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go (behaviour summary, AGPL — no code text): PocketBlocks hooks the "after
//     confirm email change" slot on the users collection. When the confirmation
//     succeeded it looks the record up, answers the request itself with a JSON
//     body carrying the record's current email, and stops the default
//     propagation so PocketBase's own confirmation response is not written.
//
// v0.22 -> v0.42.3 mapping: `OnRecordAfterConfirmEmailChangeRequest` (the v0.22
// name in the source) is `OnRecordConfirmEmailChangeRequest` in v0.42.3 and in
// Ferrobase: it fires after the token/password checks and before the email is
// written. "Answer the request + StopPropagation" maps to
// `HookResponseExt::set_json` plus returning *without* `event.next()`, which is
// Ferrobase's documented "the handler answered, skip the default write" path
// (`HookResponse` / the auth chain).
//
// The observable consequence therefore stays the same as the extension's: the
// client receives the handler's JSON envelope and the confirmation write is
// stopped. Because the v0.42.3 stage runs before the write, the email the
// handler reports is the record's *current* (pre-change) one — the handler
// reads `event.record`, not a post-confirmation reload.

use std::sync::{Arc, Mutex};

use ferrobase_api::HookResponseExt;
use ferrobase_core::Error;
use ferrobase_core::events::RecordConfirmEmailChangeRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use http::StatusCode;
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    TokenLog, capture_email_change_tokens, get_authorized, login_token, post_json_authorized,
    register_user,
};

/// Answers the confirmation with the record's current email and stops the
/// default write.
struct ConfirmEmailChangeAnswerHook {
    log: Arc<Mutex<Vec<(String, String)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "auth-003",
    RecordConfirmEmailChangeRequest,
    tags = ["users"]
)]
impl Hook<RecordConfirmEmailChangeRequestEvent> for ConfirmEmailChangeAnswerHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordConfirmEmailChangeRequestEvent>,
    ) -> Result<(), Error> {
        let current_email = ctx
            .event()
            .record
            .as_ref()
            .map(|record| record.get_str("email"))
            .unwrap_or_default();
        let new_email = ctx.event().new_email.clone().unwrap_or_default();
        self.log
            .lock()
            .expect("confirmation log")
            .push((current_email.clone(), new_email));
        // The Rust equivalent of `e.HttpContext.JSON(...)` +
        // `hook.StopPropagation`: answer with the record's email and never
        // reach the default confirmation write.
        ctx.event_mut()
            .set_json(StatusCode::OK, json!({ "email": current_email }))
            .expect("serialize the hook JSON response");
        Ok(())
    }
}

#[tokio::test]
async fn auth_003_confirm_email_change_can_answer_with_the_current_email() {
    let tokens: TokenLog = Arc::default();
    let confirmations: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let (token_sink, confirm_sink) = (Arc::clone(&tokens), Arc::clone(&confirmations));
    let app = boot_with_app(move |app| {
        capture_email_change_tokens(app.hooks_mut(), token_sink);
        confirm_email_change_answer_hook_with_instance_record_confirm_email_change_request(
            app.hooks_mut(),
            ConfirmEmailChangeAnswerHook { log: confirm_sink },
        );
    })
    .await;

    let user = register_user(&app, "users", "old@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let auth_token = login_token(&app, "users", "old@corpus.local", "secret123").await;

    // Arm a real email change: the flow hook captures the signed token and
    // suppresses the transport so no mail leaves the process.
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "new@corpus.local" }),
        &auth_token,
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "request-email-change response: {}",
        reply.text()
    );
    let token = tokens
        .lock()
        .expect("email-change token log")
        .first()
        .expect("the flow hook captured the confirmation token")
        .clone();

    let reply = post_json(
        &app,
        "/api/collections/users/confirm-email-change",
        json!({ "token": token, "password": "secret123" }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "the hook's stored response wins: {}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({ "email": "old@corpus.local" }),
        "the handler answers the current email in PocketBase's completion shape"
    );

    let captured = confirmations.lock().expect("confirmation log").clone();
    assert_eq!(captured.len(), 1, "the confirmation hook fires once");
    assert_eq!(captured[0].0, "old@corpus.local");
    assert_eq!(captured[0].1, "new@corpus.local");

    // The default write was skipped: the stored record still has the old email.
    let reply = get_authorized(
        &app,
        &format!("/api/collections/users/records/{user_id}"),
        &auth_token,
    )
    .await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(
        reply.json()["email"],
        json!("old@corpus.local"),
        "the stopped confirmation must not change the email"
    );
}
