//! AES-256-GCM helpers matching PocketBase's `tools/security/encrypt.go`.
//!
//! Go's [`security.Encrypt`] generates a 12-byte nonce, appends the GCM
//! ciphertext (which already ends with the 16-byte auth tag) and encodes
//! `nonce || ciphertext || tag` with standard, padded base64:
//!
//! ```text
//! result = base64.StdEncoding.EncodeToString(nonce || gcm.Seal(nil, nonce, data))
//! ```
//!
//! [`security.Encrypt`]: https://github.com/pocketbase/pocketbase/blob/master/tools/security/encrypt.go
//!
//! PocketBase documents the `--encryptionEnv` value as a 32-character AES-256
//! key, which is what [`encrypt`] and [`decrypt`] enforce.

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::error::{Error, Result};

/// AES-256 key length in bytes (and characters, since PocketBase uses ASCII).
pub const KEY_SIZE: usize = 32;

/// GCM nonce length in bytes.
pub const NONCE_SIZE: usize = 12;

/// GCM authentication tag length in bytes.
pub const TAG_SIZE: usize = 16;

fn cipher(key: &str) -> Result<Aes256Gcm> {
    let key = key.as_bytes();
    if key.len() != KEY_SIZE {
        return Err(Error::SettingsCrypto(format!(
            "invalid encryption key length: expected {KEY_SIZE} characters, got {}",
            key.len()
        )));
    }

    Aes256Gcm::new_from_slice(key)
        .map_err(|_| Error::SettingsCrypto("invalid settings encryption key".to_owned()))
}

/// Encrypts `plaintext` into Go's `base64(nonce || ciphertext || tag)` format.
pub fn encrypt(plaintext: &[u8], key: &str) -> Result<String> {
    let cipher = cipher(key)?;
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ciphertext = cipher.encrypt(&nonce, plaintext).map_err(|_| {
        Error::SettingsCrypto("failed to encrypt settings with AES-256-GCM".to_owned())
    })?;

    let mut encoded = Vec::with_capacity(NONCE_SIZE + ciphertext.len());
    encoded.extend_from_slice(&nonce);
    encoded.extend_from_slice(&ciphertext);
    Ok(STANDARD.encode(encoded))
}

/// Decrypts a value produced by [`encrypt`] or Go's `security.Encrypt`.
pub fn decrypt(encoded: &str, key: &str) -> Result<Vec<u8>> {
    let cipher = cipher(key)?;
    let raw = STANDARD
        .decode(encoded)
        .map_err(|err| Error::SettingsCrypto(format!("invalid base64 ciphertext: {err}")))?;

    if raw.len() < NONCE_SIZE + TAG_SIZE {
        return Err(Error::SettingsCrypto(format!(
            "ciphertext is too short: expected at least {} bytes, got {}",
            NONCE_SIZE + TAG_SIZE,
            raw.len()
        )));
    }

    let (nonce, ciphertext) = raw.split_at(NONCE_SIZE);
    cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| {
            Error::SettingsCrypto(
                "failed to decrypt settings: wrong encryption key or corrupted data".to_owned(),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ciphertext produced by Go's `security.Encrypt([]byte("123"), key)` with
    /// key `abcdabcdabcdabcdabcdabcdabcdabcd`; this vector is asserted in
    /// PocketBase's own `tools/security/encrypt_test.go`.
    const GO_VECTOR: &str = "8kcEqilvv+YKYcfnSr0aSC54gmnQCsB02SaB8ATlnA==";
    const GO_KEY: &str = "abcdabcdabcdabcdabcdabcdabcdabcd";

    #[test]
    fn decrypts_go_encrypt_vector() {
        let plaintext = decrypt(GO_VECTOR, GO_KEY).expect("Go ciphertext");
        assert_eq!(plaintext, b"123");
    }

    #[test]
    fn encrypts_go_compatible_layout() {
        let ciphertext = encrypt(b"123", GO_KEY).unwrap();
        let raw = STANDARD.decode(&ciphertext).unwrap();
        assert_eq!(raw.len(), NONCE_SIZE + 3 + TAG_SIZE);

        // A value encrypted here must be readable by decrypt (same primitive
        // Go uses) and keep the nonce as the first 12 bytes.
        assert_eq!(decrypt(&ciphertext, GO_KEY).unwrap(), b"123");
        assert_ne!(&raw[..NONCE_SIZE], [0u8; NONCE_SIZE]);
    }

    #[test]
    fn empty_plaintext_roundtrips() {
        let ciphertext = encrypt(b"", GO_KEY).unwrap();
        assert_eq!(decrypt(&ciphertext, GO_KEY).unwrap(), b"");
    }

    #[test]
    fn wrong_key_is_rejected() {
        let ciphertext = encrypt(b"settings", GO_KEY).unwrap();
        let err = decrypt(&ciphertext, "abcdabcdabcdabcdabcdabcdabcdabce").unwrap_err();
        assert!(err.to_string().contains("wrong encryption key"));
    }

    #[test]
    fn tampered_ciphertext_is_rejected() {
        let ciphertext = encrypt(b"settings json", GO_KEY).unwrap();
        let mut raw = STANDARD.decode(&ciphertext).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        let tampered = STANDARD.encode(raw);
        assert!(decrypt(&tampered, GO_KEY).is_err());
    }

    #[test]
    fn rejects_invalid_base64() {
        let err = decrypt("not base64!", GO_KEY).unwrap_err();
        assert!(err.to_string().contains("invalid base64"));
    }

    #[test]
    fn rejects_invalid_key_length() {
        let err = encrypt(b"x", "short").unwrap_err();
        assert!(err.to_string().contains("expected 32 characters"));
        assert!(decrypt(GO_VECTOR, "short").is_err());
    }

    #[test]
    fn rejects_short_ciphertext() {
        let short = STANDARD.encode([0u8; NONCE_SIZE + TAG_SIZE - 1]);
        let err = decrypt(&short, GO_KEY).unwrap_err();
        assert!(err.to_string().contains("too short"));
    }
}
