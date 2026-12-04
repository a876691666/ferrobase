// id: spec-auth-012
// pb_ref: OnRecordAuthWithOTPRequest — apis/record_auth_with_otp.go:67
// design intent: `auth-with-otp` fires the hook only after the submitted
// `otpId` resolved to a stored OTP, the row is unexpired and the code matches;
// the hook then runs before the default chain deletes the used `_otps` row,
// upgrades the record to verified and signs the auth token. A wrong code never
// reaches the hook and answers the same `400 Invalid or expired OTP.` as an
// unknown/expired id, so the error does not distinguish the cases.
//
// 场景摘要：用有效 otpId+密码 POST /auth-with-otp 断言 200 且有 token；断言该
// OTP 记录已被删除（重复使用同一 otpId 断言 400）；错误密码断言 400 且错误消息
// 统一为 "Invalid or expired OTP"。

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

/// Captures the consumed `_otps` row and its record at OTP login.
struct OtpLoginCaptureHook {
    log: Arc<Mutex<Vec<(String, String)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-012",
    RecordAuthWithOtpRequest,
    tags = ["users"]
)]
impl Hook<RecordAuthWithOtpRequestEvent> for OtpLoginCaptureHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOtpRequestEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let otp_id = event
            .otp
            .as_ref()
            .map(|otp| otp.id().to_owned())
            .unwrap_or_default();
        let record_id = event
            .record
            .as_ref()
            .map(|record| record.id().to_owned())
            .unwrap_or_default();
        self.log
            .lock()
            .expect("otp auth log")
            .push((otp_id, record_id));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_012_auth_with_otp_consumes_the_row_and_rejects_a_wrong_code() {
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let (request_sink, mail_sink, seen_sink) =
        (Arc::clone(&requests), Arc::clone(&mails), Arc::clone(&seen));
    let app = boot_with_app(move |app| {
        capture_otp_requests(app.hooks_mut(), request_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        otp_login_capture_hook_with_instance_record_auth_with_otp_request(
            app.hooks_mut(),
            OtpLoginCaptureHook { log: seen_sink },
        );
    })
    .await;
    configure_users(&app, |options| options.otp.enabled = true).await;
    let user = register_user(&app, "users", "consume@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "consume@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "request-otp: {}", reply.text());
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

    // A wrong code is rejected before the auth hook and uses the same message
    // as an expired/unknown id.
    let wrong = if code == "00000000" {
        "11111111"
    } else {
        "00000000"
    };
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id, "password": wrong }),
    )
    .await;
    assert_eq!(reply.status, 400, "wrong code: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Invalid or expired OTP."));
    assert!(
        seen.lock().expect("otp auth log").is_empty(),
        "the hook only runs after the code was validated"
    );

    // The valid code issues the token.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id, "password": code }),
    )
    .await;
    assert_eq!(reply.status, 200, "auth-with-otp: {}", reply.text());
    let body = reply.json();
    assert!(
        body["token"].as_str().is_some_and(|token| token.len() > 20),
        "the response carries a signed token: {body}"
    );
    assert_eq!(body["record"]["id"], json!(user_id));
    {
        let captured = seen.lock().expect("otp auth log");
        assert_eq!(captured.len(), 1, "the auth hook fires once");
        assert_eq!(captured[0].0, otp_id);
        assert_eq!(captured[0].1, user_id);
    }

    // The default chain deleted the used row: the same id/code is rejected.
    let replay = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id, "password": code }),
    )
    .await;
    assert_eq!(replay.status, 400, "replayed OTP: {}", replay.text());
    assert_eq!(replay.json()["message"], json!("Invalid or expired OTP."));
    assert_eq!(
        seen.lock().expect("otp auth log").len(),
        1,
        "the replay never reaches the hook"
    );
}
