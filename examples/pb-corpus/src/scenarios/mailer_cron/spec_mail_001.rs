// id: spec-mailer-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/base.go#L691-L691
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/base.go:691
// go: `func (app *BaseApp) OnMailerSend() *hook.Hook[*MailerEvent]` is the one
//     interceptor PocketBase installs on every mail client it creates: each
//     message handed to `NewMailClient().Send` fires the hook, a handler may
//     rewrite `e.Message` (or replace `e.Mailer`), and `e.Next()` performs the
//     default send.
//     Forward mapping: `OnMailerSend` -> `AppHooks::on_mailer_send`,
//     `e.Message` -> `MailerEvent::message`, `e.Next()` -> `event.next()`.
//
// Design intent: a mail rendered by a real endpoint (here a password reset,
// which is the flow every PocketBase "branding"/relay extension rewrites) must
// reach the transport with the handler's mutation and with the recipient the
// flow chose. The `MemoryMailer` is a real `Mailer`, so the assertion is on the
// message the transport received, not on the hook payload.

use ferrobase_core::ChainEvent;
use serde_json::json;

use crate::scenarios::mailer_cron::{install_memory_mailer, seed_user};
use crate::{boot_with, post_json};

#[tokio::test]
async fn spec_mailer_001() {
    let app = boot_with(|hooks| {
        hooks.on_mailer_send.bind(|event| {
            // PocketBase's `e.Message.Subject = "[APP] " + e.Message.Subject`.
            event.message.subject = format!("[APP] {}", event.message.subject);
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let mailer = install_memory_mailer(app.app());
    seed_user(&app, "u00000000000001", "mailer-user-001@example.com", true).await;

    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "mailer-user-001@example.com" }),
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "the reset endpoint keeps its 204 contract: {}",
        reply.text()
    );
    assert!(reply.body.is_empty(), "204 carries no body");

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "exactly one transport send");
    assert!(
        sent[0].subject.starts_with("[APP] "),
        "the OnMailerSend mutation must reach the transport: {}",
        sent[0].subject
    );
    assert!(
        sent[0].subject.to_lowercase().contains("password"),
        "the rewritten subject is still the reset template's: {}",
        sent[0].subject
    );
    assert_eq!(sent[0].to.len(), 1);
    assert_eq!(
        sent[0].to[0].address, "mailer-user-001@example.com",
        "the flow recipient is untouched by the subject rewrite"
    );
    assert!(
        sent[0].html.contains("confirm-password-reset"),
        "the rendered reset body still carries the action link"
    );
}
