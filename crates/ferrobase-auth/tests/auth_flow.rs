//! Cross-module auth flows: the pieces the API layer wires together.
//!
//! These tests use only the public API and no I/O, mirroring the order of
//! PocketBase's handlers.

use std::time::Duration;

use ferrobase_auth::error::AuthError;
use ferrobase_auth::jwt::{self, TokenType};
use ferrobase_auth::mfa::{MFA_METHOD_OTP, MFA_METHOD_PASSWORD, MfaSession};
use ferrobase_auth::otp::{self, OtpSession};
use ferrobase_auth::password;

const TOKEN_KEY: &str = "record-token-key";
const COLLECTION_ID: &str = "pbc_collection";
const RECORD_ID: &str = "record123";
const AUTH_SECRET: &str = "collection-auth-secret";
const FILE_SECRET: &str = "collection-file-secret";
const NOW: i64 = 1_700_000_000;

#[test]
fn password_auth_then_refresh_then_file_token() {
    // 1. Password field hashing (record create/update).
    let hash = password::hash_password("correct horse battery staple").unwrap();
    assert!(hash.starts_with("$2a$10$"));

    // 2. auth-with-password validates the hash.
    assert!(password::verify_password(
        "correct horse battery staple",
        &hash
    ));
    assert!(!password::verify_password("wrong", &hash));

    // 3. Issue a refreshable auth token with the composed record key.
    let auth_token = jwt::sign_record_token(
        jwt::auth_claims(RECORD_ID, COLLECTION_ID),
        TOKEN_KEY,
        AUTH_SECRET,
        Duration::from_secs(ferrobase_auth::AUTH_TOKEN_DURATION_SECS as u64),
        NOW,
    )
    .unwrap();

    // 4. auth-refresh accepts `auth` tokens and sees `refreshable=true`.
    let claims = jwt::verify_record_token_at(
        &auth_token,
        TOKEN_KEY,
        AUTH_SECRET,
        &[TokenType::Auth],
        NOW + 10,
    )
    .unwrap();
    assert!(claims.is_refreshable());
    claims.validate_record_claims().unwrap();

    // 5. A new token can be issued for the refreshed session.
    let refreshed = jwt::sign_record_token(
        jwt::auth_claims(&claims.id, COLLECTION_ID),
        TOKEN_KEY,
        AUTH_SECRET,
        Duration::from_secs(60),
        NOW + 10,
    )
    .unwrap();
    assert_ne!(auth_token, refreshed);
    assert!(
        jwt::verify_record_token_at(
            &refreshed,
            TOKEN_KEY,
            AUTH_SECRET,
            &[TokenType::Auth],
            NOW + 20
        )
        .is_ok()
    );

    // 6. POST /api/files/token uses its own collection secret.
    let file_token = ferrobase_auth::file_token::sign_file_token(
        &claims.id,
        COLLECTION_ID,
        TOKEN_KEY,
        FILE_SECRET,
        Duration::from_secs(ferrobase_auth::FILE_TOKEN_DURATION_SECS as u64),
        NOW + 10,
    )
    .unwrap();
    let file_claims = ferrobase_auth::file_token::verify_file_token(
        &file_token,
        TOKEN_KEY,
        FILE_SECRET,
        NOW + 11,
    )
    .unwrap();
    assert!(ferrobase_auth::file_token::file_token_authorizes(
        &file_claims,
        RECORD_ID,
        COLLECTION_ID
    ));

    // The file token must not be usable as an auth token.
    assert_eq!(
        jwt::verify_record_token_at(
            &file_token,
            TOKEN_KEY,
            AUTH_SECRET,
            &[TokenType::Auth],
            NOW + 11
        ),
        Err(AuthError::InvalidToken)
    );
}

#[test]
fn otp_auth_flow_is_single_use() {
    let code = otp::generate_otp(ferrobase_auth::OTP_LENGTH).unwrap();
    let hash = otp::hash_otp(&code).unwrap();

    let session = OtpSession::new(COLLECTION_ID, RECORD_ID, "user@example.com", NOW);
    assert!(session.matches_record(COLLECTION_ID, RECORD_ID));

    session
        .verify_and_consume(
            &code,
            &hash,
            Duration::from_secs(ferrobase_auth::OTP_DURATION_SECS as u64),
            NOW + 60,
        )
        .unwrap();

    // Replay is rejected.
    assert_eq!(
        session.verify_and_consume(
            &code,
            &hash,
            Duration::from_secs(ferrobase_auth::OTP_DURATION_SECS as u64),
            NOW + 61,
        ),
        Err(AuthError::OtpAlreadyUsed)
    );

    // A fresh OTP for the same record still uses the OTP token secret.
    let second = otp::generate_otp(ferrobase_auth::OTP_LENGTH).unwrap();
    let second_hash = otp::hash_otp(&second).unwrap();
    let second_session = OtpSession::new(COLLECTION_ID, RECORD_ID, "user@example.com", NOW + 61);
    second_session
        .verify_and_consume(
            &second,
            &second_hash,
            Duration::from_secs(ferrobase_auth::OTP_DURATION_SECS as u64),
            NOW + 62,
        )
        .unwrap();

    // OTP sessions can also mint a normal auth token (PB uses the auth secret).
    let token = jwt::sign_record_token(
        jwt::auth_claims(RECORD_ID, COLLECTION_ID),
        TOKEN_KEY,
        AUTH_SECRET,
        Duration::from_secs(60),
        NOW + 62,
    )
    .unwrap();
    assert!(
        jwt::verify_record_token_at(&token, TOKEN_KEY, AUTH_SECRET, &[TokenType::Auth], NOW + 63)
            .is_ok()
    );
}

#[test]
fn mfa_requires_a_second_different_method() {
    let duration = Duration::from_secs(ferrobase_auth::MFA_DURATION_SECS as u64);
    let session = MfaSession::new(COLLECTION_ID, RECORD_ID, MFA_METHOD_PASSWORD, NOW);

    // 1. First factor answers 401 {mfaId}.
    // 2. Repeating the same method is rejected.
    assert_eq!(
        session.check_second_factor(
            COLLECTION_ID,
            RECORD_ID,
            MFA_METHOD_PASSWORD,
            duration,
            NOW + 5
        ),
        Err(AuthError::MfaDifferentMethodRequired)
    );

    // 3. A different method completes the flow; the caller deletes the session.
    session
        .check_second_factor(COLLECTION_ID, RECORD_ID, MFA_METHOD_OTP, duration, NOW + 5)
        .unwrap();

    // 4. Expired sessions cannot complete even with the right method.
    assert_eq!(
        session.check_second_factor(
            COLLECTION_ID,
            RECORD_ID,
            MFA_METHOD_OTP,
            duration,
            NOW + 601
        ),
        Err(AuthError::MfaExpired)
    );
}

#[test]
fn verification_and_email_change_tokens_are_collection_bound() {
    let verification = jwt::sign_record_token(
        jwt::verification_claims(RECORD_ID, COLLECTION_ID, "user@example.com"),
        TOKEN_KEY,
        AUTH_SECRET,
        Duration::from_secs(ferrobase_auth::VERIFICATION_TOKEN_DURATION_SECS as u64),
        NOW,
    )
    .unwrap();

    let claims = jwt::verify_record_token_at(
        &verification,
        TOKEN_KEY,
        AUTH_SECRET,
        &[TokenType::Verification],
        NOW + 1,
    )
    .unwrap();
    assert_eq!(claims.email.as_deref(), Some("user@example.com"));
    assert_eq!(claims.collection_id.as_deref(), Some(COLLECTION_ID));

    // The email-change token carries both addresses.
    let email_change = jwt::sign_record_token(
        jwt::email_change_claims(
            RECORD_ID,
            COLLECTION_ID,
            "old@example.com",
            "new@example.com",
        ),
        TOKEN_KEY,
        AUTH_SECRET,
        Duration::from_secs(ferrobase_auth::EMAIL_CHANGE_TOKEN_DURATION_SECS as u64),
        NOW,
    )
    .unwrap();
    let claims = jwt::verify_record_token_at(
        &email_change,
        TOKEN_KEY,
        AUTH_SECRET,
        &[TokenType::EmailChange],
        NOW + 1,
    )
    .unwrap();
    assert_eq!(claims.email.as_deref(), Some("old@example.com"));
    assert_eq!(claims.new_email.as_deref(), Some("new@example.com"));

    // Wrong collection secret => invalid signature.
    assert_eq!(
        jwt::verify_record_token_at(
            &verification,
            TOKEN_KEY,
            "another-collection-secret",
            &[],
            NOW + 1
        ),
        Err(AuthError::InvalidToken)
    );
}
