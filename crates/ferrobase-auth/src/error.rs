//! Typed authentication errors.
//!
//! Every fallible operation in this crate returns [`AuthError`]. Errors never
//! contain passwords, OTP codes, token strings or signing keys.

use thiserror::Error;

/// Result alias used across the crate.
pub type Result<T> = std::result::Result<T, AuthError>;

/// Authentication/cryptography failure.
///
/// The variants intentionally mirror the observable PocketBase error
/// categories without copying Go error strings that could leak secrets.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// The token is malformed, has an invalid signature or bad claim types.
    #[error("invalid token")]
    InvalidToken,

    /// The token signature is valid but the token has expired.
    #[error("token has expired")]
    TokenExpired,

    /// The token header does not use HS256.
    #[error("invalid token algorithm, only HS256 is supported")]
    InvalidAlgorithm,

    /// The token type is unknown (not one of the five PocketBase token types).
    #[error("unknown token type: {0}")]
    UnknownTokenType(String),

    /// The token type is known but not accepted by the current operation.
    #[error("invalid token type: expected {expected}, got {actual}")]
    InvalidTokenType {
        /// Comma-separated list of accepted token types.
        expected: String,
        /// Token type found in the claims.
        actual: String,
    },

    /// A required JWT claim is missing.
    #[error("missing required claim: {0}")]
    MissingClaim(String),

    /// A record token claim required by `FindAuthRecordByToken` is empty.
    #[error("missing or invalid token claims")]
    MissingTokenClaims,

    /// The composed signing key is empty (`tokenKey + collection secret`).
    #[error("missing or invalid signing key")]
    MissingSigningKey,

    /// A token duration was zero or could not be represented.
    #[error("invalid token duration")]
    InvalidDuration,

    /// Signing a JWT failed.
    #[error("failed to sign token")]
    Signing,

    /// The supplied string is not a valid bcrypt hash.
    #[error("invalid password hash")]
    InvalidPasswordHash,

    /// bcrypt refuses passwords longer than 72 bytes (Go `ErrPasswordTooLong`).
    #[error("password is too long (bcrypt limit is 72 bytes)")]
    PasswordTooLong,

    /// bcrypt cost is outside `4..=31`.
    #[error("bcrypt cost {0} is outside the allowed range 4..=31")]
    InvalidCost(u32),

    /// A password does not satisfy the collection field constraints.
    #[error("invalid password: {0}")]
    InvalidPassword(String),

    /// The OTP code does not match the stored hash.
    #[error("invalid or expired OTP")]
    InvalidOtp,

    /// The OTP session is older than the configured duration.
    #[error("OTP has expired")]
    OtpExpired,

    /// The OTP session was already consumed (single-use violation).
    #[error("OTP was already used")]
    OtpAlreadyUsed,

    /// The OTP session belongs to a different collection/record.
    #[error("OTP does not belong to this record")]
    OtpMismatch,

    /// TOTP secret is not valid RFC 4648 base32 or is too short.
    #[error("invalid TOTP secret")]
    InvalidTotpSecret,

    /// TOTP code is not valid for the supplied time window.
    #[error("invalid TOTP code")]
    InvalidTotpCode,

    /// TOTP provisioning URI could not be built.
    #[error("failed to build TOTP provisioning URI")]
    InvalidTotpUri,

    /// The MFA session is older than the configured duration.
    #[error("invalid or expired MFA session")]
    MfaExpired,

    /// The supplied MFA session belongs to another record/collection.
    #[error("invalid MFA session")]
    InvalidMfaSession,

    /// The second factor must use a different auth method (PB rule).
    #[error("a different authentication method is required")]
    MfaDifferentMethodRequired,

    /// No OAuth2 provider with that name is known.
    #[error("missing provider {0}")]
    UnknownProvider(String),

    /// OAuth2 configuration/URL construction failure.
    #[error("oauth2 error: {0}")]
    OAuth2(String),

    /// A random source or random-string alphabet failed.
    #[error("failed to generate random value")]
    Random,
}

impl AuthError {
    /// Builds the [`AuthError::InvalidTokenType`] variant from typed values.
    pub(crate) fn invalid_token_type(expected: &[crate::jwt::TokenType], actual: &str) -> Self {
        let expected = expected
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(",");
        Self::InvalidTokenType {
            expected,
            actual: actual.to_owned(),
        }
    }
}
