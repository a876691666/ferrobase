// id: spec-mailer-008
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/mails/record.go#L46-L46
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: mails/record.go:46
// go: `authAlert` is called from `recordAuthResponse` *after* a successful auth.
//     It compares the `md5(realIP + userAgent)` fingerprint with the stored
//     `_authOrigins` rows and only when the fingerprint is new **and** the
//     record already has at least one origin does it send
//     `SendRecordAuthAlert`. The first login of a record therefore never mails,
//     and repeating the same device never mails again.
//     Forward mapping: `OnMailerRecordAuthAlertSend` ->
//     `hooks.on_mailer_record_auth_alert_send`,
//     `e.Meta["info"]` -> `MailerRecordEvent::meta["info"]`.
//
// Design intent: an extension must not treat "hook not fired" as a bug on a
// fresh account. The scenario walks the three states — first login (no alert),
// new fingerprint above an existing origin (alert, with the new device in
// `meta.info`), repeated fingerprint (still no alert) — and asserts the
// transport count, which is the observable effect of the origin bookkeeping.

use std::sync::{Arc, Mutex};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerRecordEvent};

use crate::boot_with_app;
use crate::scenarios::mailer_cron::{install_memory_mailer, login_with_agent, seed_user};

/// The `meta.info` strings of the alerts that fired.
type AlertLog = Arc<Mutex<Vec<String>>>;

/// Records `meta.info` for every auth alert that actually fires.
///
/// Stateful: the scenario reads the log after each login to prove the hook did
/// not fire for a known origin.
struct AuthAlertProbeHook {
    log: AlertLog,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_spec_008",
    MailerRecordAuthAlertSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for AuthAlertProbeHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        let info = ctx
            .event()
            .meta
            .get("info")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_owned();
        self.log.lock().expect("alert log").push(info);
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_mailer_008() {
    let log: AlertLog = Arc::default();
    let sink = Arc::clone(&log);
    let app = boot_with_app(move |app| {
        auth_alert_probe_hook_with_instance_mailer_record_auth_alert_send(
            app.hooks_mut(),
            AuthAlertProbeHook { log: sink },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());
    seed_user(
        &app,
        "u00000000000008",
        "alert-precondition@example.com",
        true,
    )
    .await;

    // 1. First login of the record: origin bookkeeping only, no alert.
    let reply = login_with_agent(&app, "alert-precondition@example.com", "corpus-device-a").await;
    assert_eq!(reply.status, 200, "first login: {}", reply.text());
    assert_eq!(
        mailer.count(),
        0,
        "the first login of a record never sends an auth alert"
    );
    assert!(log.lock().expect("alert log").is_empty());

    // 2. A different user agent is a new fingerprint above an existing origin.
    let reply = login_with_agent(&app, "alert-precondition@example.com", "corpus-device-b").await;
    assert_eq!(reply.status, 200, "second device login: {}", reply.text());
    assert_eq!(mailer.count(), 1, "a new fingerprint sends one alert");
    let sent = mailer.last().expect("one alert mail");
    assert_eq!(sent.to.len(), 1);
    assert_eq!(sent.to[0].address, "alert-precondition@example.com");
    assert!(
        sent.html.contains("corpus-device-b"),
        "the rendered {{ALERT_INFO}} carries the new device: {}",
        sent.html
    );
    {
        let log = log.lock().expect("alert log");
        assert_eq!(log.len(), 1);
        assert!(
            log[0].contains("corpus-device-b"),
            "the hook meta carries the new device: {:?}",
            log[0]
        );
    }

    // 3. Repeating the same fingerprint is a known origin: no new alert.
    let reply = login_with_agent(&app, "alert-precondition@example.com", "corpus-device-b").await;
    assert_eq!(reply.status, 200, "repeated device login: {}", reply.text());
    assert_eq!(
        mailer.count(),
        1,
        "a known fingerprint never mails a second time"
    );
    assert_eq!(
        log.lock().expect("alert log").len(),
        1,
        "the hook must not fire for a known origin"
    );
}
