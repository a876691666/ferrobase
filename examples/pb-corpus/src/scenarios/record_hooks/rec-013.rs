// id: rec-013
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_user_hooks.go#L65-L70
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     app.OnRecordAfterCreateSuccess("notifications").BindFunc(func(e *core.RecordEvent) error {
//         if err := processNotification(e.App, e.Record); err != nil {
//             audit(e.App, "ERROR", err.Error(), map[string]any{"notification": e.Record.Id})
//         }
//         return e.Next()
//     })
//
// rust: `OnRecordAfterCreateSuccess` → `hooks.on_record_create_success`. The
// extension swallows its own failure (it audits and returns `e.Next()`), so the
// row is created and the request stays `200`; a handler error in Ferrobase's
// after-success slot is logged for the same reason. The scenario asserts both
// halves: the processor ran for every created notification and a failing
// processor neither fails the request nor hides the persisted row.

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Runs the notification processor for every created notification.
///
/// Stateful (it owns both observation logs), so it is bound through the
/// generated `*_with_instance` function instead of a `default` install.
struct NotificationProcessorHook {
    /// Every payload the processor saw, in order.
    handler: Log<String>,
    /// The payloads that processed successfully.
    succeeded: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "notifications",
    RecordCreateSuccess,
    tags = ["notifications"]
)]
impl Hook<RecordEvent> for NotificationProcessorHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let payload = ctx.event().record.get_str("payload");
        self.handler
            .lock()
            .expect("processor log")
            .push(payload.clone());
        if payload == "boom" {
            // The extension audits the failure and lets the request
            // finish; Ferrobase logs a success-slot handler error.
            return Err(Error::Hook("notification processor failed".to_owned()));
        }
        self.succeeded.lock().expect("processed log").push(payload);
        Ok(())
    }
}

#[tokio::test]
async fn rec_013_process_notifications_after_create_success() {
    let seen: Log<String> = Arc::default();
    let processed: Log<String> = Arc::default();
    let handler = Arc::clone(&seen);
    let succeeded = Arc::clone(&processed);
    let app = boot_with_app(move |app| {
        notification_processor_hook_with_instance_record_create_success(
            app.hooks_mut(),
            NotificationProcessorHook { handler, succeeded },
        );
    })
    .await;
    create_base(
        &app,
        "notifications",
        vec![Field::text("user"), Field::text("payload")],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/notifications/records",
        json!({"user": "usr-1", "payload": "welcome"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let ok_id = reply.json()["id"]
        .as_str()
        .expect("created notification id")
        .to_owned();

    // A failing processor is logged, not propagated.
    let reply = post_json(
        &app,
        "/api/collections/notifications/records",
        json!({"user": "usr-2", "payload": "boom"}),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "an after-success handler error must not fail the create: {}",
        reply.text()
    );
    let failed_id = reply.json()["id"]
        .as_str()
        .expect("created notification id")
        .to_owned();

    assert_eq!(
        take(&seen),
        vec!["welcome".to_owned(), "boom".to_owned()],
        "the processor runs once per created notification"
    );
    assert_eq!(
        take(&processed),
        vec!["welcome".to_owned()],
        "only the healthy payload is processed"
    );
    assert_eq!(
        db_count(
            &app,
            "SELECT COUNT(*) FROM notifications WHERE payload IN ('welcome', 'boom')"
        )
        .await,
        2,
        "both rows are stored"
    );
    assert_eq!(
        db_string(
            &app,
            "SELECT payload FROM notifications WHERE id = ?1",
            &ok_id
        )
        .await
        .as_deref(),
        Some("welcome")
    );
    assert_eq!(
        db_string(
            &app,
            "SELECT payload FROM notifications WHERE id = ?1",
            &failed_id
        )
        .await
        .as_deref(),
        Some("boom")
    );
}
