// id: spec-mailer-003
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/mails/record.go#L160-L160
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: mails/record.go:160
// go: `SendRecordPasswordReset` signs the one-shot reset token, renders the
//     reset template, builds a message whose `To` is `record.Email()` and fires
//     `app.OnMailerRecordPasswordResetSend()` with
//     `e.Meta["token"] = token`. The handler runs after the render and before
//     the transport.
//     Forward mapping: `OnMailerRecordPasswordResetSend` ->
//     `hooks.on_mailer_record_password_reset_send`,
//     `e.Meta["token"]` -> `MailerRecordEvent::meta["token"]`,
//     `e.Record.Email()` -> `event.record.get_str("email")`.
//
// Delivery timing: PocketBase fires the verification/reset mail in the
// background; Ferrobase renders and delivers it synchronously inside
// `request-password-reset` while keeping the endpoint's response contract. The assertions
// below therefore run immediately after the response, which is stricter than
// the Go source's timing and equal to it on every observable field.
//
// Design intent: an extension that builds its own reset link (branded page,
// different host, relay) reads the token from the hook meta. The token must be
// the *live* one: it is asserted by resolving it on the real
// `/confirm-password-reset` endpoint and then logging in with the new
// password — the observable equivalent of PocketBase's
// `findAuthRecordByToken(token, passwordReset)`.

use std::sync::{Arc, Mutex};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerRecordEvent};
use serde_json::json;

use crate::scenarios::mailer_cron::{install_memory_mailer, seed_user};
use crate::{boot_with_app, post_json};

/// What the flow hook observed for the one rendered reset mail.
#[derive(Debug, Default)]
struct Seen {
    token: String,
    to: String,
    record_id: String,
    record_email: String,
}

/// Captures the reset token and the recipient from the rendered reset mail.
///
/// Stateful: the assertion reads the sink after the request returned, so the
/// handler owns the log instead of relying on `Default`.
struct ResetTokenHook {
    seen: Arc<Mutex<Seen>>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_spec_003",
    MailerRecordPasswordResetSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for ResetTokenHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        // Scoped so the `MutexGuard` is released before the chain continue:
        // the handler future has to stay `Send`.
        {
            let mut seen = self.seen.lock().expect("mailer hook log");
            seen.token = event
                .meta
                .get("token")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned();
            seen.to = event
                .message
                .to
                .first()
                .map(|address| address.address.clone())
                .unwrap_or_default();
            seen.record_id = event.record.id().to_owned();
            seen.record_email = event.record.get_str("email");
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_mailer_003() {
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        // Stateful handler: the instance comes from the caller.
        reset_token_hook_with_instance_mailer_record_password_reset_send(
            app.hooks_mut(),
            ResetTokenHook { seen: sink },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());
    seed_user(&app, "u00000000000003", "reset-user@example.com", true).await;

    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "reset-user@example.com" }),
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "the reset endpoint keeps its 204 contract: {}",
        reply.text()
    );

    let (token, record_id) = {
        let seen = seen.lock().expect("mailer hook log");
        assert!(
            !seen.token.is_empty(),
            "OnMailerRecordPasswordResetSend must expose the reset token in meta"
        );
        assert_eq!(
            seen.record_email, "reset-user@example.com",
            "the hook sees the record the token was signed for"
        );
        assert_eq!(
            seen.to, "reset-user@example.com",
            "the reset mail recipient is the record email"
        );
        (seen.token.clone(), seen.record_id.clone())
    };

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "exactly one reset mail");
    assert_eq!(sent[0].to.len(), 1);
    assert_eq!(sent[0].to[0].address, "reset-user@example.com");

    // The captured token really addresses the same record: it confirms a new
    // password, and that password authenticates the record (PocketBase's
    // `findAuthRecordByToken(token, "passwordReset")` round-trip).
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-password-reset",
        json!({
            "token": token,
            "password": "corpus-password-2",
            "passwordConfirm": "corpus-password-2",
        }),
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "the hook token confirms a password reset: {}",
        reply.text()
    );

    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-password",
        json!({ "identity": "reset-user@example.com", "password": "corpus-password-2" }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "the reset password authenticates the same record: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["record"]["id"].as_str(),
        Some(record_id.as_str()),
        "the token resolved to the hook's record"
    );
}
