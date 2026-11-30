//! File access token abstraction.
//!
//! PocketBase protects files of fields marked `protected` with a short-lived
//! JWT whose claims are `{type: "file", id: <recordId>, collectionId: ...}`
//! and whose signing key is `record.TokenKey() + collection.FileToken.Secret`
//! (default lifetime: 180 seconds, see
//! `core/collection_model_auth_options.go`).
//!
//! The JWT implementation (claims, HS256 signing, key derivation) belongs to
//! the auth crate; this crate only defines the boundary the files/API layer
//! needs:
//!
//! - [`FileTokenSigner`] for `POST /api/files/token`;
//! - [`FileTokenVerifier`] for `GET /api/files/{collection}/{record}/{file}`
//!   with `?token=...`;
//! - [`FileTokenSubject`] as the verification result (a record id plus a
//!   collection id — *not* a JWT claims struct).
//!
//! [`TestFileTokenSigner`] is a small HMAC-SHA256 implementation used by tests
//! and as a reference for the trait contract. It is deliberately not a JWT and
//! must not be used for real authentication.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

/// Default lifetime of a PocketBase file token (3 minutes).
pub const DEFAULT_FILE_TOKEN_DURATION_SECS: u64 = 180;

/// Token type marker used by PocketBase for file access tokens.
pub const FILE_TOKEN_TYPE: &str = "file";

/// Errors produced by file token signers/verifiers.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TokenError {
    /// The token is malformed, has an invalid signature or the wrong type.
    #[error("invalid file token")]
    Invalid,
    /// The token signature is valid but it has expired.
    #[error("expired file token")]
    Expired,
    /// The configured signer does not support this operation.
    #[error("file token operation is not supported by this signer")]
    Unsupported,
}

/// The identity a verified file token grants access to.
///
/// This intentionally contains only the data the storage layer needs; JWT
/// claims (`exp`, `iat`, `type`, ...) stay in the auth crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTokenSubject {
    /// Record the token was issued for.
    pub record_id: String,
    /// Collection the record belongs to.
    pub collection_id: String,
    /// Expiry time when the verifier exposes it.
    pub expires_at: Option<SystemTime>,
}

/// Signs short-lived file access tokens.
///
/// Implemented by the auth crate on top of its JWT machinery; the files crate
/// never constructs JWT claims itself.
pub trait FileTokenSigner: Send + Sync {
    /// Signs a file token for `record_id`/`collection_id` using the signer's
    /// configured lifetime.
    fn sign_file_token(&self, record_id: &str, collection_id: &str) -> Result<String, TokenError>;

    /// Signs a file token with an explicit lifetime.
    ///
    /// The default implementation reports [`TokenError::Unsupported`].
    fn sign_file_token_with_ttl(
        &self,
        _record_id: &str,
        _collection_id: &str,
        _ttl: Duration,
    ) -> Result<String, TokenError> {
        Err(TokenError::Unsupported)
    }
}

/// Verifies file access tokens and returns the granted subject.
pub trait FileTokenVerifier: Send + Sync {
    /// Verifies `token`, returning the subject it was issued for.
    ///
    /// Implementations must reject tokens of a different type, expired tokens
    /// and tokens with an invalid signature.
    fn verify_file_token(&self, token: &str) -> Result<FileTokenSubject, TokenError>;

    /// Verifies `token` and checks that it grants access to exactly
    /// `record_id` in `collection_id`.
    ///
    /// This is the check the file download handler performs after it has
    /// loaded the record; the default implementation delegates to
    /// [`FileTokenVerifier::verify_file_token`] and compares the subject.
    fn verify_file_token_for(
        &self,
        token: &str,
        record_id: &str,
        collection_id: &str,
    ) -> Result<FileTokenSubject, TokenError> {
        let subject = self.verify_file_token(token)?;
        if subject.record_id == record_id && subject.collection_id == collection_id {
            Ok(subject)
        } else {
            Err(TokenError::Invalid)
        }
    }
}

/// Marker trait for types that can both sign and verify file tokens.
pub trait FileTokenProvider: FileTokenSigner + FileTokenVerifier {}

impl<T: FileTokenSigner + FileTokenVerifier> FileTokenProvider for T {}

/// A deterministic, non-JWT HMAC-SHA256 file token signer for tests.
///
/// Format: `base64url_nopad("file\n<recordId>\n<collectionId>\n<expUnix>")`
/// followed by `.` and `base64url_nopad(HMAC-SHA256(secret, payload))`.
///
/// This is intentionally simple and is **not** compatible with PocketBase's
/// JWT file tokens; production code plugs the auth crate's signer instead.
#[derive(Debug, Clone)]
pub struct TestFileTokenSigner {
    secret: Vec<u8>,
    ttl: Duration,
}

impl TestFileTokenSigner {
    /// Creates a signer with [`DEFAULT_FILE_TOKEN_DURATION_SECS`] lifetime.
    pub fn new(secret: impl Into<Vec<u8>>) -> Self {
        TestFileTokenSigner {
            secret: secret.into(),
            ttl: Duration::from_secs(DEFAULT_FILE_TOKEN_DURATION_SECS),
        }
    }

    /// Overrides the token lifetime.
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }
}

impl Default for TestFileTokenSigner {
    fn default() -> Self {
        TestFileTokenSigner::new(b"ferrobase-test-file-token-secret".to_vec())
    }
}

impl FileTokenSigner for TestFileTokenSigner {
    fn sign_file_token(&self, record_id: &str, collection_id: &str) -> Result<String, TokenError> {
        self.sign_file_token_with_ttl(record_id, collection_id, self.ttl)
    }

    fn sign_file_token_with_ttl(
        &self,
        record_id: &str,
        collection_id: &str,
        ttl: Duration,
    ) -> Result<String, TokenError> {
        let expires_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            + ttl.as_secs();
        let payload = format!("{FILE_TOKEN_TYPE}\n{record_id}\n{collection_id}\n{expires_at}");
        let signature = hmac_sha256(&self.secret, payload.as_bytes());
        Ok(format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(payload.as_bytes()),
            URL_SAFE_NO_PAD.encode(signature)
        ))
    }
}

impl FileTokenVerifier for TestFileTokenSigner {
    fn verify_file_token(&self, token: &str) -> Result<FileTokenSubject, TokenError> {
        let (encoded_payload, encoded_signature) =
            token.split_once('.').ok_or(TokenError::Invalid)?;
        let payload = URL_SAFE_NO_PAD
            .decode(encoded_payload)
            .map_err(|_| TokenError::Invalid)?;
        let signature = URL_SAFE_NO_PAD
            .decode(encoded_signature)
            .map_err(|_| TokenError::Invalid)?;

        let expected = hmac_sha256(&self.secret, &payload);
        if !constant_time_eq(&signature, &expected) {
            return Err(TokenError::Invalid);
        }

        let payload = std::str::from_utf8(&payload).map_err(|_| TokenError::Invalid)?;
        let mut parts = payload.split('\n');
        let token_type = parts.next().ok_or(TokenError::Invalid)?;
        let record_id = parts.next().ok_or(TokenError::Invalid)?;
        let collection_id = parts.next().ok_or(TokenError::Invalid)?;
        let expires_at: u64 = parts
            .next()
            .ok_or(TokenError::Invalid)?
            .parse()
            .map_err(|_| TokenError::Invalid)?;
        if parts.next().is_some() || token_type != FILE_TOKEN_TYPE {
            return Err(TokenError::Invalid);
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now >= expires_at {
            return Err(TokenError::Expired);
        }

        Ok(FileTokenSubject {
            record_id: record_id.to_string(),
            collection_id: collection_id.to_string(),
            expires_at: Some(UNIX_EPOCH + Duration::from_secs(expires_at)),
        })
    }
}

/// Computes HMAC-SHA256 (RFC 2104).
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;

    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut inner_pad = [0x36u8; BLOCK_SIZE];
    let mut outer_pad = [0x5cu8; BLOCK_SIZE];
    for index in 0..BLOCK_SIZE {
        inner_pad[index] ^= key_block[index];
        outer_pad[index] ^= key_block[index];
    }

    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(message);
    let inner = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner);
    outer.finalize().into()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_and_verifies_tokens() {
        let signer = TestFileTokenSigner::new(b"secret".to_vec());
        let token = signer
            .sign_file_token("record123456789", "collection12345")
            .unwrap();
        let subject = signer.verify_file_token(&token).unwrap();
        assert_eq!(subject.record_id, "record123456789");
        assert_eq!(subject.collection_id, "collection12345");
        assert!(subject.expires_at.is_some());
    }

    #[test]
    fn rejects_tampered_tokens() {
        let signer = TestFileTokenSigner::new(b"secret".to_vec());
        let token = signer.sign_file_token("r", "c").unwrap();
        let mut tampered = token.clone();
        tampered.push('x');
        assert_eq!(
            signer.verify_file_token(&tampered),
            Err(TokenError::Invalid)
        );

        let other = TestFileTokenSigner::new(b"other-secret".to_vec());
        assert_eq!(other.verify_file_token(&token), Err(TokenError::Invalid));

        assert_eq!(signer.verify_file_token("no-dot"), Err(TokenError::Invalid));
    }

    #[test]
    fn rejects_expired_tokens() {
        let signer = TestFileTokenSigner::new(b"secret".to_vec()).with_ttl(Duration::ZERO);
        let token = signer.sign_file_token("r", "c").unwrap();
        assert_eq!(signer.verify_file_token(&token), Err(TokenError::Expired));
    }

    #[test]
    fn supports_explicit_ttl_and_trait_objects() {
        let signer: std::sync::Arc<dyn FileTokenVerifier> =
            std::sync::Arc::new(TestFileTokenSigner::default());
        let token = TestFileTokenSigner::default()
            .sign_file_token_with_ttl("r", "c", Duration::from_secs(60))
            .unwrap();
        let subject = signer.verify_file_token(&token).unwrap();
        assert_eq!(subject.record_id, "r");
    }

    #[test]
    fn default_ttl_is_three_minutes() {
        assert_eq!(DEFAULT_FILE_TOKEN_DURATION_SECS, 180);
        let signer = TestFileTokenSigner::default();
        assert_eq!(signer.ttl, Duration::from_secs(180));
    }

    #[test]
    fn rejects_tokens_of_other_types() {
        let signer = TestFileTokenSigner::new(b"secret".to_vec());
        let payload = format!("auth\nr\nc\n{}", u64::MAX);
        let signature = hmac_sha256(b"secret", payload.as_bytes());
        let token = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(payload.as_bytes()),
            URL_SAFE_NO_PAD.encode(signature)
        );
        assert_eq!(signer.verify_file_token(&token), Err(TokenError::Invalid));
    }

    #[test]
    fn verifies_the_token_subject_matches_the_record_and_collection() {
        let signer = TestFileTokenSigner::new(b"secret".to_vec());
        let token = signer.sign_file_token("record1", "collection1").unwrap();
        assert!(
            signer
                .verify_file_token_for(&token, "record1", "collection1")
                .is_ok()
        );
        assert_eq!(
            signer.verify_file_token_for(&token, "record2", "collection1"),
            Err(TokenError::Invalid)
        );
        assert_eq!(
            signer.verify_file_token_for(&token, "record1", "collection2"),
            Err(TokenError::Invalid)
        );
    }
}
