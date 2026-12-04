// id: js-011
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/otp_logger.pb.js#L54-L76
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). The hook file binds
//     `onMailerRecordOTPSend`, logging the recipient and the rendered message for
//     every OTP mail and then letting the default send continue.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `onMailerRecordOTPSend` → `hooks.on_mailer_record_otp_send`, tagged
// with the auth collection, fired after the mail is rendered and before it
// reaches the transport. `MailerRecordEvent` carries the record, the rendered
// `Message` (subject/html) and the flow's `meta`; the scenario records exactly
// what the JS logger reads and then skips the real transport (no `sendmail` in
// CI) through the documented `skip_send` + `next()` pair.

use std::sync::{Arc, Mutex};

use crate::boot_with_app;
use ferrobase_core::Error;
use ferrobase_core::events::MailerRecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Registers a users record through the real signup endpoint.
async fn register_user(app: &TestApp, email: &str) {
    let reply = crate::post_json(
        app,
        "/api/collections/users/records",
        json!({ "email": email, "password": "secret123", "passwordConfirm": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "signup: {}", reply.text());
}

/// Logs every rendered OTP mail and skips the transport.
struct OtpMailLoggerHook {
    log: Arc<Mutex<Vec<(String, String, String)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "jsvm-boundary",
    MailerRecordOtpSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for OtpMailLoggerHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let entry = (
            event.record.get_str("email"),
            event.message.subject.clone(),
            event.message.html.clone(),
        );
        // The JS hook logs and returns; the default send continues. Skipping the
        // transport keeps the scenario off `sendmail`.
        event.skip_send = true;
        self.log.lock().expect("otp mail log").push(entry);
        ctx.next().await
    }
}

#[tokio::test]
async fn js_011_otp_mail_hook_observes_the_rendered_message() {
    let logged: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let sink = Arc::clone(&logged);
    let app = boot_with_app(move |app| {
        otp_mail_logger_hook_with_instance_mailer_record_otp_send(
            app.hooks_mut(),
            OtpMailLoggerHook { log: sink },
        );
    })
    .await;
    configure_users(&app, |options| options.otp.enabled = true).await;
    register_user(&app, "otp-logger@corpus.local").await;

    let reply = crate::post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "otp-logger@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(
        reply.json()["otpId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "request-otp still issued the OTP row"
    );

    let entries = logged.lock().expect("otp mail log").clone();
    assert_eq!(entries.len(), 1, "exactly one OTP mail was rendered");
    let (email, subject, html) = &entries[0];
    assert_eq!(email, "otp-logger@corpus.local");
    assert!(
        subject.to_uppercase().contains("OTP"),
        "the OTP template was rendered, got {subject:?}"
    );
    // The rendered body carries the code the `_otps` row was hashed from; the
    // logger only needs the fact that a code exists.
    assert!(
        html.chars().any(|character| character.is_ascii_digit()),
        "the rendered OTP mail contains the code"
    );
}
