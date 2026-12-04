// id: spec-platform-auth-007
// pb_ref: POST /api/collections/{collection}/request-otp — apis/record_auth_otp_request.go:17
// design intent: when the collection enables OTP, `request-otp` mints a
// one-time password for an existing record, stores it in `_otps` and mails it;
// the response is `200 {"otpId": ...}` because the client needs the row id for
// `auth-with-otp`. An unknown email still answers `200` with a random dummy id
// (enumeration protection) but creates no row and sends no mail. OTP disabled
// on the collection is `403 The collection is not configured to allow OTP
// authentication.`
//
// 场景摘要：Existing verified record → 200 `{otpId}` and one mail with a
// 6..N digit OTP; unknown email → 200 with no mail; OTP disabled → 403.
// (Deviation from the ticket summary: v0.42.3 answers `200 {"otpId"}` here, not
// `204` — the id is what `auth-with-otp` consumes; the disabled-collection
// status is the documented 403, not 400.)

use std::sync::Arc;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{
    MailLog, OtpRequestLog, capture_and_skip_mails, capture_otp_requests, configure_users,
    db_row_exists, register_user,
};

#[tokio::test]
async fn spec_auth_029_request_otp_mails_a_real_code_and_answers_an_otp_id() {
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let (request_sink, mail_sink) = (Arc::clone(&requests), Arc::clone(&mails));
    let app = boot_with(move |hooks| {
        capture_otp_requests(hooks, request_sink);
        capture_and_skip_mails(hooks, mail_sink);
    })
    .await;
    configure_users(&app, |options| options.otp.enabled = true).await;
    register_user(&app, "users", "request@corpus.local", "secret123").await;

    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "request@corpus.local" }),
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
    assert!(
        code.chars().all(|digit| digit.is_ascii_digit()),
        "the OTP is numeric, got {code:?}"
    );
    {
        let captured = mails.lock().expect("mail log");
        assert_eq!(captured.len(), 1, "one OTP mail");
        assert!(
            captured[0].html.contains(&code),
            "the mail carries the minted code: {}",
            captured[0].html
        );
    }
    assert!(
        db_row_exists(&app, "SELECT COUNT(*) FROM _otps WHERE id = ?1", &otp_id).await,
        "the answered id names a stored `_otps` row"
    );

    // Unknown email: dummy id, no row, no mail.
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "missing@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "unknown email: {}", reply.text());
    let dummy = reply.json()["otpId"]
        .as_str()
        .expect("a dummy id is still answered")
        .to_owned();
    assert!(!db_row_exists(&app, "SELECT COUNT(*) FROM _otps WHERE id = ?1", &dummy).await);
    assert_eq!(mails.lock().expect("mail log").len(), 1);

    // OTP disabled: the endpoint refuses the method.
    configure_users(&app, |options| options.otp.enabled = false).await;
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "request@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 403, "disabled OTP: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The collection is not configured to allow OTP authentication.")
    );
}
