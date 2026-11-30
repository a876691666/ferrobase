//! bcrypt password hashing compatible with Go's `golang.org/x/crypto/bcrypt`.
//!
//! PocketBase stores passwords as bcrypt hashes with Go's defaults
//! (`core/field_password.go`):
//!
//! * cost **10** (`bcrypt.DefaultCost`);
//! * version prefix **`$2a$`** — Go's bcrypt emits `$2a$`, while the Rust
//!   `bcrypt` crate defaults to `$2b$`. Both verify each other, but generating
//!   `$2a$` keeps hashes byte-compatible with PocketBase and with tooling that
//!   only accepts `$2a$`;
//! * passwords longer than **72 bytes** are rejected (`ErrPasswordTooLong`);
//! * cost < 4 falls back to 10, cost > 31 is an error;
//! * the collection field validates a plain-text length of at most **71 runes**
//!   by default.
//!
//! Hashes are verified in constant time by `bcrypt` (via `subtle`).

use bcrypt::{DEFAULT_COST as RUST_BCRYPT_DEFAULT_COST, HashParts, Version, hash_with_result};

use crate::error::{AuthError, Result};

/// Go `bcrypt.DefaultCost`, used by PocketBase when a field cost is not set.
pub const DEFAULT_COST: u32 = 10;
/// Go `bcrypt.MinCost`.
pub const MIN_COST: u32 = 4;
/// Go `bcrypt.MaxCost`.
pub const MAX_COST: u32 = 31;
/// Maximum plain-text length in bytes accepted by bcrypt (Go `ErrPasswordTooLong`).
pub const MAX_PASSWORD_BYTES: usize = 72;
/// PocketBase default maximum plain-text password length in runes.
pub const DEFAULT_MAX_PASSWORD_LENGTH: usize = 71;

/// Hashes a password with the PocketBase default cost (10) and `$2a$` prefix.
///
/// # Errors
///
/// Returns [`AuthError::PasswordTooLong`] when the password exceeds 72 bytes and
/// [`AuthError::InvalidPasswordHash`] if bcrypt rejects the input.
pub fn hash_password(plain: &str) -> Result<String> {
    hash_password_with_cost(plain, DEFAULT_COST)
}

/// Hashes a password with an explicit Go-compatible cost.
///
/// Following Go's `GenerateFromPassword`, a cost below [`MIN_COST`] falls back
/// to [`DEFAULT_COST`] instead of failing.
///
/// # Errors
///
/// * [`AuthError::PasswordTooLong`] — more than 72 bytes.
/// * [`AuthError::InvalidCost`] — cost above [`MAX_COST`].
/// * [`AuthError::InvalidPasswordHash`] — bcrypt rejected the input.
pub fn hash_password_with_cost(plain: &str, cost: u32) -> Result<String> {
    if plain.len() > MAX_PASSWORD_BYTES {
        return Err(AuthError::PasswordTooLong);
    }
    if cost > MAX_COST {
        return Err(AuthError::InvalidCost(cost));
    }
    // Go: `if cost < MinCost { cost = DefaultCost }`.
    let cost = if cost < MIN_COST { DEFAULT_COST } else { cost };

    let parts: HashParts =
        hash_with_result(plain.as_bytes(), cost).map_err(|_| AuthError::InvalidPasswordHash)?;
    Ok(parts.format_for_version(Version::TwoA))
}

/// Verifies a plain password against a bcrypt hash, returning `false` on any
/// mismatch or malformed hash (PocketBase's `ValidatePassword` semantics).
#[must_use]
pub fn verify_password(plain: &str, hash: &str) -> bool {
    try_verify_password(plain, hash).unwrap_or(false)
}

/// Verifies a plain password against a bcrypt hash.
///
/// # Errors
///
/// Returns [`AuthError::InvalidPasswordHash`] when `hash` is not a valid bcrypt
/// hash. A valid hash with a wrong password returns `Ok(false)`.
pub fn try_verify_password(plain: &str, hash: &str) -> Result<bool> {
    match bcrypt::verify(plain.as_bytes(), hash) {
        Ok(ok) => Ok(ok),
        Err(_) => Err(AuthError::InvalidPasswordHash),
    }
}

/// Returns `true` when `value` looks like a bcrypt hash (`$2` prefix), matching
/// PocketBase's `strings.HasPrefix(v, "$2")` check when loading raw values.
#[must_use]
pub fn is_bcrypt_hash(value: &str) -> bool {
    value.starts_with("$2")
}

/// Extracts the cost from a bcrypt hash.
///
/// Returns `None` for malformed hashes.
#[must_use]
pub fn hash_cost(hash: &str) -> Option<u32> {
    // Format: $2a$10$<53 chars>. The cost is the 3rd '$'-separated field.
    let mut parts = hash.split('$');
    let prefix = parts.next()?;
    if !prefix.is_empty() {
        return None;
    }
    let version = parts.next()?;
    if !matches!(version, "2a" | "2b" | "2x" | "2y") {
        return None;
    }
    let cost = parts.next()?;
    if cost.len() != 2 || parts.next().is_none() {
        return None;
    }
    cost.parse::<u32>()
        .ok()
        .filter(|c| (MIN_COST..=MAX_COST).contains(c))
}

/// Returns `true` when `hash` was generated with a cost different from
/// `target_cost`, or when it is not a bcrypt hash at all.
#[must_use]
pub fn needs_rehash(hash: &str, target_cost: u32) -> bool {
    hash_cost(hash) != Some(target_cost)
}

/// Validates the plain-text password length constraints of a password field.
///
/// PocketBase counts characters (`[]rune`) and defaults `max` to 71; bcrypt's
/// 72-byte limit is enforced separately when hashing.
///
/// # Errors
///
/// Returns [`AuthError::InvalidPassword`] with a stable message suitable for an
/// API `400` response.
pub fn validate_password_length(plain: &str, min: usize, max: usize) -> Result<()> {
    let max = if max == 0 {
        DEFAULT_MAX_PASSWORD_LENGTH
    } else {
        max
    };
    let length = plain.chars().count();

    if length < min {
        return Err(AuthError::InvalidPassword(format!(
            "Must be at least {min} character(s)"
        )));
    }
    if length > max {
        return Err(AuthError::InvalidPassword(format!(
            "Must be less than {max} character(s)"
        )));
    }
    Ok(())
}

/// The Rust crate's default cost, exposed for tests/diagnostics.
///
/// PocketBase uses [`DEFAULT_COST`] instead; this constant documents the
/// difference (`$2b$`/12) that [`hash_password`] deliberately does not inherit.
#[must_use]
pub const fn rust_bcrypt_default_cost() -> u32 {
    RUST_BCRYPT_DEFAULT_COST
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hash generated by Go's `bcrypt.GenerateFromPassword` with the default
    /// cost 10 for the password `correct horse battery staple`.
    const GO_HASH: &str = "$2a$10$Euv0vJYAV64N1TL34MaibObVvWOpic9w3TVi2CkD6MbFGLPtnbxl2";

    /// Hash embedded in PocketBase's own `core/field_password.go` docs for the
    /// password `123456`.
    const PB_DOC_HASH: &str = "$2a$10$.5Elh8fgxypNUWhpUUr/xOa2sZm0VIaE0qWuGGl9otUfobb46T1Pq";

    #[test]
    fn generated_hash_uses_go_prefix_and_cost() {
        let hash = hash_password("123456").unwrap();
        assert!(
            hash.starts_with("$2a$10$"),
            "unexpected hash prefix: {hash}"
        );
        assert_eq!(hash.len(), 60);
        assert_eq!(hash_cost(&hash), Some(10));
    }

    #[test]
    fn generated_hash_verifies() {
        let hash = hash_password("s3cret-password").unwrap();
        assert!(verify_password("s3cret-password", &hash));
        assert!(!verify_password("wrong-password", &hash));
    }

    #[test]
    fn verifies_go_generated_hash() {
        assert!(verify_password("correct horse battery staple", GO_HASH));
        assert!(!verify_password("correct horse battery stapl", GO_HASH));
    }

    #[test]
    fn verifies_pocketbase_documented_hash() {
        assert!(verify_password("123456", PB_DOC_HASH));
        assert!(!verify_password("1234567", PB_DOC_HASH));
    }

    #[test]
    fn wrong_password_returns_false_not_error() {
        assert_eq!(try_verify_password("nope", PB_DOC_HASH), Ok(false));
        assert!(!verify_password("nope", PB_DOC_HASH));
    }

    #[test]
    fn malformed_hash_is_a_typed_error() {
        assert_eq!(
            try_verify_password("123456", "not-a-hash"),
            Err(AuthError::InvalidPasswordHash)
        );
        assert!(!verify_password("123456", "not-a-hash"));
        assert!(!is_bcrypt_hash("not-a-hash"));
        assert!(is_bcrypt_hash(PB_DOC_HASH));
        assert_eq!(hash_cost("not-a-hash"), None);
    }

    #[test]
    fn cost_bounds_follow_go() {
        // Below MinCost falls back to DefaultCost.
        let low = hash_password_with_cost("pw", 1).unwrap();
        assert_eq!(hash_cost(&low), Some(DEFAULT_COST));

        // The minimum accepted value is honoured (cost 31 is not hashed in
        // tests: it would take hours, but parsing accepts it).
        let min = hash_password_with_cost("pw", MIN_COST).unwrap();
        assert_eq!(hash_cost(&min), Some(MIN_COST));
        assert_eq!(
            hash_cost("$2a$31$abcdefghijklmnopqrstuv"),
            Some(MAX_COST),
            "cost parser must accept the maximum Go cost"
        );

        assert_eq!(
            hash_password_with_cost("pw", MAX_COST + 1),
            Err(AuthError::InvalidCost(MAX_COST + 1))
        );
    }

    #[test]
    fn rejects_passwords_over_72_bytes() {
        let password = "a".repeat(73);
        assert_eq!(hash_password(&password), Err(AuthError::PasswordTooLong));
        // 72 bytes is the inclusive bcrypt limit.
        assert!(hash_password(&"a".repeat(72)).is_ok());
    }

    #[test]
    fn multibyte_passwords_are_limited_by_bytes_when_hashing() {
        // 24 * 3 bytes = 72 bytes: accepted. 25 * 3 = 75 bytes: rejected.
        assert!(hash_password(&"€".repeat(24)).is_ok());
        assert_eq!(
            hash_password(&"€".repeat(25)),
            Err(AuthError::PasswordTooLong)
        );
    }

    #[test]
    fn password_length_validation_matches_pocketbase_defaults() {
        assert!(validate_password_length("abc", 1, 0).is_ok());
        assert_eq!(
            validate_password_length("", 1, 0),
            Err(AuthError::InvalidPassword(
                "Must be at least 1 character(s)".into()
            ))
        );
        assert!(validate_password_length(&"é".repeat(71), 1, 0).is_ok());
        assert!(validate_password_length(&"é".repeat(72), 1, 0).is_err());
    }

    #[test]
    fn needs_rehash_detects_cost_changes() {
        assert!(!needs_rehash(PB_DOC_HASH, 10));
        assert!(needs_rehash(PB_DOC_HASH, 12));
        assert!(needs_rehash("garbage", 10));
    }

    #[test]
    fn rust_crate_default_differs_from_go() {
        // Documents why we force the cost: 12/`$2b$` is the Rust default.
        assert_eq!(rust_bcrypt_default_cost(), 12);
        assert_eq!(DEFAULT_COST, 10);
    }
}
