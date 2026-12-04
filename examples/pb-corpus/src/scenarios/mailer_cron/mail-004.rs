// id: mail-004
// source: pockethost/pockethost https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_user_hooks.go#L160-L188 (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go: for `channel == "email"` (and no `mailSkipReason`) the hook builds a
//     `mailer.Message` from `app.Settings().Meta` plus the notification record,
//     sends it with `app.NewMailClient().Send(msg)`, then always writes
//     `n.Set("delivered", types.NowDateTime())` and `app.Save(n)`.
//     Forward mapping: `NewMailClient().Send` -> `App::send_mail`,
//     `app.Save(n)` -> `RecordService::save`, `types.NowDateTime()` -> the
//     event timestamp formatted in PocketBase's database layout.
//
// The scenario binds the Rust equivalent on `on_record_create_success` for the
// `notifications` collection (the Go hook runs after the notification row
// exists). It asserts the two observable outcomes: an email channel produces a
// real transport send whose envelope/greeting comes from the settings meta and
// the record, and the row is persisted with a `delivered` timestamp for both the
// email and the non-email channel. The installed `MemoryMailer` is the
// transport, so the send assertions are on what the mail client received.

use std::sync::{Arc, Mutex};

use ferrobase_api::plugin_api::RecordAppExt;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, RecordEvent};
use ferrobase_jobs::mailer::Message;
use ferrobase_schema::Field;
use serde_json::json;

use crate::scenarios::mailer_cron::install_memory_mailer;
use crate::{boot_with_app, create_base, get, post_json};

/// PocketBase's `mailSkipReason` equivalent: a recipient the app never mails.
fn mail_skip_reason(recipient: &str) -> Option<&'static str> {
    if recipient.trim().is_empty() {
        Some("missing recipient")
    } else if recipient.ends_with("@skip.test") {
        Some("suppressed recipient")
    } else {
        None
    }
}

/// Sends (or suppresses) the notification mail and persists `delivered`.
///
/// Stateful: the scenario asserts afterwards that neither the send nor the save
/// failed, so the handler owns the error log.
struct NotificationDeliveryHook {
    errors: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_mail_004",
    RecordCreateSuccess,
    tags = ["notifications"]
)]
impl Hook<RecordEvent> for NotificationDeliveryHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // The source's `e.App`; a missing handle is the silent-stop branch.
        if !ctx.has_app() {
            return Ok(());
        }
        let app = ctx.app()?;
        let event = ctx.event_mut();
        let channel = event.record.get_str("channel");
        let recipient = event.record.get_str("email");
        let meta = app.settings().meta.clone();
        let should_send = channel == "email" && mail_skip_reason(&recipient).is_none();
        let message = Message::new()
            .with_from((meta.sender_name.as_str(), meta.sender_address.as_str()))
            .with_to(recipient.as_str())
            .with_bcc("pockethost+notifications@benallfree.com")
            .with_subject(event.record.get_str("subject"))
            .with_html(event.record.get_str("html"));
        let delivered = event.at.format("%Y-%m-%d %H:%M:%S%.3fZ").to_string();
        let mut record = event.record.clone();
        record.set("delivered", delivered);
        if should_send && let Err(error) = app.send_mail(message).await {
            self.errors
                .lock()
                .expect("hook error log")
                .push(format!("send: {error}"));
        }
        if let Err(error) = app.record_service().save(&mut record, None).await {
            self.errors
                .lock()
                .expect("hook error log")
                .push(format!("save: {error:?}"));
        }
        Ok(())
    }
}

#[tokio::test]
async fn mail_004() {
    let errors: Arc<Mutex<Vec<String>>> = Arc::default();
    let hook_errors = Arc::clone(&errors);

    let app = boot_with_app(move |app| {
        notification_delivery_hook_with_instance_record_create_success(
            app.hooks_mut(),
            NotificationDeliveryHook {
                errors: hook_errors,
            },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());

    create_base(
        &app,
        "notifications",
        vec![
            Field::text("channel"),
            Field::text("email"),
            Field::text("subject"),
            Field::text("html"),
            Field::date("delivered"),
        ],
    )
    .await;

    // The email channel sends the notification and persists `delivered`.
    let reply = post_json(
        &app,
        "/api/collections/notifications/records",
        json!({
            "channel": "email",
            "email": "owner@example.com",
            "subject": "Your instance is live",
            "html": "<p>The instance is live.</p>",
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    let email_id = created["id"].as_str().expect("created id").to_owned();

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "the email channel mails once");
    let meta = app.app().settings().meta.clone();
    assert_eq!(sent[0].from.address, meta.sender_address);
    assert_eq!(sent[0].from.name, meta.sender_name);
    assert_eq!(sent[0].to.len(), 1);
    assert_eq!(sent[0].to[0].address, "owner@example.com");
    assert_eq!(sent[0].bcc.len(), 1);
    assert_eq!(
        sent[0].bcc[0].address,
        "pockethost+notifications@benallfree.com"
    );
    assert_eq!(sent[0].subject, "Your instance is live");
    assert_eq!(sent[0].html, "<p>The instance is live.</p>");

    let reply = get(
        &app,
        &format!("/api/collections/notifications/records/{email_id}"),
    )
    .await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert!(
        reply.json()["delivered"]
            .as_str()
            .is_some_and(|delivered| !delivered.is_empty()),
        "delivered is persisted through RecordService::save"
    );

    // A non-email channel marks the notification delivered without mailing it.
    let reply = post_json(
        &app,
        "/api/collections/notifications/records",
        json!({
            "channel": "webhook",
            "email": "owner@example.com",
            "subject": "ignored",
            "html": "<p>ignored</p>",
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let webhook_id = reply.json()["id"].as_str().expect("created id").to_owned();
    assert_eq!(
        mailer.count(),
        1,
        "only the email channel reaches the transport"
    );
    let reply = get(
        &app,
        &format!("/api/collections/notifications/records/{webhook_id}"),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert!(
        reply.json()["delivered"]
            .as_str()
            .is_some_and(|delivered| !delivered.is_empty()),
        "the delivered timestamp is written for every channel"
    );

    assert!(
        errors.lock().expect("hook error log").is_empty(),
        "the hook's send/save must not fail"
    );
}
