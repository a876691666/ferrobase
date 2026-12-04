// id: mail-012
// source: pocketonehq/pocketone https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/sandbox/mail.go#L34-L50 (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go: the sandbox binds `__sandboxMail__` on `OnMailerSend` with
//     `Priority: 1 << 30` ("last: the app's own hooks run first"). When SMTP is
//     disabled or the egress dialer is absent it calls `e.Next()`; otherwise it
//     sends the message through the dialer and returns **without** `e.Next()`,
//     because the default SMTP client would dial the server directly, around
//     the sandbox policy.
//     Forward mapping: `never e.Next()` -> return from the handler without
//     `event.next()`, or set `MailerEvent::skip_send` (PocketBase's `e.Skip()`).
//
// The scenario asserts three decisions against the real settings snapshot the
// handler reads (`e.App.Settings().SMTP.Enabled`) and a real
// `MemoryMailer` transport:
//   * SMTP disabled -> the chain reaches the transport (one captured send),
//   * `skip_send`   -> the chain still runs but the transport is skipped,
//   * SMTP enabled  -> the sandbox takes the message, the transport sees nothing.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerEvent};
use ferrobase_jobs::mailer::Message;

use crate::boot_with_app;
use crate::scenarios::mailer_cron::install_memory_mailer;

/// A normal-priority app hook: sets `skip_send` and still calls `next()`.
///
/// Stateful: the toggle the scenario flips between phases.
struct SkipSendHook {
    skip: Arc<AtomicBool>,
}

#[ferrobase_hook_derive::hook(module = "mailer_cron_mail_012", MailerSend, tags = ["mailer"])]
impl Hook<MailerEvent> for SkipSendHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerEvent>) -> Result<(), Error> {
        if self.skip.load(Ordering::SeqCst) {
            ctx.event_mut().skip_send = true;
        }
        ctx.next().await
    }
}

/// The last-priority sandbox policy: it takes the message when SMTP is enabled.
///
/// Stateful: the scenario asserts the send counter and the captured subjects.
struct SandboxPolicyHook {
    sends: Arc<AtomicUsize>,
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_mail_012",
    MailerSend,
    tags = ["mailer"],
    priority = 1073741824
)]
impl Hook<MailerEvent> for SandboxPolicyHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerEvent>) -> Result<(), Error> {
        let smtp_enabled = ctx
            .event()
            .app()
            .is_some_and(|app| app.settings().smtp.enabled);
        if !smtp_enabled {
            // No policy to enforce: the default send keeps running.
            return ctx.next().await;
        }
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.log
            .lock()
            .expect("sandbox log")
            .push(ctx.event().message.subject.clone());
        // Never `next()`: the sandbox transport delivered the message, so the
        // default SMTP client must not dial the server.
        Ok(())
    }
}

#[tokio::test]
async fn mail_012() {
    let sandbox_sends = Arc::new(AtomicUsize::new(0));
    let sandbox_log: Arc<Mutex<Vec<String>>> = Arc::default();
    // `e.Skip()` toggle: a normal-priority app hook sets `skip_send` and still
    // calls `next()`.
    let skip = Arc::new(AtomicBool::new(false));

    let skip_hook = Arc::clone(&skip);
    let sandbox_counter = Arc::clone(&sandbox_sends);
    let sandbox_capture = Arc::clone(&sandbox_log);

    let app = boot_with_app(move |app| {
        skip_send_hook_with_instance_mailer_send(app.hooks_mut(), SkipSendHook { skip: skip_hook });
        // Last priority: the app's own hooks (and message rewrites) run first.
        sandbox_policy_hook_with_instance_mailer_send(
            app.hooks_mut(),
            SandboxPolicyHook {
                sends: sandbox_counter,
                log: sandbox_capture,
            },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());

    let build = |to: &str, subject: &str| {
        Message::new()
            .with_from(("Acme", "support@example.com"))
            .with_to(to)
            .with_subject(subject)
    };

    // SMTP disabled: the app's own transport is the default action.
    app.app()
        .send_mail(build("user@example.com", "policy off"))
        .await
        .expect("send with SMTP disabled");
    assert_eq!(
        sandbox_sends.load(Ordering::SeqCst),
        0,
        "the sandbox handler defers while SMTP is disabled"
    );
    assert_eq!(
        mailer.count(),
        1,
        "the chain reached the transport exactly once"
    );

    // `e.Skip()`: a handler sets `skip_send` and still calls `next()`. The
    // chain keeps running, but the terminal transport is suppressed.
    skip.store(true, Ordering::SeqCst);
    app.app()
        .send_mail(build("skipped@example.com", "skip send"))
        .await
        .expect("skip_send suppresses the transport");
    assert_eq!(
        mailer.count(),
        1,
        "skip_send must keep the message away from the transport"
    );

    // SMTP enabled: the sandbox policy takes the message; the transport sees
    // nothing and the default SMTP client never dials.
    skip.store(false, Ordering::SeqCst);
    let mut settings = app.app().settings().as_ref().clone();
    settings.smtp.enabled = true;
    settings.smtp.host = "127.0.0.1".to_owned();
    settings.smtp.port = 2525;
    settings.smtp.tls = false;
    settings.smtp.local_name = "localhost".to_owned();
    app.app()
        .save_settings(settings)
        .await
        .expect("enable SMTP for the sandbox branch");

    app.app()
        .send_mail(build("sandboxed@example.com", "policy on"))
        .await
        .expect("send with SMTP enabled");
    assert_eq!(
        sandbox_sends.load(Ordering::SeqCst),
        1,
        "the sandbox handler took the send"
    );
    assert_eq!(
        mailer.count(),
        1,
        "never calling next() keeps the default transport out of the path"
    );
    assert_eq!(
        sandbox_log.lock().expect("sandbox log").as_slice(),
        ["policy on"]
    );
}
