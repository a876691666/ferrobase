// id: spec-platform-auth-016
// pb_ref: MFA step-up via mfaId on any auth endpoint — apis/record_helpers.go:186 (`checkMFA`)
// design intent: when the collection MFA rule matches, the first auth response
// is `401 {"mfaId": "..."}` with no token, and the session must be completed by
// repeating an auth call with the same `mfaId` (query string or body) and a
// **different** method. Reusing the same method is `400 A different
// authentication method is required.`; an unknown/expired id is `400 Invalid or
// expired MFA session.`; the completed call answers the regular
// `{token, record}`.
//
// 场景摘要：MFA-enabled collection, correct password → 401 exactly `{mfaId}` and
// no token; replay with `?mfaId=` plus a valid OTP → 200 `{token,record}`;
// wrong/expired mfaId → 400.

use std::sync::Arc;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{
    MailLog, OtpRequestLog, capture_and_skip_mails, capture_otp_requests, configure_users, login,
    register_user,
};

#[tokio::test]
async fn spec_auth_038_mfa_step_up_requires_a_second_method_with_the_session_id() {
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let (request_sink, mail_sink) = (Arc::clone(&requests), Arc::clone(&mails));
    let app = boot_with(move |hooks| {
        capture_otp_requests(hooks, request_sink);
        capture_and_skip_mails(hooks, mail_sink);
    })
    .await;
    configure_users(&app, |options| {
        options.mfa.enabled = true;
        options.otp.enabled = true;
    })
    .await;
    let user = register_user(&app, "users", "stepup@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    // First factor: password. The challenge is exactly `{mfaId}`.
    let reply = login(&app, "users", "stepup@corpus.local", "secret123").await;
    assert_eq!(reply.status, 401, "MFA challenge: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body.as_object().map(serde_json::Map::len),
        Some(1),
        "the challenge is exactly {{\"mfaId\": ...}}: {body}"
    );
    let mfa_id = body["mfaId"]
        .as_str()
        .expect("the challenge carries the session id")
        .to_owned();

    // The same method cannot complete the session.
    let reply = post_json(
        &app,
        &format!("/api/collections/users/auth-with-password?mfaId={mfa_id}"),
        json!({ "identity": "stepup@corpus.local", "password": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, 400, "same method: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("A different authentication method is required.")
    );

    // A second method (OTP) with the same id completes the login.
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "stepup@corpus.local" }),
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
    let reply = post_json(
        &app,
        &format!("/api/collections/users/auth-with-otp?mfaId={mfa_id}"),
        json!({ "otpId": otp_id, "password": code }),
    )
    .await;
    assert_eq!(reply.status, 200, "step-up: {}", reply.text());
    let body = reply.json();
    assert!(
        body["token"].as_str().is_some_and(|token| token.len() > 20),
        "the completed login carries the token: {body}"
    );
    assert_eq!(body["record"]["id"], json!(user_id));

    // An unknown/expired session id is rejected.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-password?mfaId=not-a-session",
        json!({ "identity": "stepup@corpus.local", "password": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, 400, "unknown mfaId: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("Invalid or expired MFA session.")
    );
}
