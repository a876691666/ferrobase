//! PocketBase-compatible authentication and cryptography primitives.
//!
//! This crate is a standalone library: it performs no I/O, opens no database and
//! mounts no HTTP routes. The integration layer (`ferrobase-api`) composes it
//! with collections, records and storage.
//!
//! # Compatibility target
//!
//! The behaviour mirrors PocketBase v0.42.3, files:
//!
//! * `core/record_tokens.go` — JWT record tokens (`auth`, `file`,
//!   `verification`, `passwordReset`, `emailChange`).
//! * `tools/security/jwt.go` — HS256 signing/parsing.
//! * `core/field_password.go` — bcrypt password hashes (`$2a$`, cost 10).
//! * `core/otp_model.go`, `apis/record_auth_otp_request.go` — OTP sessions.
//! * `core/mfa_model.go`, `apis/record_helpers.go` — MFA sessions.
//! * `core/collection_model_auth_options.go` — default durations and lengths.
//! * `apis/record_auth_methods.go` — OAuth2 auth URL/state/PKCE response shape.
//! * `tools/auth/*.go` — OAuth2 provider defaults.
//! * `apis/file.go` — private file tokens.
//!
//! # Key derivation
//!
//! PocketBase signs a record token with the concatenation of the record's
//! `tokenKey` and the collection's token secret:
//!
//! ```text
//! signing_key = record.tokenKey() + collection.<token>.secret
//! ```
//!
//! There is no separator between the two parts. [`jwt::compose_signing_key`]
//! implements exactly that (and reports [`AuthError::MissingSigningKey`] when
//! both parts are empty, mirroring the Go guard).
//!
//! # Secrets are never logged
//!
//! [`AuthError`] deliberately carries no key material. Consumers must not log
//! [`jwt::Claims`] payloads or password/OTP hashes.
//!
//! # Missing from PocketBase: TOTP
//!
//! Upstream PocketBase v0.42.3 has no TOTP authenticator support. Its MFA only
//! requires a *second* enabled auth method (`password`, `oauth2` or `otp`).
//! [`totp`] is therefore a Ferrobase extension with no Go counterpart; do not
//! advertise it as PocketBase-compatible.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::time::{SystemTime, UNIX_EPOCH};

pub mod crypto;
pub mod error;
pub mod file_token;
pub mod jwt;
pub mod mfa;
pub mod oauth2;
pub mod otp;
pub mod password;
pub mod providers;
pub mod random;
pub mod totp;

pub use error::{AuthError, Result};

/// System collection that stores one-time-password sessions (`_otps`).
pub const COLLECTION_NAME_OTPS: &str = "_otps";
/// System collection that stores MFA sessions (`_mfas`).
pub const COLLECTION_NAME_MFAS: &str = "_mfas";
/// System collection that stores OAuth2 relations (`_externalAuths`).
pub const COLLECTION_NAME_EXTERNAL_AUTHS: &str = "_externalAuths";
/// System collection that stores auth origin fingerprints (`_authOrigins`).
pub const COLLECTION_NAME_AUTH_ORIGINS: &str = "_authOrigins";

/// Default auth token duration in seconds (5 days).
pub const AUTH_TOKEN_DURATION_SECS: i64 = 432_000;
/// Default password-reset token duration in seconds (30 minutes).
pub const PASSWORD_RESET_TOKEN_DURATION_SECS: i64 = 1_800;
/// Default email-change token duration in seconds (30 minutes).
pub const EMAIL_CHANGE_TOKEN_DURATION_SECS: i64 = 1_800;
/// Default email-verification token duration in seconds (1 day).
pub const VERIFICATION_TOKEN_DURATION_SECS: i64 = 86_400;
/// Default private file token duration in seconds (3 minutes).
pub const FILE_TOKEN_DURATION_SECS: i64 = 180;
/// Default OTP duration in seconds (3 minutes).
pub const OTP_DURATION_SECS: i64 = 180;
/// Default OTP code length (8 digits).
pub const OTP_LENGTH: usize = 8;
/// Default MFA session duration in seconds (10 minutes).
pub const MFA_DURATION_SECS: i64 = 600;
/// Minimum duration allowed for a collection token config (10 seconds).
pub const TOKEN_MIN_DURATION_SECS: i64 = 10;
/// Maximum duration allowed for a collection token config (~3 years).
pub const TOKEN_MAX_DURATION_SECS: i64 = 94_670_856;

/// Current UNIX timestamp in seconds.
///
/// Tokens expire at whole-second precision, matching PocketBase's
/// `time.Now().Add(duration).Unix()`.
#[must_use]
pub fn now_unix() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}
