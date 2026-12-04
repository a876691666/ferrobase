// id: spec-auth-021
// pb_ref: OnRecordAuthWithOTPRequest — apis/record_auth_with_otp.go:67 (attempt limiter)
// design intent: PocketBase rate-limits OTP auth attempts independently of
// settings (`5` attempts per `180s` per record + real IP). The check consumes a
// token on every submission, before the code comparison, so the first five
// wrong codes answer the generic `400 Invalid or expired OTP.` and the sixth is
// rejected with `429 Too many attempts, please try again later with a new OTP.`
// The limiter runs before the hook, so the hook observes none of those
// attempts. The real client IP is required for the counter, so the scenario
// drives a real loopback server instead of the in-process router.
//
// 场景摘要：对同一 otpId 连续提交 6 次错误密码，断言前 5 次 400、第 6 次 429 且
// 消息提示换新 OTP；断言 OnRecordAuthWithOTPRequest 在这 6 次里 0 次（全部在
// hook 前被拦）。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithOtpRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_testkit::TestServer;
use http::{HeaderMap, Method};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    MailLog, OtpRequestLog, capture_and_skip_mails, capture_otp_requests, configure_users,
    register_user,
};

/// Counts the OTP auth attempts that reached the hook.
struct OtpAuthAttemptHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-021",
    RecordAuthWithOtpRequest,
    tags = ["users"]
)]
impl Hook<RecordAuthWithOtpRequestEvent> for OtpAuthAttemptHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOtpRequestEvent>) -> Result<(), Error> {
        self.log
            .lock()
            .expect("otp auth log")
            .push("attempt".to_owned());
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_021_otp_auth_attempts_are_rate_limited_before_the_hook() {
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (request_sink, mail_sink, seen_sink) =
        (Arc::clone(&requests), Arc::clone(&mails), Arc::clone(&seen));
    let app = boot_with_app(move |app| {
        capture_otp_requests(app.hooks_mut(), request_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        otp_auth_attempt_hook_with_instance_record_auth_with_otp_request(
            app.hooks_mut(),
            OtpAuthAttemptHook { log: seen_sink },
        );
    })
    .await;
    configure_users(&app, |options| options.otp.enabled = true).await;
    register_user(&app, "users", "limited@corpus.local", "secret123").await;
    let server = TestServer::start(&app)
        .await
        .expect("start the test server");

    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "limited@corpus.local" }),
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
        .expect("the request hook captured the minted code")
        .password
        .clone();
    let wrong = if code == "00000000" {
        "11111111"
    } else {
        "00000000"
    };

    let mut statuses = Vec::new();
    for _ in 0..6 {
        let reply = server
            .request(
                Method::POST,
                "/api/collections/users/auth-with-otp",
                Some(json!({ "otpId": otp_id, "password": wrong })),
                HeaderMap::new(),
            )
            .await;
        statuses.push((reply.status.as_u16(), reply.json()["message"].clone()));
    }
    for (attempt, (status, message)) in statuses.iter().take(5).enumerate() {
        assert_eq!(
            *status,
            400,
            "attempt {} must be a plain rejection",
            attempt + 1
        );
        assert_eq!(*message, json!("Invalid or expired OTP."));
    }
    assert_eq!(
        statuses[5].0, 429,
        "the sixth attempt inside the window is rate limited"
    );
    assert_eq!(
        statuses[5].1,
        json!("Too many attempts, please try again later with a new OTP.")
    );
    assert!(
        seen.lock().expect("otp auth log").is_empty(),
        "the limiter runs before the auth hook"
    );

    // The failed attempts did not consume the OTP row, but the counter is per
    // record + IP and already exhausted, so even the right code is rejected
    // while the 180s window lasts.
    let reply = server
        .request(
            Method::POST,
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": otp_id, "password": code })),
            HeaderMap::new(),
        )
        .await;
    assert_eq!(
        reply.status,
        429,
        "the exhausted window rejects the valid code as well: {}",
        reply.text()
    );
    server.shutdown().await;
}
