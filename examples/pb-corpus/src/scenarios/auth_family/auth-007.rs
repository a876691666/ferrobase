// id: auth-007
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/record_auth_with_otp.go#L67-L89
//   (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go: the auth endpoint fires `OnRecordAuthWithOTPRequest` after the submitted
//     id/code were validated; the chain's default callback then deletes the
//     used `_otps` row, marks the record verified when the OTP was sent to its
//     own email and issues the auth token:
//
//     return e.App.OnRecordAuthWithOTPRequest().Trigger(event, func(e *core.RecordAuthWithOTPRequestEvent) error {
//         otpId := e.OTP.Id
//         otpSentTo := e.OTP.SentTo()
//         err := e.App.Delete(e.OTP)
//         ...
//         if !e.Record.Verified() && otpSentTo != "" && e.Record.Email() == otpSentTo {
//             e.Record.SetVerified(true)
//         }
//
// rust: `on_record_auth_with_otp_request` carries the resolved `_otps` record;
//     the delete/verified upgrade/token issue are the default chain element
//     behind `event.next()`. The scenario captures the OTP row and its
//     `sentTo`, asserts the verified upgrade, and proves the row was consumed by
//     reusing the same id/code (PocketBase answers `400 Invalid or expired
//     OTP.`).

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithOtpRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    MailLog, OtpRequestLog, capture_and_skip_mails, capture_otp_requests, configure_users,
    register_user,
};

/// One captured `OnRecordAuthWithOTPRequest` payload.
#[derive(Clone, Debug)]
struct OtpAuth {
    otp_id: String,
    sent_to: String,
    record_id: String,
    record_email: String,
}

/// Captures the resolved `_otps` row of an OTP login.
struct OtpAuthCaptureHook {
    log: Arc<Mutex<Vec<OtpAuth>>>,
}

#[ferrobase_hook_derive::hook(
    module = "auth-007",
    RecordAuthWithOtpRequest,
    tags = ["users"]
)]
impl Hook<RecordAuthWithOtpRequestEvent> for OtpAuthCaptureHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOtpRequestEvent>) -> Result<(), Error> {
        let event = ctx.event();
        self.log.lock().expect("otp auth log").push(OtpAuth {
            otp_id: event
                .otp
                .as_ref()
                .map(|otp| otp.id().to_owned())
                .unwrap_or_default(),
            sent_to: event
                .otp
                .as_ref()
                .map(|otp| otp.get_str("sentTo"))
                .unwrap_or_default(),
            record_id: event
                .record
                .as_ref()
                .map(|record| record.id().to_owned())
                .unwrap_or_default(),
            record_email: event
                .record
                .as_ref()
                .map(|record| record.get_str("email"))
                .unwrap_or_default(),
        });
        ctx.next().await
    }
}

#[tokio::test]
async fn auth_007_auth_with_otp_fires_the_auth_hook_and_consumes_the_otp() {
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let auths: Arc<Mutex<Vec<OtpAuth>>> = Arc::default();
    let (request_sink, mail_sink, auth_sink) = (
        Arc::clone(&requests),
        Arc::clone(&mails),
        Arc::clone(&auths),
    );
    let app = boot_with_app(move |app| {
        capture_otp_requests(app.hooks_mut(), request_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        otp_auth_capture_hook_with_instance_record_auth_with_otp_request(
            app.hooks_mut(),
            OtpAuthCaptureHook { log: auth_sink },
        );
    })
    .await;
    configure_users(&app, |options| options.otp.enabled = true).await;
    let user = register_user(&app, "users", "consume@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    // Mint the code: the request hook is the documented way to observe the
    // plaintext before it is hashed (the mail body carries it too).
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "consume@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "request-otp response: {}", reply.text());
    let otp_id = reply.json()["otpId"]
        .as_str()
        .expect("request-otp answers an otpId")
        .to_owned();
    let code = requests
        .lock()
        .expect("otp request log")
        .first()
        .expect("the request hook captured the code")
        .password
        .clone();

    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id, "password": code }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "auth-with-otp response: {}",
        reply.text()
    );
    let body = reply.json();
    assert!(
        body["token"].as_str().is_some_and(|token| token.len() > 20),
        "the response carries a signed auth token: {body}"
    );
    assert_eq!(body["record"]["id"], json!(user_id));
    assert_eq!(body["record"]["email"], json!("consume@corpus.local"));
    assert_eq!(
        body["record"]["verified"],
        json!(true),
        "an OTP sent to the record's own address upgrades it to verified"
    );

    let captured = auths.lock().expect("otp auth log").clone();
    assert_eq!(captured.len(), 1, "the auth hook fires exactly once");
    assert_eq!(captured[0].otp_id, otp_id);
    assert_eq!(captured[0].sent_to, "consume@corpus.local");
    assert_eq!(captured[0].record_id, user_id);
    assert_eq!(captured[0].record_email, "consume@corpus.local");

    // The default chain deleted the `_otps` row: the same id/code cannot be
    // replayed (Go's eager `e.App.Delete(e.OTP)`).
    let replay = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id, "password": code }),
    )
    .await;
    assert_eq!(replay.status, 400, "replayed OTP: {}", replay.text());
    assert_eq!(replay.json()["message"], json!("Invalid or expired OTP."));
}
