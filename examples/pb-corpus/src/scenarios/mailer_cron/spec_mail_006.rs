// id: spec-mailer-006
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/mails/record.go#L85-L85
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: mails/record.go:85
// go: `SendRecordOTP` renders the OTP template and fires
//     `OnMailerRecordOTPSend` with `e.Meta["otpId"]` and
//     `e.Meta["password"]` (the plaintext code). After `e.Next()` the default
//     callback backfills the OTP row's `sentTo` field so `auth-with-otp` can
//     decide whether the record becomes verified.
//     Forward mapping: `OnMailerRecordOTPSend` ->
//     `hooks.on_mailer_record_otp_send`,
//     `e.Meta["otpId"]`/`["password"]` -> `MailerRecordEvent::meta`,
//     `POST .../request-otp` -> the same endpoint in `ferrobase_api::otp_api`.
//
// Design intent: an SMS-gateway extension takes the OTP over in this hook; it
// needs the row id (to update `sentTo` itself) and the plaintext code (to send
// through the gateway). The scenario asserts the hook payload, the default
// recipient, and the `sentTo` backfill, then rewrites the recipient to prove the
// message the hook leaves behind is the one the transport delivers.
//
// PocketBase behavior: the default callback backfills `sentTo` from the first
// `To` recipient of the message the transport received (`mails/record.go:91-113`),
// so a hook that redirects the mail also redirects `sentTo`. When the handler
// leaves no delivered message (it stopped the chain or set `skip_send`), the row
// keeps `sentTo = ''`, and `auth-with-otp` does not auto-verify the record
// (`apis/record_auth_with_otp.go:69`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerRecordEvent};
use ferrobase_jobs::mailer::MailAddress;
use serde_json::json;

use crate::scenarios::mailer_cron::{
    enable_user_otp, install_memory_mailer, otp_sent_to, seed_user,
};
use crate::{boot_with_app, post_json};

/// Address the second phase's hook redirects the OTP mail to.
const REDIRECTED_RECIPIENT: &str = "otp-redirected@example.com";

/// What the OTP hook observed before it mutated the message.
#[derive(Debug, Default)]
struct Seen {
    otp_id: String,
    password: String,
    to_before: String,
}

/// Records each OTP payload and optionally redirects the recipient.
///
/// Stateful: the scenario drives the redirect from a flag and reads the log
/// after both phases.
struct OtpGatewayHook {
    seen: Arc<Mutex<Vec<Seen>>>,
    redirect: Arc<AtomicBool>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_spec_006",
    MailerRecordOtpSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for OtpGatewayHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        // Scoped so the `MutexGuard` is released before the chain continue:
        // the handler future has to stay `Send`.
        {
            let entry = Seen {
                otp_id: event
                    .meta
                    .get("otpId")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                password: event
                    .meta
                    .get("password")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                to_before: event
                    .message
                    .to
                    .first()
                    .map(|address| address.address.clone())
                    .unwrap_or_default(),
            };
            self.seen.lock().expect("otp hook log").push(entry);
        }
        if self.redirect.load(Ordering::SeqCst) {
            // A gateway extension that takes over the delivery address.
            event.message.to = vec![MailAddress::new(REDIRECTED_RECIPIENT)];
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_mailer_006() {
    let redirect = Arc::new(AtomicBool::new(false));
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let redirect_flag = Arc::clone(&redirect);
    let app = boot_with_app(move |app| {
        otp_gateway_hook_with_instance_mailer_record_otp_send(
            app.hooks_mut(),
            OtpGatewayHook {
                seen: sink,
                redirect: redirect_flag,
            },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());
    enable_user_otp(&app).await;
    seed_user(&app, "u00000000000006", "otp-user-a@example.com", false).await;
    seed_user(&app, "u00000000000016", "otp-user-b@example.com", false).await;

    // Phase 1: the default flow, no recipient rewrite.
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "otp-user-a@example.com" }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "request-otp answers 200: {}",
        reply.text()
    );
    let otp_id_a = reply.json()["otpId"]
        .as_str()
        .expect("request-otp returns the created row id")
        .to_owned();
    assert!(!otp_id_a.is_empty());

    {
        let seen = seen.lock().expect("otp hook log");
        assert_eq!(seen.len(), 1, "one hook fire per created OTP");
        assert_eq!(
            seen[0].otp_id, otp_id_a,
            "meta.otpId is the returned OTP row id"
        );
        assert!(
            !seen[0].password.is_empty(),
            "meta.password is the plaintext OTP code"
        );
        assert_eq!(
            seen[0].to_before, "otp-user-a@example.com",
            "the default recipient is the record email"
        );
    }
    assert_eq!(
        otp_sent_to(&app, &otp_id_a).await,
        "otp-user-a@example.com",
        "the default callback backfills the OTP sentTo field"
    );
    assert_eq!(mailer.count(), 1);
    assert_eq!(
        mailer.last().expect("one OTP mail").to[0].address,
        "otp-user-a@example.com"
    );

    // Phase 2: the hook redirects the recipient; both the transport and the
    // `sentTo` backfill follow the message the hook left behind.
    redirect.store(true, Ordering::SeqCst);
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "otp-user-b@example.com" }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "redirected request-otp: {}",
        reply.text()
    );
    let otp_id_b = reply.json()["otpId"]
        .as_str()
        .expect("request-otp returns the created row id")
        .to_owned();
    {
        let seen = seen.lock().expect("otp hook log");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].otp_id, otp_id_b);
        assert_eq!(
            seen[1].to_before, "otp-user-b@example.com",
            "the hook still sees the default recipient before its rewrite"
        );
    }
    assert_eq!(mailer.count(), 2);
    assert_eq!(
        mailer.last().expect("second OTP mail").to[0].address,
        REDIRECTED_RECIPIENT,
        "the hook's recipient rewrite reaches the transport"
    );
    assert_eq!(
        otp_sent_to(&app, &otp_id_b).await,
        REDIRECTED_RECIPIENT,
        "the sentTo backfill follows the delivered message's first recipient"
    );
}
