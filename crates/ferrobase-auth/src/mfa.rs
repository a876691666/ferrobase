//! Multi-factor authentication session rules (`core/mfa_model.go`,
//! `apis/record_helpers.go`).
//!
//! PocketBase MFA is **not** an authenticator app. When a collection enables
//! MFA, a successful first-factor auth creates an `_mfas` record and answers
//! `401 {"mfaId": "..."}`. The client then authenticates again with a
//! *different* enabled method (`password`, `oauth2` or `otp`) plus the same
//! `mfaId`; the second success consumes the session.
//!
//! TOTP-style authenticators are not part of PocketBase v0.42.3; see
//! [`crate::totp`] for that Ferrobase extension.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use crate::error::{AuthError, Result};

/// MFA method `password` (`core.MFAMethodPassword`).
pub const MFA_METHOD_PASSWORD: &str = "password";
/// MFA method `oauth2` (`core.MFAMethodOAuth2`).
pub const MFA_METHOD_OAUTH2: &str = "oauth2";
/// MFA method `otp` (`core.MFAMethodOTP`).
pub const MFA_METHOD_OTP: &str = "otp";

/// A PocketBase authentication method usable as an MFA factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MfaMethod {
    /// Password authentication.
    Password,
    /// OAuth2 authentication.
    OAuth2,
    /// One-time-password authentication.
    Otp,
}

impl MfaMethod {
    /// All three methods.
    pub const ALL: [Self; 3] = [Self::Password, Self::OAuth2, Self::Otp];

    /// Wire name stored in the `method` field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Password => MFA_METHOD_PASSWORD,
            Self::OAuth2 => MFA_METHOD_OAUTH2,
            Self::Otp => MFA_METHOD_OTP,
        }
    }
}

impl fmt::Display for MfaMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MfaMethod {
    type Err = AuthError;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            MFA_METHOD_PASSWORD => Ok(Self::Password),
            MFA_METHOD_OAUTH2 => Ok(Self::OAuth2),
            MFA_METHOD_OTP => Ok(Self::Otp),
            // Reuse the OTP-facing error: PB has no dedicated MFA-method error
            // and the API answers with a generic 400.
            _ => Err(AuthError::InvalidMfaSession),
        }
    }
}

/// In-memory view of an `_mfas` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MfaSession {
    /// `collectionRef` field.
    pub collection_ref: String,
    /// `recordRef` field.
    pub record_ref: String,
    /// `method` field — the *first* factor that created the session.
    pub method: String,
    /// `created` field as UNIX seconds.
    pub created: i64,
}

impl MfaSession {
    /// Creates a session for the first successful factor.
    #[must_use]
    pub fn new(
        collection_ref: impl Into<String>,
        record_ref: impl Into<String>,
        method: impl Into<String>,
        created: i64,
    ) -> Self {
        Self {
            collection_ref: collection_ref.into(),
            record_ref: record_ref.into(),
            method: method.into(),
            created,
        }
    }

    /// Returns `true` when the session is older than `max_elapsed`
    /// (Go `MFA.HasExpired`).
    #[must_use]
    pub fn has_expired(&self, max_elapsed: Duration, now: i64) -> bool {
        let max_elapsed = i64::try_from(max_elapsed.as_secs()).unwrap_or(i64::MAX);
        now.saturating_sub(self.created) > max_elapsed
    }

    /// Applies PocketBase's second-factor checks in PB's order:
    /// expiry, then record/collection binding, then "different method".
    ///
    /// On success the caller must delete the `_mfas` record.
    ///
    /// # Errors
    ///
    /// * [`AuthError::MfaExpired`]
    /// * [`AuthError::InvalidMfaSession`] — wrong record/collection.
    /// * [`AuthError::MfaDifferentMethodRequired`] — same method reused.
    pub fn check_second_factor(
        &self,
        collection_ref: &str,
        record_ref: &str,
        current_method: &str,
        max_elapsed: Duration,
        now: i64,
    ) -> Result<()> {
        if self.has_expired(max_elapsed, now) {
            return Err(AuthError::MfaExpired);
        }
        if self.collection_ref != collection_ref || self.record_ref != record_ref {
            return Err(AuthError::InvalidMfaSession);
        }
        if self.method == current_method {
            return Err(AuthError::MfaDifferentMethodRequired);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MFA_DURATION_SECS;

    fn session() -> MfaSession {
        MfaSession::new("col1", "rec1", MFA_METHOD_PASSWORD, 1_000)
    }

    #[test]
    fn method_round_trip() {
        for method in MfaMethod::ALL {
            assert_eq!(MfaMethod::from_str(method.as_str()), Ok(method));
        }
        assert_eq!(
            MfaMethod::from_str("totp"),
            Err(AuthError::InvalidMfaSession)
        );
        assert_eq!(MfaMethod::Otp.to_string(), "otp");
    }

    #[test]
    fn expiry_is_strictly_greater_than_duration() {
        let duration = Duration::from_secs(MFA_DURATION_SECS as u64);
        assert!(!session().has_expired(duration, 1_600));
        assert!(session().has_expired(duration, 1_601));
    }

    #[test]
    fn second_factor_must_use_a_different_method() {
        let duration = Duration::from_secs(600);
        let session = session();

        assert_eq!(
            session.check_second_factor("col1", "rec1", MFA_METHOD_PASSWORD, duration, 1_100),
            Err(AuthError::MfaDifferentMethodRequired)
        );
        assert_eq!(
            session.check_second_factor("col1", "rec1", MFA_METHOD_OTP, duration, 1_100),
            Ok(())
        );
        assert_eq!(
            session.check_second_factor("col1", "rec1", MFA_METHOD_OAUTH2, duration, 1_100),
            Ok(())
        );
    }

    #[test]
    fn second_factor_is_bound_to_the_record() {
        let duration = Duration::from_secs(600);
        assert_eq!(
            session().check_second_factor("col2", "rec1", MFA_METHOD_OTP, duration, 1_100),
            Err(AuthError::InvalidMfaSession)
        );
        assert_eq!(
            session().check_second_factor("col1", "rec2", MFA_METHOD_OTP, duration, 1_100),
            Err(AuthError::InvalidMfaSession)
        );
    }

    #[test]
    fn expired_session_is_rejected_before_binding_checks() {
        let duration = Duration::from_secs(600);
        assert_eq!(
            session().check_second_factor("wrong", "wrong", MFA_METHOD_PASSWORD, duration, 2_000),
            Err(AuthError::MfaExpired)
        );
    }
}
