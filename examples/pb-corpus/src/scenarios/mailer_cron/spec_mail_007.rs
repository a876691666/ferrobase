// id: spec-mailer-007
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/mails/record.go#L85-L85
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: mails/record.go:85
// go: the default OTP callback only writes `sentTo` when it is still empty:
//
//     if otp.SentTo() != "" {
//         return nil // was already sent to another target
//     }
//     otp.SetSentTo(toAddress)
//
//     A handler can therefore claim the delivery target before `e.Next()` runs,
//     and the default backfill must leave it alone. That guarantee is what makes
//     "one OTP goes to exactly one address" hold for gateway extensions.
//     Forward mapping: `otp.SetSentTo` -> an `UPDATE _otps SET sentTo` through
//     the event's `AppHandle`; the default guard is the `WHERE sentTo = ''`
//     predicate in `ferrobase_api::otp_api::assign_otp_sent_to`.
//
// Design intent: the OTP row's `sentTo` is what `auth-with-otp` compares to the
// record email to decide the verified upgrade. An extension that pre-assigns
// the target before the send must not be overridden by the default path, even
// though the record email is a different (valid) value.

use std::sync::Arc;

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerRecordEvent};
use serde_json::json;

use crate::scenarios::mailer_cron::{
    enable_user_otp, install_memory_mailer, otp_sent_to, seed_user,
};
use crate::{boot_with_app, post_json};

/// The address the hook assigns before the default backfill runs.
const PREASSIGNED_RECIPIENT: &str = "fixed@example.com";

/// Claims the OTP row's `sentTo` before the default backfill would.
///
/// Stateful: the scenario asserts the logged row ids afterwards.
struct OtpPreassignHook {
    otp_ids: Arc<std::sync::Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_spec_007",
    MailerRecordOtpSend,
    tags = ["users"]
)]
impl Hook<MailerRecordEvent> for OtpPreassignHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        let Some(app) = ctx.event().app() else {
            return ctx.next().await;
        };
        let otp_id = ctx
            .event()
            .meta
            .get("otpId")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_owned();
        let id = otp_id.clone();
        let recipient = PREASSIGNED_RECIPIENT.to_owned();
        // PocketBase's `otp.SetSentTo(...)`: claim the target before the default
        // callback would.
        app.db()
            .with_write(move |connection| {
                connection.execute(
                    "UPDATE `_otps` SET `sentTo` = ?1 WHERE `id` = ?2",
                    [recipient.as_str(), id.as_str()],
                )?;
                Ok(())
            })
            .await
            .expect("pre-assign the OTP sentTo field");
        self.otp_ids.lock().expect("otp id log").push(otp_id);
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_mailer_007() {
    let otp_ids: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&otp_ids);
    let app = boot_with_app(move |app| {
        otp_preassign_hook_with_instance_mailer_record_otp_send(
            app.hooks_mut(),
            OtpPreassignHook { otp_ids: sink },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());
    enable_user_otp(&app).await;
    seed_user(&app, "u00000000000007", "otp-preset@example.com", false).await;

    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "otp-preset@example.com" }),
    )
    .await;
    assert_eq!(reply.status, 200, "request-otp: {}", reply.text());
    let otp_id = reply.json()["otpId"]
        .as_str()
        .expect("request-otp returns the created row id")
        .to_owned();

    {
        let logged = otp_ids.lock().expect("otp id log");
        assert_eq!(logged.len(), 1, "the hook fired once");
        assert_eq!(
            logged[0], otp_id,
            "the hook pre-assigned the row the endpoint returned"
        );
    }
    assert_eq!(
        otp_sent_to(&app, &otp_id).await,
        PREASSIGNED_RECIPIENT,
        "the default backfill is a no-op once sentTo is set"
    );
    assert_eq!(
        mailer.count(),
        1,
        "the default chain still delivered the mail to the record email"
    );
    assert_eq!(
        mailer.last().expect("one OTP mail").to[0].address,
        "otp-preset@example.com",
        "pre-assigning sentTo does not redirect the transport"
    );
}
