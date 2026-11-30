//! Cryptographically secure random strings, mirroring `tools/security/random.go`.
//!
//! PocketBase's default alphabet is `[A-Za-z0-9]` and values are drawn uniformly
//! with `crypto/rand`. The same distribution is reproduced here with `rand`'s
//! OS-seeded thread RNG (which is a CSPRNG).

use rand::RngExt;

use crate::error::{AuthError, Result};

/// Default `[A-Za-z0-9]` alphabet used by PocketBase's `RandomString`.
pub const RANDOM_ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Length of the PKCE verifier PocketBase generates (Go `RandomString(43)`).
pub const PKCE_VERIFIER_LENGTH: usize = 43;
/// Length of the OAuth2 `state` PocketBase generates (Go `RandomString(30)`).
pub const OAUTH2_STATE_LENGTH: usize = 30;
/// Length of the random password PocketBase assigns to auto-created users.
pub const RANDOM_PASSWORD_LENGTH: usize = 30;

/// Generates a cryptographically random `[A-Za-z0-9]` string
/// (Go `security.RandomString`).
#[must_use]
pub fn random_string(length: usize) -> String {
    // The default alphabet is ASCII, so drawing from it cannot fail.
    random_string_with_alphabet(length, RANDOM_ALPHABET).unwrap_or_default()
}

/// Generates a cryptographically random string over `alphabet`
/// (Go `security.RandomStringWithAlphabet`).
///
/// # Errors
///
/// Returns [`AuthError::Random`] when `alphabet` is empty.
pub fn random_string_with_alphabet(length: usize, alphabet: &str) -> Result<String> {
    let chars: Vec<char> = alphabet.chars().collect();
    if chars.is_empty() {
        return Err(AuthError::Random);
    }

    let mut rng = rand::rng();
    let mut out = String::with_capacity(length * 4);
    for _ in 0..length {
        let index = rng.random_range(0..chars.len());
        // `index` is always in bounds; `unwrap_or` keeps the function panic-free.
        if let Some(ch) = chars.get(index) {
            out.push(*ch);
        }
    }
    Ok(out)
}

/// Generates a random decimal string of `length` digits (`0-9`).
///
/// PocketBase uses the alphabet `1234567890` for OTP codes; the character order
/// does not affect the uniform distribution, so this helper is equivalent.
#[must_use]
pub fn random_digits(length: usize) -> String {
    random_string_with_alphabet(length, "1234567890").unwrap_or_default()
}

/// Generates a random OAuth2 `state` value (30 alphanumeric characters).
#[must_use]
pub fn random_state() -> String {
    random_string(OAUTH2_STATE_LENGTH)
}

/// Generates a random PKCE `code_verifier` (43 alphanumeric characters).
#[must_use]
pub fn random_pkce_verifier() -> String {
    random_string(PKCE_VERIFIER_LENGTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_string_is_alphanumeric_with_requested_length() {
        let value = random_string(50);
        assert_eq!(value.len(), 50);
        assert!(value.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn random_values_are_not_constant() {
        assert_ne!(random_string(30), random_string(30));
    }

    #[test]
    fn empty_alphabet_is_an_error() {
        assert_eq!(random_string_with_alphabet(5, ""), Err(AuthError::Random));
    }

    #[test]
    fn digits_only_contains_decimal_characters() {
        let code = random_digits(8);
        assert_eq!(code.len(), 8);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
    }
}
