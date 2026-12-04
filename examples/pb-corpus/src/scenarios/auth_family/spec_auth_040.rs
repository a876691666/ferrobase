// id: spec-platform-security-002
// pb_ref: Random strings, encryption and regex-based secrets — tools/security/crypto.go:46
// design intent: `RandomString(n)` uses a base62 alphabet for generated ids and
// keys; `Encrypt`/`Decrypt` implement AES-256-GCM with the settings key (a
// wrong key cannot decrypt); `RandomStringByRegex` generates values matching the
// caller's pattern (the OTP helper is its `\\d{N}` user, and the auth-alert
// store uses it too).
//
// 场景摘要：RandomString(15) has length 15 and only alphanumerics; Encrypt then
// Decrypt round-trips and a wrong key fails; RandomStringByRegex(`\d{6}`) yields
// 6 digits.
//
// Deviation: `ferrobase-auth`'s random helpers are not a dependency of the
// corpus package. The same generators are observed through their public
// effects: record ids are the 15-character base62 `RandomString(15)` values,
// the OTP generator is the regex-driven `\d{length}` path, and
// `ferrobase_core::crypto` exposes the AES-GCM settings helpers directly.

use std::sync::Arc;

use ferrobase_core::crypto::{decrypt, encrypt};
use serde_json::json;

use crate::{boot_with, post_json};

use super::{OtpRequestLog, capture_otp_requests, configure_users, register_user};

#[tokio::test]
async fn spec_auth_040_crypto_and_random_helpers_round_trip() {
    // AES-256-GCM round-trip with the settings encryption helpers.
    let key = "0123456789abcdef0123456789abcdef";
    let plaintext = b"superuserIPs=[\"10.0.0.0/8\"]";
    let ciphertext = encrypt(plaintext, key).expect("encrypt");
    assert_ne!(ciphertext.as_bytes(), plaintext.as_slice());
    let decrypted = decrypt(&ciphertext, key).expect("decrypt with the right key");
    assert_eq!(decrypted, plaintext.to_vec());
    assert!(
        decrypt(&ciphertext, "fedcba9876543210fedcba9876543210").is_err(),
        "a wrong key must not decrypt the settings value"
    );
    assert!(
        decrypt("not-base64", key).is_err(),
        "corrupted ciphertext is rejected"
    );

    // The OTP generator is the `\d{length}` regex path.
    let requests: OtpRequestLog = Arc::default();
    let request_sink = Arc::clone(&requests);
    let app = boot_with(move |hooks| {
        capture_otp_requests(hooks, request_sink);
    })
    .await;
    configure_users(&app, |options| {
        options.otp.enabled = true;
        options.otp.length = 6;
    })
    .await;
    let user = register_user(&app, "users", "random@corpus.local", "secret123").await;

    // Record ids are the base62 `RandomString(15)` alphabet.
    let id = user["id"].as_str().expect("registered user id");
    assert_eq!(id.len(), 15, "PocketBase record ids are 15 random chars");
    assert!(
        id.chars()
            .all(|character| character.is_ascii_alphanumeric()),
        "the base62 alphabet is alphanumeric, got {id:?}"
    );

    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "random@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "request-otp: {}", reply.text());
    let code = requests
        .lock()
        .expect("otp request log")
        .first()
        .expect("the request hook captured the generated code")
        .password
        .clone();
    assert_eq!(code.len(), 6, "the configured regex length is honored");
    assert!(
        code.chars().all(|digit| digit.is_ascii_digit()),
        "the OTP regex is \\d{{6}}, got {code:?}"
    );
}
