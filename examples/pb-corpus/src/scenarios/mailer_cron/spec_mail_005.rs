// id: spec-mailer-005
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/mails/record.go#L239-L239
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: mails/record.go:239
// go: `SendRecordChangeEmail` addresses the confirmation mail to the **new**
//     address (`To: []mail.Address{{Address: newEmail}}`) while the rendered
//     `{RECORD:*}` placeholders still resolve against the record's current
//     values, and fires `OnMailerRecordEmailChangeSend` with
//     `e.Meta["token"]` and `e.Meta["newEmail"]`.
//     Forward mapping: `OnMailerRecordEmailChangeSend` ->
//     `hooks.on_mailer_record_email_change_send`,
//     `e.Meta["newEmail"]` -> `MailerRecordEvent::meta["newEmail"]`,
//     `e.Message.To[0]` -> `event.message.to[0]`.
//
// Delivery timing: PocketBase fires the verification/reset mail in the
// background; Ferrobase renders and delivers it synchronously inside
// `request-email-change` while keeping the endpoint's response contract. The assertions
// below therefore run immediately after the response, which is stricter than
// the Go source's timing and equal to it on every observable field.
//
// Design intent: an extension that pre-validates the new address (corporate
// domain, relay allow-list) must see the address the mail is actually going to.
// The record itself is still on the old email at this point — the swap only
// happens on `confirm-email-change` — so the scenario pins both facts, plus the
// fact that the confirmation still needs the record's own auth token.

use std::sync::{Arc, Mutex};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerRecordEvent};
use serde_json::json;

use crate::boot_with_app;
use crate::scenarios::mailer_cron::{
    install_memory_mailer, post_authorized, record_token, seed_user, stored_user_email,
};

/// What the email-change hook observed.
#[derive(Debug, Default)]
struct Seen {
    to: String,
    meta_new_email: String,
    meta_token: String,
}

/// Captures the email-change confirmation's recipient and meta payload.
///
/// Stateful: the sink is read by the assertion after the request returned.
struct EmailChangeProbeHook {
    seen: Arc<Mutex<Seen>>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_spec_005",
    MailerRecordEmailChangeSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for EmailChangeProbeHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        // Scoped so the `MutexGuard` is released before the chain continue:
        // the handler future has to stay `Send`.
        {
            let mut seen = self.seen.lock().expect("mailer hook log");
            seen.to = event
                .message
                .to
                .first()
                .map(|address| address.address.clone())
                .unwrap_or_default();
            seen.meta_new_email = event
                .meta
                .get("newEmail")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned();
            seen.meta_token = event
                .meta
                .get("token")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned();
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_mailer_005() {
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        email_change_probe_hook_with_instance_mailer_record_email_change_send(
            app.hooks_mut(),
            EmailChangeProbeHook { seen: sink },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());
    seed_user(&app, "u00000000000005", "old-email@example.com", true).await;
    let token = record_token(&app, "old-email@example.com").await;

    let reply = post_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "new-email@example.com" }),
        &token,
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "the email-change request keeps its 204 contract: {}",
        reply.text()
    );

    {
        let seen = seen.lock().expect("mailer hook log");
        assert_eq!(
            seen.to, "new-email@example.com",
            "the confirmation mail goes to the NEW address, not the record's old one"
        );
        assert_eq!(
            seen.meta_new_email, "new-email@example.com",
            "meta.newEmail is the submitted address"
        );
        assert!(
            !seen.meta_token.is_empty(),
            "meta.token carries the email-change confirmation token"
        );
    }

    assert_eq!(
        stored_user_email(&app, "u00000000000005").await,
        "old-email@example.com",
        "the record keeps the old email until the change is confirmed"
    );

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "exactly one confirmation mail");
    assert_eq!(sent[0].to.len(), 1);
    assert_eq!(sent[0].to[0].address, "new-email@example.com");
    assert!(
        sent[0].subject.to_lowercase().contains("email"),
        "the confirmation template's subject: {}",
        sent[0].subject
    );
}
