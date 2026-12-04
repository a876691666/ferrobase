// id: mail-006
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go: at bootstrap PocketBase registers `__pbMailerOnSend__` on the client's
//     `mailer.SendInterceptor`: it builds a `core.MailerEvent` carrying the app,
//     the client and the message, runs `app.OnMailerSend().Trigger(appEvent, ..)`
//     and copies the (possibly replaced) `ae.Message` back into `e.Message`
//     before the interceptor continues.
//     Forward mapping: Ferrobase's mailer calls `on_mailer_send` directly from
//     `App::send_mail`, so the bridge handler disappears; the chain's terminal
//     default is the actual transport send.
//
// The scenario asserts the two observable halves of the bridge: the app-level
// hook fires exactly once per send with the message as built, and a replacement
// made in that hook is what the real transport (`MemoryMailer`) receives.

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use ferrobase_jobs::mailer::Message;

use crate::boot_with;
use crate::scenarios::mailer_cron::install_memory_mailer;

#[tokio::test]
async fn mail_006() {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let observed: Arc<Mutex<Vec<String>>> = Arc::default();

    let first_order = Arc::clone(&order);
    let first_observed = Arc::clone(&observed);

    let app = boot_with(move |hooks| {
        // The app level `OnMailerSend` handler: observe, rewrite, continue.
        hooks.on_mailer_send.bind(move |event| {
            first_order
                .lock()
                .expect("hook order")
                .push("on_mailer_send");
            first_observed
                .lock()
                .expect("app-level log")
                .push(event.message.subject.clone());
            event.message.subject = "rewritten by OnMailerSend".to_owned();
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let mailer = install_memory_mailer(app.app());

    let message = Message::new()
        .with_from(("Acme", "support@example.com"))
        .with_to("user@example.com")
        .with_subject("original subject")
        .with_html("<p>body</p>");
    app.app().send_mail(message).await.expect("send");

    assert_eq!(
        *order.lock().expect("hook order"),
        ["on_mailer_send"],
        "the app-level hook runs once per send"
    );
    assert_eq!(
        observed.lock().expect("app-level log").as_slice(),
        ["original subject"],
        "the hook sees the message as built"
    );

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "the transport sent the message exactly once");
    assert_eq!(
        sent[0].subject, "rewritten by OnMailerSend",
        "the replacement is what the transport sends"
    );
    assert_eq!(sent[0].to.len(), 1);
    assert_eq!(
        sent[0].to[0].address, "user@example.com",
        "the envelope is carried through the bridge"
    );
    assert_eq!(sent[0].html, "<p>body</p>");
}
