// id: spec-mailer-004
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/mails/record.go#L198-L198
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: mails/record.go:198
// go: `SendRecordVerification` signs the verification token, renders the
//     collection's verification template and fires
//     `OnMailerRecordVerificationSend` with `e.Meta["token"] = token` before the
//     transport. `e.Message` is mutable, so an extension can rebrand the subject
//     or body; the token stays the one the confirm endpoint accepts.
//     Forward mapping: `OnMailerRecordVerificationSend` ->
//     `hooks.on_mailer_record_verification_send`,
//     `e.Meta["token"]` -> `MailerRecordEvent::meta["token"]`.
//
// Delivery timing: PocketBase fires the verification/reset mail in the
// background; Ferrobase renders and delivers it synchronously inside
// `request-verification` while keeping the endpoint's response contract. The assertions
// below therefore run immediately after the response, which is stricter than
// the Go source's timing and equal to it on every observable field.
//
// Design intent: a verification flow that routes through an external email
// provider still has to hand the *same* token to `/confirm-verification`. The
// scenario rewrites the subject inside the hook, proves the transport carried
// the rewrite to the record email, and then resolves the captured token on the
// real confirm endpoint, which is what marks the record verified.

use std::sync::{Arc, Mutex};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerRecordEvent};
use serde_json::json;

use crate::scenarios::mailer_cron::{install_memory_mailer, seed_user, stored_user_verified};
use crate::{boot_with_app, post_json};

/// What the verification hook observed and produced.
#[derive(Debug, Default)]
struct Seen {
    token: String,
    to: String,
    subject_after: String,
}

/// Captures the verification token and rewrites the rendered subject.
///
/// Stateful: the sink is read by the assertion after the request returned.
struct VerifyRebrandHook {
    seen: Arc<Mutex<Seen>>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_spec_004",
    MailerRecordVerificationSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for VerifyRebrandHook {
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
            event.message.subject = format!("[VERIFY] {}", event.message.subject);
            seen.subject_after = event.message.subject.clone();
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_mailer_004() {
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        verify_rebrand_hook_with_instance_mailer_record_verification_send(
            app.hooks_mut(),
            VerifyRebrandHook { seen: sink },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());
    seed_user(&app, "u00000000000004", "verify-user@example.com", false).await;

    let reply = post_json(
        &app,
        "/api/collections/users/request-verification",
        json!({ "email": "verify-user@example.com" }),
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "the verification endpoint keeps its 204 contract: {}",
        reply.text()
    );

    let (token, subject_after) = {
        let seen = seen.lock().expect("mailer hook log");
        assert!(
            !seen.token.is_empty(),
            "OnMailerRecordVerificationSend exposes the verification token"
        );
        assert_eq!(
            seen.to, "verify-user@example.com",
            "the verification mail recipient is the record email"
        );
        assert!(
            seen.subject_after.starts_with("[VERIFY] "),
            "the hook rewrote the rendered subject"
        );
        (seen.token.clone(), seen.subject_after.clone())
    };

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "exactly one verification mail");
    assert_eq!(
        sent[0].subject, subject_after,
        "the transport received the hook's subject"
    );
    assert!(sent[0].subject.starts_with("[VERIFY] "));
    assert_eq!(sent[0].to.len(), 1);
    assert_eq!(sent[0].to[0].address, "verify-user@example.com");

    // The rewritten mail still carries a live token: confirming it verifies the
    // same record (PocketBase's `confirm-verification` contract).
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-verification",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "the captured token confirms the verification: {}",
        reply.text()
    );
    assert!(
        stored_user_verified(&app, "u00000000000004").await,
        "confirm-verification flipped the record to verified"
    );
}
