// id: spec-auth-013
// pb_ref: OnRecordAuthRequest — apis/record_helpers.go:71 (MFA branch, `checkMFA`)
// design intent: when the collection enables MFA and its rule matches, a
// successful first-factor login does not answer `{token, record}`. The default
// chain of the record-auth exit issues the token, creates a short-lived `_mfas`
// session and writes `401 {"mfaId": "..."}` — a body with exactly that one
// member, no `token`/`record`. The `on_record_auth_request` handler runs before
// that decision (it sees the already-signed token), so it can observe or veto
// the step-up. Repeating an auth call with the `mfaId` plus a different method
// (here OTP) completes the login; an unknown id is `400 Invalid or expired MFA
// session.`
//
// 场景摘要：对开启 MFA 的 collection 做 password 登录，断言 401、响应 JSON 只有
// mfaId、没有 token/record；断言 hook 在写 mfaId 之前已被调用过（可在此拦截或
// 放行）。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    MailLog, OtpRequestLog, capture_and_skip_mails, capture_otp_requests, configure_users, login,
    register_user,
};

/// Captures the first-factor token before the MFA step-up decision.
struct MfaAuthExitHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-013",
    RecordAuthRequest,
    tags = ["users"]
)]
impl Hook<RecordAuthRequestEvent> for MfaAuthExitHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthRequestEvent>) -> Result<(), Error> {
        // The token is already signed when the hook runs; the MFA decision
        // happens in the chain's default afterwards.
        let token = ctx.event().token.clone().unwrap_or_default();
        self.log.lock().expect("mfa hook log").push(token);
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_013_mfa_answers_401_with_only_the_mfa_id_after_the_auth_hook() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let (seen_sink, request_sink, mail_sink) =
        (Arc::clone(&seen), Arc::clone(&requests), Arc::clone(&mails));
    let app = boot_with_app(move |app| {
        capture_otp_requests(app.hooks_mut(), request_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        mfa_auth_exit_hook_with_instance_record_auth_request(
            app.hooks_mut(),
            MfaAuthExitHook { log: seen_sink },
        );
    })
    .await;
    configure_users(&app, |options| {
        options.mfa.enabled = true;
        options.otp.enabled = true;
    })
    .await;
    register_user(&app, "users", "mfa@corpus.local", "secret123").await;

    // First factor: password. The response is the step-up challenge.
    let reply = login(&app, "users", "mfa@corpus.local", "secret123").await;
    assert_eq!(reply.status, 401, "mfa challenge: {}", reply.text());
    let body = reply.json();
    let object = body
        .as_object()
        .expect("the MFA challenge body is a JSON object");
    assert_eq!(
        object.len(),
        1,
        "the challenge body contains only mfaId, got {body}"
    );
    let mfa_id = body["mfaId"]
        .as_str()
        .expect("the challenge names the MFA session")
        .to_owned();
    assert!(!mfa_id.is_empty());
    assert!(body.get("token").is_none(), "no token in the challenge");
    assert!(body.get("record").is_none(), "no record in the challenge");

    // The hook already observed the signed first-factor token.
    {
        let captured = seen.lock().expect("mfa hook log");
        assert_eq!(captured.len(), 1);
        assert!(
            captured[0].len() > 20,
            "the auth hook ran before the mfaId was written"
        );
    }

    // Second factor: a different method (OTP) with the session id.
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "mfa@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "request-otp: {}", reply.text());
    let otp_id = reply.json()["otpId"].as_str().expect("otpId").to_owned();
    let code = requests
        .lock()
        .expect("otp request log")
        .first()
        .expect("the OTP request hook captured the code")
        .password
        .clone();
    let reply = post_json(
        &app,
        &format!("/api/collections/users/auth-with-otp?mfaId={mfa_id}"),
        json!({ "otpId": otp_id, "password": code }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "the second factor completes the login: {}",
        reply.text()
    );
    let body = reply.json();
    assert!(
        body["token"].as_str().is_some_and(|token| token.len() > 20),
        "the completed login carries a token: {body}"
    );
    assert_eq!(body["record"]["email"], json!("mfa@corpus.local"));

    // An unknown/expired session id is rejected.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-password?mfaId=unknown-session",
        json!({ "identity": "mfa@corpus.local", "password": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, 400, "unknown mfaId: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("Invalid or expired MFA session.")
    );
}
