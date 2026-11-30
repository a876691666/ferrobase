//! One-time-password authentication primitives (`core/otp_model.go`,
//! `apis/record_auth_otp_request.go`, `apis/record_auth_with_otp.go`).
//!
//! PocketBase's OTP flow:
//!
//! 1. `POST /auth-request-otp` generates a numeric code with
//!    `RandomStringWithAlphabet(cfg.Length, "1234567890")`, stores the *bcrypt
//!    hash* in the `_otps` record's password field and emails the plain code.
//! 2. `POST /auth-with-otp` checks the collection ref, expiration, the bcrypt
//!    hash and then deletes the OTP record (single use).
//!
//! This module owns the code generation, hashing, expiry and single-use checks.
//! The persisted `_otps` row itself belongs to the integration layer; when a
//! row is loaded, [`OtpSession`] performs the same checks in the same order.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::crypto::constant_time_eq_str;
use crate::error::{AuthError, Result};
use crate::password::{hash_password, verify_password};
use crate::random::random_digits;

/// Alphabet used by PocketBase for OTP codes (all decimal digits).
pub const OTP_ALPHABET: &str = "1234567890";
/// Minimum OTP length accepted by `OTPConfig` validation.
pub const MIN_OTP_LENGTH: usize = 4;

/// Generates a numeric OTP code of `length` digits.
///
/// # Errors
///
/// Returns [`AuthError::InvalidOtp`] when `length < 4` (PocketBase's
/// `OTPConfig.Length` constraint).
pub fn generate_otp(length: usize) -> Result<String> {
    if length < MIN_OTP_LENGTH {
        return Err(AuthError::InvalidOtp);
    }
    Ok(random_digits(length))
}

/// Hashes an OTP code exactly like a stored one-time password.
///
/// PocketBase persists OTP codes through the `password` field
/// (`OTP.SetPassword`), so the hash is bcrypt `$2a$` with cost 10.
///
/// # Errors
///
/// See [`crate::password::hash_password`].
pub fn hash_otp(code: &str) -> Result<String> {
    hash_password(code)
}

/// Verifies an OTP code against its stored bcrypt hash.
///
/// Uses bcrypt's constant-time comparison; a malformed hash yields `false`.
#[must_use]
pub fn verify_otp(code: &str, hash: &str) -> bool {
    verify_password(code, hash)
}

/// Returns `true` when an OTP created at `created` (UNIX seconds) is older than
/// `max_elapsed` (Go `OTP.HasExpired`: `time.Since(created) > maxElapsed`).
#[must_use]
pub fn otp_has_expired(created: i64, max_elapsed: Duration, now: i64) -> bool {
    let max_elapsed = i64::try_from(max_elapsed.as_secs()).unwrap_or(i64::MAX);
    now.saturating_sub(created) > max_elapsed
}

/// Compares a submitted OTP code with a stored plain code in constant time.
///
/// PocketBase never stores plain OTP codes, so this helper only exists for
/// custom integrations (for example an SMS gateway that echoes the code).
#[must_use]
pub fn otp_code_matches(submitted: &str, expected: &str) -> bool {
    constant_time_eq_str(submitted, expected)
}

/// In-memory view of an `_otps` record.
#[derive(Debug)]
pub struct OtpSession {
    /// `collectionRef` field.
    pub collection_ref: String,
    /// `recordRef` field.
    pub record_ref: String,
    /// `sentTo` field (email/phone the code was delivered to).
    pub sent_to: String,
    /// `created` field as UNIX seconds.
    pub created: i64,
    consumed: AtomicBool,
}

impl OtpSession {
    /// Creates a new unconsumed session.
    #[must_use]
    pub fn new(
        collection_ref: impl Into<String>,
        record_ref: impl Into<String>,
        sent_to: impl Into<String>,
        created: i64,
    ) -> Self {
        Self {
            collection_ref: collection_ref.into(),
            record_ref: record_ref.into(),
            sent_to: sent_to.into(),
            created,
            consumed: AtomicBool::new(false),
        }
    }

    /// Returns `true` when this session targets `collection_ref`/`record_ref`.
    #[must_use]
    pub fn matches_record(&self, collection_ref: &str, record_ref: &str) -> bool {
        self.collection_ref == collection_ref && self.record_ref == record_ref
    }

    /// Returns `true` when the session is older than `max_elapsed`.
    #[must_use]
    pub fn has_expired(&self, max_elapsed: Duration, now: i64) -> bool {
        otp_has_expired(self.created, max_elapsed, now)
    }

    /// Returns `true` when the session has already been consumed.
    #[must_use]
    pub fn is_consumed(&self) -> bool {
        self.consumed.load(Ordering::SeqCst)
    }

    /// Validates and consumes the OTP in one step.
    ///
    /// Check order mirrors `apis/record_auth_with_otp.go`: expiration first,
    /// then the bcrypt hash; only a successful verification consumes the
    /// single-use token.
    ///
    /// # Errors
    ///
    /// * [`AuthError::OtpExpired`] — older than `max_elapsed`.
    /// * [`AuthError::InvalidOtp`] — code does not match or hash is malformed.
    /// * [`AuthError::OtpAlreadyUsed`] — the session was consumed already.
    pub fn verify_and_consume(
        &self,
        code: &str,
        hash: &str,
        max_elapsed: Duration,
        now: i64,
    ) -> Result<()> {
        if self.is_consumed() {
            return Err(AuthError::OtpAlreadyUsed);
        }
        if self.has_expired(max_elapsed, now) {
            return Err(AuthError::OtpExpired);
        }
        if !verify_otp(code, hash) {
            return Err(AuthError::InvalidOtp);
        }
        // Claim the single-use slot atomically; a concurrent request that
        // verified the same code loses the race and must not authenticate.
        if self
            .consumed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(AuthError::OtpAlreadyUsed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OTP_DURATION_SECS;

    #[test]
    fn generated_otp_has_requested_length_and_only_digits() {
        let code = generate_otp(8).unwrap();
        assert_eq!(code.len(), 8);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn otp_length_below_pocketbase_minimum_is_rejected() {
        assert_eq!(generate_otp(3), Err(AuthError::InvalidOtp));
        assert!(generate_otp(4).is_ok());
    }

    #[test]
    fn otp_hash_verifies_and_is_bcrypt_2a() {
        let code = generate_otp(8).unwrap();
        let hash = hash_otp(&code).unwrap();
        assert!(hash.starts_with("$2a$10$"));
        assert!(verify_otp(&code, &hash));
        assert!(!verify_otp("00000000", &hash));
    }

    #[test]
    fn expiry_is_strictly_greater_than_duration() {
        let duration = Duration::from_secs(OTP_DURATION_SECS as u64);
        assert!(!otp_has_expired(1_000, duration, 1_180));
        assert!(otp_has_expired(1_000, duration, 1_181));
    }

    #[test]
    fn session_is_single_use() {
        let code = "12345678";
        let hash = hash_otp(code).unwrap();
        let session = OtpSession::new("col", "rec", "user@example.com", 1_000);
        let duration = Duration::from_secs(180);

        assert_eq!(
            session.verify_and_consume(code, &hash, duration, 1_100),
            Ok(())
        );
        assert_eq!(
            session.verify_and_consume(code, &hash, duration, 1_101),
            Err(AuthError::OtpAlreadyUsed)
        );
    }

    #[test]
    fn session_rejects_wrong_and_expired_codes() {
        let code = "87654321";
        let hash = hash_otp(code).unwrap();
        let duration = Duration::from_secs(180);

        let expired = OtpSession::new("col", "rec", "", 1_000);
        assert_eq!(
            expired.verify_and_consume(code, &hash, duration, 1_200),
            Err(AuthError::OtpExpired)
        );
        assert!(!expired.is_consumed());

        let wrong = OtpSession::new("col", "rec", "", 1_000);
        assert_eq!(
            wrong.verify_and_consume("11111111", &hash, duration, 1_100),
            Err(AuthError::InvalidOtp)
        );
        assert!(!wrong.is_consumed());
        assert!(wrong.matches_record("col", "rec"));
        assert!(!wrong.matches_record("col", "other"));
    }

    #[test]
    fn plain_code_comparison_is_timing_safe_and_correct() {
        assert!(otp_code_matches("12345678", "12345678"));
        assert!(!otp_code_matches("12345678", "12345679"));
        assert!(!otp_code_matches("1234567", "12345678"));
    }
}
