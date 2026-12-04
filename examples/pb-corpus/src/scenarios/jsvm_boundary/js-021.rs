// id: js-021
// source: benallfree/pocketbase-otp
//         https://github.com/benallfree/pocketbase-otp/blob/54f444e2f0ac47d7105f99594782d90151651c27/src/hooks.pb.js#L1-L6
//         (MIT, 54f444e2f0ac47d7105f99594782d90151651c27)
// go:
//   routerAdd('POST', '/api/otp/auth', (c) => {
//     return require('pocketbase-otp/dist/main').AuthHandler(c)
//   })
//
//   routerAdd('POST', '/api/otp/verify', (c) => {
//     return require('pocketbase-otp/dist/main').VerifyHandler(c)
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: both `routerAdd` calls → `RouteTable::post`; the `require(...)` that
// loads the handler from a module → the handler closures below, compiled into
// the extension (a Rust plugin links its handler code at compile time, so the
// module boundary is a `mod`, not `require`).
//
// The pair implements the same two-step contract the JS package exposes: the
// auth route mints a single-use challenge, the verify route exchanges it for a
// session token and rejects a wrong or reused code with PocketBase's `400`
// envelope.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

/// The code the stubbed delivery channel would have emailed.
const OTP_CODE: &str = "123456";

#[tokio::test]
async fn js_021_otp_auth_and_verify_routes() {
    let mut test = RouteTest::boot().await;
    let challenges: Arc<Mutex<HashMap<String, String>>> = Arc::default();

    let auth = {
        let challenges = Arc::clone(&challenges);
        move |mut context: RouteContext| {
            let challenges = Arc::clone(&challenges);
            async move {
                static NEXT: AtomicUsize = AtomicUsize::new(1);
                let body: Value = context.json().await?;
                let email = body
                    .get("email")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                if email.is_empty() {
                    return Err(ApiError::bad_request("Email is required."));
                }
                let id = format!("otp_{:08}", NEXT.fetch_add(1, Ordering::SeqCst));
                challenges
                    .lock()
                    .expect("challenge store")
                    .insert(id.clone(), OTP_CODE.to_owned());
                Ok::<_, ApiError>(Response::json(json!({
                    "challengeId": id,
                    "expiresIn": 300,
                })))
            }
        }
    };

    let verify = {
        let challenges = Arc::clone(&challenges);
        move |mut context: RouteContext| {
            let challenges = Arc::clone(&challenges);
            async move {
                let body: Value = context.json().await?;
                let challenge_id = body
                    .get("challengeId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let code = body
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();

                // Single use: a verify attempt consumes the challenge.
                let expected = challenges
                    .lock()
                    .expect("challenge store")
                    .remove(&challenge_id);
                match expected {
                    Some(expected) if expected == code => {
                        Ok::<_, ApiError>(Response::json(json!({
                            "token": format!("otp-session-{challenge_id}"),
                        })))
                    }
                    _ => Err(ApiError::bad_request("Invalid or expired code.")),
                }
            }
        }
    };

    test.start(|table| {
        table.post("/api/otp/auth", auth);
        table.post("/api/otp/verify", verify);
    })
    .await;

    // Missing identity: the handler's own 400.
    let reply = test.post_json("/api/otp/auth", json!({})).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["message"], json!("Email is required."));

    // Mint a challenge.
    let reply = test
        .post_json("/api/otp/auth", json!({ "email": "otp@corpus.local" }))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let challenge = reply.json();
    let challenge_id = challenge["challengeId"]
        .as_str()
        .expect("challenge id")
        .to_owned();
    assert!(challenge_id.starts_with("otp_"), "{challenge_id}");
    assert_eq!(challenge["expiresIn"], json!(300));

    // A wrong code is rejected and burns the challenge (single use).
    let reply = test
        .post_json(
            "/api/otp/verify",
            json!({ "challengeId": challenge_id, "code": "000000" }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["message"], json!("Invalid or expired code."));

    // A fresh challenge verifies once, then the same id is expired.
    let reply = test
        .post_json("/api/otp/auth", json!({ "email": "otp@corpus.local" }))
        .await;
    let challenge_id = reply.json()["challengeId"]
        .as_str()
        .expect("challenge id")
        .to_owned();

    let reply = test
        .post_json(
            "/api/otp/verify",
            json!({ "challengeId": challenge_id, "code": OTP_CODE }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json()["token"],
        json!(format!("otp-session-{challenge_id}"))
    );

    let reply = test
        .post_json(
            "/api/otp/verify",
            json!({ "challengeId": challenge_id, "code": OTP_CODE }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["message"], json!("Invalid or expired code."));

    test.shutdown().await;
}
