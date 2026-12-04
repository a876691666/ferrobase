// id: auth-006
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/record_auth_otp_request.go#L42-L58
//   (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go: the request endpoint generates the one-time password, resolves the auth
//     record and fires `OnRecordRequestOTPRequest` with both on the event; the
//     chain's default callback then hashes the code into `_otps` and mails it:
//
//     event.Password = security.RandomStringWithAlphabet(collection.OTP.Length, "1234567890")
//     event.Collection = collection
//     event.Record = record
//     return e.App.OnRecordRequestOTPRequest().Trigger(event, func(e *core.RecordCreateOTPRequestEvent) error {
//         ...
//     })
//
// rust: `on_record_request_otp_request` runs after the record lookup and the
//     code generation, before the `_otps` insert/mail (the default chain runs
//     inside `event.next()`). The scenario captures the generated plaintext,
//     the identity and the resolved record, and lets the chain send the mail.

use std::sync::Arc;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{
    MailLog, OtpRequestLog, capture_and_skip_mails, capture_otp_requests, configure_users,
    register_user,
};

#[tokio::test]
async fn auth_006_request_otp_mints_a_code_and_fires_the_request_hook() {
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let (request_sink, mail_sink) = (Arc::clone(&requests), Arc::clone(&mails));
    let app = boot_with(move |hooks| {
        capture_otp_requests(hooks, request_sink);
        // Keep the generated code observable through the mail as well: the
        // default chain renders `{OTP}` into the template before sending, and
        // skipping the transport keeps the scenario off `sendmail`.
        capture_and_skip_mails(hooks, mail_sink);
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
    assert_eq!(reply.status, 200, "request-otp response: {}", reply.text());
    let otp_id = reply.json()["otpId"]
        .as_str()
        .expect("request-otp answers an otpId")
        .to_owned();
    assert!(!otp_id.is_empty(), "the minted OTP id is a real row id");

    let request = {
        let captured = requests.lock().expect("otp request log");
        assert_eq!(captured.len(), 1, "the hook fires exactly once");
        captured[0].clone()
    };
    let otp_length = app
        .app()
        .collection("users")
        .expect("users collection")
        .options
        .as_auth()
        .expect("users is an auth collection")
        .otp
        .length as usize;
    assert_eq!(
        request.password.len(),
        otp_length,
        "the code uses the collection's configured OTP length"
    );
    assert!(
        request.password.chars().all(|digit| digit.is_ascii_digit()),
        "PocketBase's OTP alphabet is 1234567890, got {:?}",
        request.password
    );
    assert_eq!(request.identity, "otp@corpus.local");
    assert_eq!(request.record_email, "otp@corpus.local");

    let (subject, html) = {
        let captured = mails.lock().expect("mail log");
        assert_eq!(captured.len(), 1, "the default chain mails the code once");
        (captured[0].subject.clone(), captured[0].html.clone())
    };
    assert!(
        subject.contains("OTP"),
        "the mail uses the collection's OTP template, got {subject:?}"
    );
    assert!(
        html.contains(&request.password),
        "the OTP mail contains the code the hook observed: {html}"
    );
}
