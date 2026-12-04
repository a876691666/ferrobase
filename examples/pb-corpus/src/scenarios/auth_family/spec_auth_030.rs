// id: spec-platform-auth-008
// pb_ref: POST /api/collections/{collection}/auth-with-otp — apis/record_auth_with_otp.go:11
// design intent: `auth-with-otp` verifies `{otpId, password}` against the stored
// `_otps` row for the addressed collection, consumes it and answers
// `{token, record}`. An id that does not resolve, an expired row, an id from
// another collection and a wrong code all answer the same
// `400 Invalid or expired OTP.` (single-use: a replayed id is rejected).
//
// 场景摘要：Request OTP, read the code from the captured mail, POST
// `{otpId,password:<code>}` → 200 `{token,record}`; reuse the same otpId → 400;
// wrong code → 400.

use std::sync::Arc;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{
    MailLog, OtpRequestLog, capture_and_skip_mails, capture_otp_requests, configure_users,
    register_user,
};

#[tokio::test]
async fn spec_auth_030_auth_with_otp_exchanges_a_mailed_code_for_a_token_and_is_single_use() {
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let (request_sink, mail_sink) = (Arc::clone(&requests), Arc::clone(&mails));
    let app = boot_with(move |hooks| {
        capture_otp_requests(hooks, request_sink);
        capture_and_skip_mails(hooks, mail_sink);
    })
    .await;
    configure_users(&app, |options| options.otp.enabled = true).await;
    let user = register_user(&app, "users", "otp-auth@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "otp-auth@corpus.local" }),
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
    assert!(
        mails
            .lock()
            .expect("mail log")
            .first()
            .is_some_and(|mail| mail.html.contains(&code)),
        "the code the auth endpoint accepts is the one that was mailed"
    );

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
        "the response carries the auth token: {body}"
    );
    assert_eq!(body["record"]["id"], json!(user_id));
    assert_eq!(body["record"]["email"], json!("otp-auth@corpus.local"));

    // Single use.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id, "password": code }),
    )
    .await;
    assert_eq!(reply.status, 400, "replayed OTP: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Invalid or expired OTP."));

    // Wrong code: a fresh OTP, submitted with a wrong value.
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "otp-auth@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "second request-otp: {}", reply.text());
    let fresh_id = reply.json()["otpId"]
        .as_str()
        .expect("fresh otpId")
        .to_owned();
    let fresh_code = requests
        .lock()
        .expect("otp request log")
        .last()
        .expect("the second minted code")
        .password
        .clone();
    let wrong = if fresh_code == "00000000" {
        "11111111"
    } else {
        "00000000"
    };
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": fresh_id, "password": wrong }),
    )
    .await;
    assert_eq!(reply.status, 400, "wrong code: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Invalid or expired OTP."));

    // An unresolvable id uses the same envelope.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": "doesnotexist000", "password": "00000000" }),
    )
    .await;
    assert_eq!(reply.status, 400, "unknown otpId: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Invalid or expired OTP."));
}
