// id: spec-mailer-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/mails/record.go#L46-L46
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: mails/record.go:46
// go: `SendRecordAuthAlert` fires `OnMailerRecordAuthAlertSend` after the alert
//     template was rendered and before the transport. `e.Record` is the logged-in
//     record, `e.Meta["info"]` is the `"<time> - <ip> <userAgent>"` string the
//     template interpolates as `{ALERT_INFO}`, and a handler that returns
//     without `e.Next()` replaces the default send (PocketBase's middleware
//     contract: the handler took over, so nothing is emailed).
//     Forward mapping: `OnMailerRecordAuthAlertSend` ->
//     `hooks.on_mailer_record_auth_alert_send`,
//     `e.Meta["info"]` -> `MailerRecordEvent::meta["info"]`,
//     `e.Record` -> `MailerRecordEvent::record`, "return without next" ->
//     `Box::pin(async { Ok(()) })`.
//
// Design intent: a security extension wants the new-device alert for its own
// audit channel and suppresses the built-in mail. The scenario therefore proves
// both halves: the hook sees the real IP/UA payload and the record, and the
// transport receives nothing because the handler never called `next()`. The
// login travels over a real loopback socket so `RealIP` is populated the way
// PocketBase resolves it (`ConnectInfo` when no trusted proxy header is set).

use std::sync::{Arc, Mutex};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerRecordEvent};
use ferrobase_testkit::TestServer;
use http::Method;
use serde_json::json;

use crate::boot_with_app;
use crate::scenarios::mailer_cron::{
    CORPUS_PASSWORD, install_memory_mailer, seed_user, user_agent_headers,
};

/// What the alert hook observed for the new-device login.
#[derive(Debug, Default)]
struct Seen {
    info: String,
    record_id: String,
    record_email: String,
}

/// Takes the auth alert over so the built-in mail never goes out.
///
/// Stateful: the scenario reads the captured payload after the login.
struct AuthAlertTakeoverHook {
    seen: Arc<Mutex<Option<Seen>>>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_spec_002",
    MailerRecordAuthAlertSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for AuthAlertTakeoverHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        // The handler takes over: no `ctx.next()`, so the chain's default send
        // never runs.
        let seen = Seen {
            info: ctx
                .event()
                .meta
                .get("info")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned(),
            record_id: ctx.event().record.id().to_owned(),
            record_email: ctx.event().record.get_str("email"),
        };
        *self.seen.lock().expect("mailer hook log") = Some(seen);
        Ok(())
    }
}

#[tokio::test]
async fn spec_mailer_002() {
    let seen: Arc<Mutex<Option<Seen>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        auth_alert_takeover_hook_with_instance_mailer_record_auth_alert_send(
            app.hooks_mut(),
            AuthAlertTakeoverHook { seen: sink },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());
    seed_user(&app, "u00000000000002", "alert-user@example.com", true).await;

    let server = TestServer::start(&app)
        .await
        .expect("start the loopback server");
    let path = "/api/collections/users/auth-with-password";
    let credentials = json!({
        "identity": "alert-user@example.com",
        "password": CORPUS_PASSWORD,
    });

    // First login from this device only *records* the origin: PocketBase never
    // alerts on the first login of a record.
    let reply = server
        .request(
            Method::POST,
            path,
            Some(credentials.clone()),
            user_agent_headers("corpus-device-a"),
        )
        .await;
    assert_eq!(reply.status, 200, "first device login: {}", reply.text());
    assert!(
        seen.lock().expect("mailer hook log").is_none(),
        "the first login must not fire the alert hook"
    );
    assert_eq!(mailer.count(), 0);

    // A new fingerprint above the existing origin fires the alert hook.
    let reply = server
        .request(
            Method::POST,
            path,
            Some(credentials),
            user_agent_headers("corpus-device-b"),
        )
        .await;
    assert_eq!(reply.status, 200, "new device login: {}", reply.text());

    let seen = seen
        .lock()
        .expect("mailer hook log")
        .take()
        .expect("the new-device login fires OnMailerRecordAuthAlertSend");
    assert!(
        seen.info.contains("127.0.0.1"),
        "meta.info carries the resolved real IP: {:?}",
        seen.info
    );
    assert!(
        seen.info.contains("corpus-device-b"),
        "meta.info carries the new device's user agent: {:?}",
        seen.info
    );
    assert!(
        seen.info.contains(" - "),
        "PocketBase's `<time> - <ip> <userAgent>` layout: {:?}",
        seen.info
    );
    assert_eq!(
        seen.record_email, "alert-user@example.com",
        "the hook sees the logged-in record"
    );
    assert!(!seen.record_id.is_empty());

    assert_eq!(
        mailer.count(),
        0,
        "a handler that returns without next() suppresses the alert mail"
    );

    server.shutdown().await;
}
