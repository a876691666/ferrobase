// id: mail-011
// source: pocketonehq/pocketone https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/pocker/app.go#L102-L113 (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go: a `OnMailerSend` handler with `Priority: -1 << 30` initializes
//     `e.Message.Headers` and writes the instance id into it, then calls
//     `e.Next()`. The comment says "first, so later hooks see it".
//     Forward mapping: the same slot ->
//     `hooks.on_mailer_send.bind_tagged("mailer", -1 << 30, ..)`, the header map
//     -> `Message::headers`, `e.Next()` -> `event.next().await`.
//
// PocketBase orders handlers by priority ascending, so a negative priority runs
// before every default-priority handler. The scenario binds the instance header
// at `-1 << 30`, asserts a later handler already sees it, and asserts the real
// transport (`MemoryMailer`) receives the message with the header.

use std::sync::{Arc, Mutex};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerEvent};
use ferrobase_jobs::mailer::Message;

use crate::boot_with_app;
use crate::scenarios::mailer_cron::install_memory_mailer;

/// The instance header name the extension uses.
const INSTANCE_HEADER: &str = "X-PocketOne-Instance";

/// Writes the instance id into the message headers before every other handler.
///
/// Stateful: the scenario asserts the resulting handler order afterwards.
struct InstanceHeaderHook {
    order: Arc<Mutex<Vec<&'static str>>>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_mail_011",
    MailerSend,
    tags = ["mailer"],
    priority = -1073741824
)]
impl Hook<MailerEvent> for InstanceHeaderHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerEvent>) -> Result<(), Error> {
        self.order
            .lock()
            .expect("hook order")
            .push("instance-header");
        ctx.event_mut()
            .message
            .headers
            .insert(INSTANCE_HEADER.to_owned(), "inst_42".to_owned());
        ctx.next().await
    }
}

/// The later, default-priority app hook: it must already see the header.
struct LaterHeaderObserverHook {
    order: Arc<Mutex<Vec<&'static str>>>,
    seen: Arc<Mutex<Vec<Option<String>>>>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_mail_011",
    MailerSend,
    tags = ["mailer"]
)]
impl Hook<MailerEvent> for LaterHeaderObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerEvent>) -> Result<(), Error> {
        self.order.lock().expect("hook order").push("later-hook");
        self.seen
            .lock()
            .expect("header observation")
            .push(ctx.event().message.headers.get(INSTANCE_HEADER).cloned());
        // A later app hook continues to the transport.
        ctx.next().await
    }
}

#[tokio::test]
async fn mail_011() {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let seen_by_later_hook: Arc<Mutex<Vec<Option<String>>>> = Arc::default();

    let first_order = Arc::clone(&order);
    let later_order = Arc::clone(&order);
    let later_seen = Arc::clone(&seen_by_later_hook);

    let app = boot_with_app(move |app| {
        instance_header_hook_with_instance_mailer_send(
            app.hooks_mut(),
            InstanceHeaderHook { order: first_order },
        );
        later_header_observer_hook_with_instance_mailer_send(
            app.hooks_mut(),
            LaterHeaderObserverHook {
                order: later_order,
                seen: later_seen,
            },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());

    app.app()
        .send_mail(
            Message::new()
                .with_from(("Acme", "support@example.com"))
                .with_to("user@example.com")
                .with_subject("hello"),
        )
        .await
        .expect("send");

    assert_eq!(
        *order.lock().expect("hook order"),
        ["instance-header", "later-hook"],
        "the negative priority runs first"
    );
    assert_eq!(
        seen_by_later_hook.lock().expect("header observation")[0],
        Some("inst_42".to_owned()),
        "later hooks see the header the first handler added"
    );

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].headers.get(INSTANCE_HEADER),
        Some(&"inst_42".to_owned()),
        "the header is on the message the transport received"
    );
}
