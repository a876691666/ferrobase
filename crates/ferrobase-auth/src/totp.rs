//! TOTP (RFC 6238) helpers — a **Ferrobase extension**, not PocketBase parity.
//!
//! PocketBase v0.42.3 has no authenticator-app support: its `_mfas` collection
//! models "authenticate twice with different methods", not a shared TOTP
//! secret. Nothing in this module is reachable through the PocketBase-compatible
//! auth endpoints unless the integration layer adds an extension route.
//!
//! The implementation uses [`totp_rs`]:
//!
//! * secrets are 160-bit CSPRNG values, base32 (RFC 4648) encoded;
//! * defaults: 6 digits, 30-second step, 1-step skew (SHA-1);
//! * `otpauth://` provisioning URIs are supported.
//!
//! Callers that accept a code should persist the returned step and refuse a
//! second use of the same step (replay protection); [`verify_code_step`]
//! exposes it.

use totp_rs::{Algorithm, Builder, Secret, Totp};

use crate::error::{AuthError, Result};

/// Default number of TOTP digits (RFC 6238 implementations commonly use 6).
pub const DEFAULT_TOTP_DIGITS: u8 = 6;
/// Default TOTP time step in seconds.
pub const DEFAULT_TOTP_STEP_SECS: u64 = 30;
/// Default accepted clock skew in steps.
pub const DEFAULT_TOTP_SKEW: u16 = 1;

/// Hash algorithm used for TOTP code derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TotpAlgorithm {
    /// HMAC-SHA-1 (the RFC 6238 default and the most widely supported).
    #[default]
    Sha1,
    /// HMAC-SHA-256.
    Sha256,
    /// HMAC-SHA-512.
    Sha512,
}

impl TotpAlgorithm {
    /// Name used in `otpauth://` URIs.
    #[must_use]
    pub const fn as_uri_name(self) -> &'static str {
        match self {
            Self::Sha1 => "SHA1",
            Self::Sha256 => "SHA256",
            Self::Sha512 => "SHA512",
        }
    }

    fn to_totp_rs(self) -> Algorithm {
        match self {
            Self::Sha1 => Algorithm::SHA1,
            Self::Sha256 => Algorithm::SHA256,
            Self::Sha512 => Algorithm::SHA512,
        }
    }
}

/// TOTP parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TotpConfig {
    /// Number of digits; `totp-rs`/RFC restrict this to `6..=8`.
    pub digits: u8,
    /// Time step in seconds (must be > 0).
    pub step: u64,
    /// Number of steps accepted before/after the current step.
    pub skew: u16,
    /// Hash algorithm.
    pub algorithm: TotpAlgorithm,
}

impl Default for TotpConfig {
    fn default() -> Self {
        Self {
            digits: DEFAULT_TOTP_DIGITS,
            step: DEFAULT_TOTP_STEP_SECS,
            skew: DEFAULT_TOTP_SKEW,
            algorithm: TotpAlgorithm::default(),
        }
    }
}

/// Generates a new base32-encoded TOTP secret (160 bits of CSPRNG data).
#[must_use]
pub fn generate_secret() -> String {
    Secret::generate().to_base32()
}

/// Builds a configured [`Totp`] from a base32 secret.
fn build(
    secret_base32: &str,
    config: TotpConfig,
    issuer: Option<&str>,
    account: &str,
) -> Result<Totp> {
    let secret =
        Secret::try_from_base32(secret_base32.trim()).map_err(|_| AuthError::InvalidTotpSecret)?;

    let mut builder = Builder::new()
        .with_secret(secret)
        .with_algorithm(config.algorithm.to_totp_rs())
        .with_digits(config.digits)
        .with_step_duration(config.step)
        .with_skew(config.skew)
        .with_account_name(account);

    if let Some(issuer) = issuer {
        builder = builder.with_issuer(Some(issuer));
    }

    builder.build().map_err(|_| AuthError::InvalidTotpSecret)
}

/// Generates the TOTP code for `unix_time`.
///
/// # Errors
///
/// * [`AuthError::InvalidTotpSecret`] — bad/too-short base32 secret or invalid
///   config (digits outside `6..=8`, zero step).
/// * [`AuthError::InvalidTotpCode`] — negative timestamp.
pub fn generate_code(secret_base32: &str, config: TotpConfig, unix_time: i64) -> Result<String> {
    let time = u64::try_from(unix_time).map_err(|_| AuthError::InvalidTotpCode)?;
    let totp = build(secret_base32, config, None, "")?;
    Ok(totp.generate(time).to_string())
}

/// Generates the code for the current system time.
///
/// # Errors
///
/// See [`generate_code`].
pub fn generate_code_now(secret_base32: &str, config: TotpConfig) -> Result<String> {
    generate_code(secret_base32, config, crate::now_unix())
}

/// Verifies a TOTP code, honouring [`TotpConfig::skew`].
///
/// Returns `Ok(true)`/`Ok(false)` for a well-formed secret; a malformed secret
/// is an error.
///
/// # Errors
///
/// See [`generate_code`].
pub fn verify_code(
    secret_base32: &str,
    code: &str,
    config: TotpConfig,
    unix_time: i64,
) -> Result<bool> {
    Ok(verify_code_step(secret_base32, code, config, unix_time)?.is_some())
}

/// Verifies a TOTP code and returns the matched time step.
///
/// The step can be persisted to reject code replay within the same window.
///
/// # Errors
///
/// See [`generate_code`].
pub fn verify_code_step(
    secret_base32: &str,
    code: &str,
    config: TotpConfig,
    unix_time: i64,
) -> Result<Option<u64>> {
    let time = u64::try_from(unix_time).map_err(|_| AuthError::InvalidTotpCode)?;
    let totp = build(secret_base32, config, None, "")?;
    Ok(totp.check(code, time))
}

/// Builds an `otpauth://totp/...` provisioning URI.
///
/// # Errors
///
/// * [`AuthError::InvalidTotpSecret`] — invalid secret/config.
/// * [`AuthError::InvalidTotpUri`] — empty account name or an issuer/account
///   containing `:` (rejected by the Key URI format).
pub fn provisioning_uri(
    secret_base32: &str,
    issuer: &str,
    account_name: &str,
    config: TotpConfig,
) -> Result<String> {
    if account_name.is_empty() {
        return Err(AuthError::InvalidTotpUri);
    }
    let totp =
        build(secret_base32, config, Some(issuer), account_name).map_err(|error| match error {
            AuthError::InvalidTotpSecret => AuthError::InvalidTotpUri,
            other => other,
        })?;
    totp.to_url().map_err(|_| AuthError::InvalidTotpUri)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6238 test secret: the ASCII bytes of "12345678901234567890".
    const RFC_SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    fn rfc_config() -> TotpConfig {
        TotpConfig {
            digits: 8,
            step: 30,
            skew: 0,
            algorithm: TotpAlgorithm::Sha1,
        }
    }

    #[test]
    fn matches_rfc6238_test_vector_at_t59() {
        // RFC 6238 appendix B, SHA-1, T = 59.
        assert_eq!(
            generate_code(RFC_SECRET, rfc_config(), 59).unwrap(),
            "94287082"
        );
    }

    #[test]
    fn verify_accepts_current_step_and_rejects_other_steps_without_skew() {
        let code = generate_code(RFC_SECRET, rfc_config(), 59).unwrap();
        assert!(verify_code(RFC_SECRET, &code, rfc_config(), 59).unwrap());
        // T=111 is a different 30-second step.
        assert!(!verify_code(RFC_SECRET, &code, rfc_config(), 111).unwrap());
        assert_eq!(
            verify_code_step(RFC_SECRET, &code, rfc_config(), 59).unwrap(),
            Some(1)
        );
    }

    #[test]
    fn skew_accepts_neighbouring_steps() {
        let code = generate_code(RFC_SECRET, rfc_config(), 59).unwrap();

        let skewed = TotpConfig {
            skew: 1,
            ..rfc_config()
        };
        // T=89 is the next step: accepted with 1-step skew.
        assert!(verify_code(RFC_SECRET, &code, skewed, 89).unwrap());
        // T=119 is two steps away: still rejected with skew 1.
        assert!(!verify_code(RFC_SECRET, &code, skewed, 119).unwrap());
    }

    #[test]
    fn codes_are_zero_padded_to_the_configured_digits() {
        for time in [0_i64, 59, 1_111_111_111] {
            let code = generate_code(RFC_SECRET, rfc_config(), time).unwrap();
            assert_eq!(code.len(), 8, "code {code} at {time}");
        }
    }

    #[test]
    fn generated_secret_is_valid_base32_and_long_enough() {
        let secret = generate_secret();
        assert!(secret.len() >= 26, "unexpected secret: {secret}");
        assert!(
            secret
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        );
        // Must be usable by the builder (>= 128 bits and valid base32).
        assert!(generate_code(&secret, TotpConfig::default(), 59).is_ok());
    }

    #[test]
    fn provisioning_uri_contains_expected_parameters() {
        let uri = provisioning_uri(
            RFC_SECRET,
            "Ferrobase",
            "user@example.com",
            TotpConfig::default(),
        )
        .unwrap();
        assert!(uri.starts_with("otpauth://totp/"));
        assert!(uri.contains("secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"));
        assert!(uri.contains("issuer=Ferrobase"));
        assert!(uri.contains("user%40example.com"));

        let non_default = provisioning_uri(
            RFC_SECRET,
            "Ferrobase",
            "user@example.com",
            TotpConfig {
                digits: 8,
                algorithm: TotpAlgorithm::Sha256,
                ..TotpConfig::default()
            },
        )
        .unwrap();
        assert!(non_default.contains("digits=8"));
        assert!(non_default.contains("algorithm=SHA256"));
    }

    #[test]
    fn invalid_secret_and_config_are_typed_errors() {
        assert_eq!(
            generate_code("not base32 !!!", TotpConfig::default(), 59),
            Err(AuthError::InvalidTotpSecret)
        );
        // 24 bits is below the RFC minimum of 128 bits.
        assert_eq!(
            generate_code("MZXW6===", TotpConfig::default(), 59),
            Err(AuthError::InvalidTotpSecret)
        );
        let digits = TotpConfig {
            digits: 5,
            ..TotpConfig::default()
        };
        assert_eq!(
            generate_code(RFC_SECRET, digits, 59),
            Err(AuthError::InvalidTotpSecret)
        );
    }

    #[test]
    fn provisioning_uri_requires_account_and_clean_issuer() {
        assert_eq!(
            provisioning_uri(RFC_SECRET, "Iss", "", TotpConfig::default()),
            Err(AuthError::InvalidTotpUri)
        );
        assert_eq!(
            provisioning_uri(RFC_SECRET, "Bad:Issuer", "user", TotpConfig::default()),
            Err(AuthError::InvalidTotpUri)
        );
    }

    #[test]
    fn algorithm_and_digits_variants_work() {
        let config = TotpConfig {
            digits: 6,
            algorithm: TotpAlgorithm::Sha256,
            skew: 0,
            step: 30,
        };
        let code = generate_code(RFC_SECRET, config, 59).unwrap();
        assert_eq!(code.len(), 6);
        assert!(verify_code(RFC_SECRET, &code, config, 59).unwrap());
        assert_eq!(TotpAlgorithm::Sha256.as_uri_name(), "SHA256");
    }
}
