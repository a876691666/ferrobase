//! AES-GCM helpers matching PocketBase's `tools/security/encrypt.go`.
//!
//! Go's [`security.Encrypt`] passes the raw `[]byte(key)` to
//! `crypto/aes.NewCipher`, so AES-128 (16-byte), AES-192 (24-byte) and AES-256
//! (32-byte) keys are all valid. The GCM wire format is identical for every
//! key size: a 12-byte nonce, the ciphertext (ending with the 16-byte auth tag)
//! and standard, padded base64:
//!
//! ```text
//! result = base64.StdEncoding.EncodeToString(nonce || gcm.Seal(nil, nonce, data))
//! ```
//!
//! [`security.Encrypt`]: https://github.com/pocketbase/pocketbase/blob/master/tools/security/encrypt.go
//!
//! PocketBase's documentation advertises a 32-character AES-256 key, but its
//! implementation (and therefore existing deployments) also accepts 16 and 24
//! characters. Ferrobase accepts the same three sizes so settings written by
//! Go with any valid AES key remain readable, and vice versa.

use aes_gcm::aead::consts::U12;
use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
use aes_gcm::aes::Aes192;
use aes_gcm::{Aes128Gcm, Aes256Gcm, AesGcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::error::{Error, Result};

/// AES-GCM with a 192-bit key and 96-bit nonce.
///
/// `aes-gcm` 0.10 exposes aliases only for AES-128 and AES-256, but
/// `crypto/aes` (and therefore PocketBase) also accepts 192-bit keys.
type Aes192Gcm = AesGcm<Aes192, U12>;

/// 96-bit GCM nonce shared by every AES key size.
type GcmNonce = Nonce<U12>;

/// AES-128 key length in bytes.
pub const KEY_SIZE_128: usize = 16;

/// AES-192 key length in bytes.
pub const KEY_SIZE_192: usize = 24;

/// AES-256 key length in bytes (PocketBase's documented default).
pub const KEY_SIZE: usize = 32;

/// Every key length accepted by Go's `aes.NewCipher` (and therefore by
/// PocketBase's `security.Encrypt`/`security.Decrypt`).
pub const KEY_SIZES: [usize; 3] = [KEY_SIZE_128, KEY_SIZE_192, KEY_SIZE];

/// GCM nonce length in bytes.
pub const NONCE_SIZE: usize = 12;

/// GCM authentication tag length in bytes.
pub const TAG_SIZE: usize = 16;

/// A keyed AES-GCM cipher, selected by the key length like `aes.NewCipher`.
enum Cipher {
    Aes128(Aes128Gcm),
    Aes192(Aes192Gcm),
    Aes256(Aes256Gcm),
}

impl Cipher {
    fn new(key: &[u8]) -> Result<Self> {
        match key.len() {
            KEY_SIZE_128 => Aes128Gcm::new_from_slice(key)
                .map(Self::Aes128)
                .map_err(|_| invalid_key()),
            KEY_SIZE_192 => Aes192Gcm::new_from_slice(key)
                .map(Self::Aes192)
                .map_err(|_| invalid_key()),
            KEY_SIZE => Aes256Gcm::new_from_slice(key)
                .map(Self::Aes256)
                .map_err(|_| invalid_key()),
            // Go returns the `crypto/aes` error verbatim; keep its wording so
            // an operator comparing CLIs sees the same diagnostic.
            len => Err(Error::SettingsCrypto(format!(
                "crypto/aes: invalid key size {len}"
            ))),
        }
    }

    fn encrypt(&self, nonce: &GcmNonce, plaintext: &[u8]) -> Result<Vec<u8>> {
        let result = match self {
            Self::Aes128(cipher) => cipher.encrypt(nonce, plaintext),
            Self::Aes192(cipher) => cipher.encrypt(nonce, plaintext),
            Self::Aes256(cipher) => cipher.encrypt(nonce, plaintext),
        };
        result.map_err(|_| {
            Error::SettingsCrypto("failed to encrypt settings with AES-GCM".to_owned())
        })
    }

    fn decrypt(&self, nonce: &GcmNonce, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let result = match self {
            Self::Aes128(cipher) => cipher.decrypt(nonce, ciphertext),
            Self::Aes192(cipher) => cipher.decrypt(nonce, ciphertext),
            Self::Aes256(cipher) => cipher.decrypt(nonce, ciphertext),
        };
        result.map_err(|_| {
            Error::SettingsCrypto(
                "failed to decrypt settings: wrong encryption key or corrupted data".to_owned(),
            )
        })
    }
}

fn invalid_key() -> Error {
    Error::SettingsCrypto("invalid settings encryption key".to_owned())
}

/// Encrypts `plaintext` into Go's `base64(nonce || ciphertext || tag)` format.
pub fn encrypt(plaintext: &[u8], key: &str) -> Result<String> {
    let cipher = Cipher::new(key.as_bytes())?;
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ciphertext = cipher.encrypt(&nonce, plaintext)?;

    let mut encoded = Vec::with_capacity(NONCE_SIZE + ciphertext.len());
    encoded.extend_from_slice(&nonce);
    encoded.extend_from_slice(&ciphertext);
    Ok(STANDARD.encode(encoded))
}

/// Decrypts a value produced by [`encrypt`] or Go's `security.Encrypt`.
pub fn decrypt(encoded: &str, key: &str) -> Result<Vec<u8>> {
    let cipher = Cipher::new(key.as_bytes())?;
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
    cipher.decrypt(GcmNonce::from_slice(nonce), ciphertext)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ciphertext produced by Go's `security.Encrypt([]byte("123"), key)` with
    /// key `abcdabcdabcdabcdabcdabcdabcdabcd`; this vector is asserted in
    /// PocketBase's own `tools/security/encrypt_test.go`.
    const GO_VECTOR: &str = "8kcEqilvv+YKYcfnSr0aSC54gmnQCsB02SaB8ATlnA==";
    const GO_KEY: &str = "abcdabcdabcdabcdabcdabcdabcdabcd";

    /// Vectors produced by a Go program using `crypto/aes` + `cipher.NewGCM`
    /// exactly like `security.Encrypt` (Go 1.x, PocketBase v0.42.3 target):
    /// `security.Encrypt([]byte("123"), key)`.
    const GO_VECTOR_128: &str = "j15iCbLjRISoyU/CAaHASbSLgpGzIDSPcrI20Lbblw==";
    const GO_KEY_128: &str = "0123456789abcdef";
    const GO_VECTOR_192: &str = "ghE5qlspMYTtU+wKq+8v6/Q/wpfmdNIGtGPIaRZGSw==";
    const GO_KEY_192: &str = "0123456789abcdef01234567";

    /// Go-encrypted settings JSON (`{"meta":{"appName":"GoEncryptedSettings"}}`)
    /// for 16- and 24-byte keys. These are what an existing PocketBase
    /// deployment with an AES-128/AES-192 key actually has in `_params`.
    const GO_SETTINGS_128: &str = "OnwgH4TdM9VsnLHmsq2C9o76+nMNocEtBfMlUP9w3f/Y5sMpL+xISPRFVsKLZwwhGIrZClDtTMvKsHrf3vye++chIL9h+w==";
    const GO_SETTINGS_192: &str = "hI/3g+f9Q8A0rUFh6/5glCp4A3jEJs2B6/K19e/+dh7UVRWnfe4aJ2G7a3U3gdHMN7s4swsATCiX06mrr7uFxVpbIi3BuQ==";

    #[test]
    fn decrypts_go_encrypt_vector() {
        let plaintext = decrypt(GO_VECTOR, GO_KEY).expect("Go ciphertext");
        assert_eq!(plaintext, b"123");
    }

    #[test]
    fn decrypts_go_vectors_for_every_aes_key_size() {
        assert_eq!(decrypt(GO_VECTOR_128, GO_KEY_128).unwrap(), b"123");
        assert_eq!(decrypt(GO_VECTOR_192, GO_KEY_192).unwrap(), b"123");

        let settings_128 = decrypt(GO_SETTINGS_128, GO_KEY_128).unwrap();
        assert_eq!(
            settings_128,
            br#"{"meta":{"appName":"GoEncryptedSettings"}}"#
        );
        let settings_192 = decrypt(GO_SETTINGS_192, GO_KEY_192).unwrap();
        assert_eq!(
            settings_192,
            br#"{"meta":{"appName":"GoEncryptedSettings"}}"#
        );
    }

    #[test]
    fn all_go_key_sizes_roundtrip() {
        for key in [GO_KEY_128, GO_KEY_192, GO_KEY] {
            let ciphertext = encrypt(b"settings", key).unwrap();
            assert_eq!(decrypt(&ciphertext, key).unwrap(), b"settings");
        }

        // A ciphertext produced with one key size must not decrypt with a key
        // of a different size (GCM authentication fails).
        assert!(decrypt(GO_VECTOR_128, GO_KEY_192).is_err());
        assert!(decrypt(GO_VECTOR_192, GO_KEY).is_err());
        assert!(decrypt(GO_VECTOR, GO_KEY_128).is_err());
    }

    #[test]
    fn encrypts_go_compatible_layout() {
        for key in [GO_KEY_128, GO_KEY_192, GO_KEY] {
            let ciphertext = encrypt(b"123", key).unwrap();
            let raw = STANDARD.decode(&ciphertext).unwrap();
            assert_eq!(raw.len(), NONCE_SIZE + 3 + TAG_SIZE);

            // A value encrypted here must be readable by decrypt (same
            // primitive Go uses) and keep the nonce as the first 12 bytes.
            assert_eq!(decrypt(&ciphertext, key).unwrap(), b"123");
            assert_ne!(&raw[..NONCE_SIZE], [0u8; NONCE_SIZE]);
        }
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
        // Only 16, 24 and 32 bytes are valid AES key sizes, matching Go's
        // `aes.NewCipher` error text.
        for key in [
            "short",
            "0123456789abcde",
            "0123456789abcdef0",
            "0123456789abcdef0123456",
        ] {
            let err = encrypt(b"x", key).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("crypto/aes: invalid key size {}", key.len())),
                "{err}"
            );
            assert!(decrypt(GO_VECTOR, key).is_err());
        }
    }

    #[test]
    fn rejects_short_ciphertext() {
        let short = STANDARD.encode([0u8; NONCE_SIZE + TAG_SIZE - 1]);
        let err = decrypt(&short, GO_KEY).unwrap_err();
        assert!(err.to_string().contains("too short"));
    }
}
