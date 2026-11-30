//! Small cryptographic helpers mirroring `pocketbase/tools/security`.
//!
//! Only the pieces used by authentication are implemented. Everything here is
//! deterministic (except where noted) and side-effect free.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// SHA-256 digest of `text` as a lowercase hex string
/// (Go `security.SHA256`).
#[must_use]
pub fn sha256_hex(text: &str) -> String {
    hex_lower(&Sha256::digest(text.as_bytes()))
}

/// HMAC-SHA256 of `text` with `secret`, lowercase hex encoded
/// (Go `security.HS256`).
///
/// This is *not* used by record tokens; it exists because PocketBase exposes it
/// from `tools/security` and integrations use it for webhook signatures.
#[must_use]
pub fn hs256_hex(text: &str, secret: &str) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        // HMAC accepts keys of any length, so this branch is unreachable.
        return String::new();
    };
    mac.update(text.as_bytes());
    hex_lower(&mac.finalize().into_bytes())
}

/// PKCE S256 challenge: `base64url(sha256(verifier))` without padding
/// (Go `security.S256Challenge`, RFC 7636 section 4.2).
#[must_use]
pub fn s256_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Compares two byte strings without leaking their contents through timing
/// (Go `security.Equal`).
///
/// Lengths are compared first, which is inherent to the constant-time contract
/// of `subtle`: inputs of different lengths always return `false`.
#[must_use]
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.ct_eq(right).into()
}

/// Compares two strings without leaking their contents through timing.
#[must_use]
pub fn constant_time_eq_str(left: &str, right: &str) -> bool {
    constant_time_eq(left.as_bytes(), right.as_bytes())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hs256_matches_rfc4231_vector() {
        // RFC 4231 test case 2.
        assert_eq!(
            hs256_hex("what do ya want for nothing?", "Jefe"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        // RFC 7636 appendix B.
        assert_eq!(
            s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn constant_time_eq_behaves_like_eq() {
        assert!(constant_time_eq_str("abc", "abc"));
        assert!(!constant_time_eq_str("abc", "abd"));
        assert!(!constant_time_eq_str("abc", "abcd"));
        assert!(constant_time_eq(b"", b""));
    }
}
