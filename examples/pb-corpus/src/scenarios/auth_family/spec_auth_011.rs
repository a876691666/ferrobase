// id: spec-auth-011
// pb_ref: OnRecordRequestOTPRequest — apis/record_auth_otp_request.go:50
// design intent: requesting an OTP fires the hook after the identity lookup and
// after the plaintext one-time password was generated, before the `_otps` row is
// written and mailed. The event carries the submitted identity, the plaintext
// code (PocketBase's `RecordRequestOTPRequestEvent.Password`, whose length is
// the collection's `otp.length` and whose alphabet is `1234567890`) and the
// resolved record — which is `nil` for an unknown email, so an extension can
// create/locate the user itself.
//
// 场景摘要：POST /request-otp 断言 200 {"otpId": ...}、event.password 是长度为
// collection.otp.length 的数字串；断言 hook 里 event.record 对未知邮箱为 nil、
// 对已知邮箱非 nil。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestOtpRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{MailLog, capture_and_skip_mails, configure_users, register_user};

/// One OTP request-hook observation.
#[derive(Clone, Debug)]
struct OtpSeen {
    identity: String,
    code: String,
    record_email: Option<String>,
}

/// Captures the minted plaintext OTP and the resolved record.
struct OtpRequestCaptureHook {
    log: Arc<Mutex<Vec<OtpSeen>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-011",
    RecordRequestOtpRequest,
    tags = ["users"]
)]
impl Hook<RecordRequestOtpRequestEvent> for OtpRequestCaptureHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestOtpRequestEvent>) -> Result<(), Error> {
        let event = ctx.event();
        self.log.lock().expect("otp request log").push(OtpSeen {
            identity: event.identity.clone().unwrap_or_default(),
            code: event.password.clone().unwrap_or_default(),
            record_email: event.record.as_ref().map(|record| record.get_str("email")),
        });
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_011_request_otp_mints_a_digit_code_and_reports_a_nil_record_for_unknown_emails()
{
    let seen: Arc<Mutex<Vec<OtpSeen>>> = Arc::default();
    let mails: MailLog = Arc::default();
    let (seen_sink, mail_sink) = (Arc::clone(&seen), Arc::clone(&mails));
    let app = boot_with_app(move |app| {
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        otp_request_capture_hook_with_instance_record_request_otp_request(
            app.hooks_mut(),
            OtpRequestCaptureHook { log: seen_sink },
        );
    })
    .await;
    configure_users(&app, |options| options.otp.enabled = true).await;
    register_user(&app, "users", "otp@corpus.local", "secret123").await;

    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "known email: {}", reply.text());
    let known_otp_id = reply.json()["otpId"]
        .as_str()
        .expect("request-otp answers an otpId")
        .to_owned();
    assert!(!known_otp_id.is_empty());
    assert_eq!(mails.lock().expect("mail log").len(), 1, "one OTP mail");

    let otp_length = app
        .app()
        .collection("users")
        .expect("users collection")
        .options
        .as_auth()
        .expect("users is an auth collection")
        .otp
        .length as usize;
    {
        let captured = seen.lock().expect("otp request log");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].identity, "otp@corpus.local");
        assert_eq!(
            captured[0].record_email.as_deref(),
            Some("otp@corpus.local"),
            "a known email resolves the record"
        );
        assert_eq!(
            captured[0].code.len(),
            otp_length,
            "the generated code uses the collection's otp.length"
        );
        assert!(
            captured[0].code.chars().all(|digit| digit.is_ascii_digit()),
            "PocketBase's OTP alphabet is 1234567890, got {:?}",
            captured[0].code
        );
    }

    // Unknown email: the hook still fires (so an extension can supply the
    // record), with `record == nil`; the default answers a dummy otpId without
    // creating a row or mailing anything.
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "missing@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "unknown email: {}", reply.text());
    let dummy_id = reply.json()["otpId"]
        .as_str()
        .expect("unknown emails still get a dummy otpId")
        .to_owned();
    assert!(!dummy_id.is_empty());
    assert_eq!(
        mails.lock().expect("mail log").len(),
        1,
        "no mail is sent for an unknown email"
    );
    {
        let captured = seen.lock().expect("otp request log");
        assert_eq!(captured.len(), 2, "the hook fires for unknown emails too");
        assert_eq!(captured[1].identity, "missing@corpus.local");
        assert_eq!(
            captured[1].record_email, None,
            "event.record is nil for an unknown email"
        );
        assert_eq!(captured[1].code.len(), otp_length);
    }
}
