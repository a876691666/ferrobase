//! PocketBase record tokens: HS256 JWTs with PocketBase's exact claim names.
//!
//! # Claim set
//!
//! PocketBase builds claims in `core/record_tokens.go`. The JSON object contains
//! only these keys (empty optional keys are omitted):
//!
//! | claim | type | present |
//! |---|---|---|
//! | `id` | string | always |
//! | `type` | string | always (`auth`, `file`, `verification`, `passwordReset`, `emailChange`) |
//! | `collectionId` | string | always for record tokens |
//! | `refreshable` | bool | auth tokens (`true` for auth tokens, `false` for static/impersonation tokens) |
//! | `email` | string | verification and password-reset tokens |
//! | `newEmail` | string | email-change tokens |
//! | `exp` | integer seconds | always |
//!
//! There is **no** `authRefresh` token type in PocketBase v0.42.3; refreshing
//! re-issues a token of type `auth` whose `refreshable` claim is `true`
//! (`apis/record_auth_refresh.go`).
//!
//! # Signing key
//!
//! Record tokens are signed with `record.tokenKey() + collection.<token>.secret`
//! (no separator). Use [`compose_signing_key`] or the `*_record_token` helpers,
//! which apply that rule and reproduce the Go `ErrMissingSigningKey` guard.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::{Deserialize, Serialize};

use crate::error::{AuthError, Result};
use crate::now_unix;

/// Token type `auth` (`core.TokenTypeAuth`).
pub const TOKEN_TYPE_AUTH: &str = "auth";
/// Token type `file` (`core.TokenTypeFile`).
pub const TOKEN_TYPE_FILE: &str = "file";
/// Token type `verification` (`core.TokenTypeVerification`).
pub const TOKEN_TYPE_VERIFICATION: &str = "verification";
/// Token type `passwordReset` (`core.TokenTypePasswordReset`).
pub const TOKEN_TYPE_PASSWORD_RESET: &str = "passwordReset";
/// Token type `emailChange` (`core.TokenTypeEmailChange`).
pub const TOKEN_TYPE_EMAIL_CHANGE: &str = "emailChange";

/// A PocketBase record token type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenType {
    /// `auth` — returned by every successful auth flow.
    Auth,
    /// `file` — authorizes private file downloads.
    File,
    /// `verification` — email verification link.
    Verification,
    /// `passwordReset` — password reset link.
    PasswordReset,
    /// `emailChange` — email change confirmation link.
    EmailChange,
}

impl TokenType {
    /// All five token types.
    pub const ALL: [Self; 5] = [
        Self::Auth,
        Self::File,
        Self::Verification,
        Self::PasswordReset,
        Self::EmailChange,
    ];

    /// Returns the wire representation used in the `type` claim.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auth => TOKEN_TYPE_AUTH,
            Self::File => TOKEN_TYPE_FILE,
            Self::Verification => TOKEN_TYPE_VERIFICATION,
            Self::PasswordReset => TOKEN_TYPE_PASSWORD_RESET,
            Self::EmailChange => TOKEN_TYPE_EMAIL_CHANGE,
        }
    }
}

impl fmt::Display for TokenType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TokenType {
    type Err = AuthError;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            TOKEN_TYPE_AUTH => Ok(Self::Auth),
            TOKEN_TYPE_FILE => Ok(Self::File),
            TOKEN_TYPE_VERIFICATION => Ok(Self::Verification),
            TOKEN_TYPE_PASSWORD_RESET => Ok(Self::PasswordReset),
            TOKEN_TYPE_EMAIL_CHANGE => Ok(Self::EmailChange),
            other => Err(AuthError::UnknownTokenType(other.to_owned())),
        }
    }
}

/// Claims of a PocketBase record token.
///
/// Serialization order follows PocketBase's documented claim list; JSON object
/// order is irrelevant to verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// Record id (`id`).
    pub id: String,

    /// Token type (`type`).
    #[serde(rename = "type")]
    pub token_type: String,

    /// Collection id (`collectionId`); omitted only by non-record tokens.
    #[serde(
        rename = "collectionId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub collection_id: Option<String>,

    /// Whether `auth-refresh` may re-issue this token (`refreshable`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refreshable: Option<bool>,

    /// Email the token was issued for (`email`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,

    /// Requested new email (`newEmail`).
    #[serde(rename = "newEmail", default, skip_serializing_if = "Option::is_none")]
    pub new_email: Option<String>,

    /// Expiration time as UNIX seconds (`exp`).
    pub exp: i64,
}

impl Claims {
    /// Creates an empty claim set for `token_type`/`record_id` with `exp = 0`.
    ///
    /// Set the expiration with [`Claims::expires_in`] or use
    /// [`sign_for`]/[`sign_record_token`].
    #[must_use]
    pub fn new(token_type: TokenType, record_id: impl Into<String>) -> Self {
        Self {
            id: record_id.into(),
            token_type: token_type.as_str().to_owned(),
            collection_id: None,
            refreshable: None,
            email: None,
            new_email: None,
            exp: 0,
        }
    }

    /// Sets `collectionId`.
    #[must_use]
    pub fn with_collection_id(mut self, collection_id: impl Into<String>) -> Self {
        self.collection_id = Some(collection_id.into());
        self
    }

    /// Sets `refreshable`.
    #[must_use]
    pub const fn with_refreshable(mut self, refreshable: bool) -> Self {
        self.refreshable = Some(refreshable);
        self
    }

    /// Sets `email`.
    #[must_use]
    pub fn with_email(mut self, email: impl Into<String>) -> Self {
        self.email = Some(email.into());
        self
    }

    /// Sets `newEmail`.
    #[must_use]
    pub fn with_new_email(mut self, new_email: impl Into<String>) -> Self {
        self.new_email = Some(new_email.into());
        self
    }

    /// Sets the absolute expiration timestamp (`exp`).
    #[must_use]
    pub const fn expires_at(mut self, exp: i64) -> Self {
        self.exp = exp;
        self
    }

    /// Sets `exp = now + duration`.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::InvalidDuration`] when the duration does not fit in
    /// an `i64` or overflows `now`.
    pub fn expires_in(self, duration: Duration, now: i64) -> Result<Self> {
        let seconds = i64::try_from(duration.as_secs()).map_err(|_| AuthError::InvalidDuration)?;
        let exp = now.checked_add(seconds).ok_or(AuthError::InvalidDuration)?;
        Ok(self.expires_at(exp))
    }

    /// Parses the `type` claim.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::UnknownTokenType`] for unknown type strings.
    pub fn token_type(&self) -> Result<TokenType> {
        TokenType::from_str(&self.token_type)
    }

    /// Returns `refreshable`, defaulting to `false` when the claim is absent.
    #[must_use]
    pub fn is_refreshable(&self) -> bool {
        self.refreshable.unwrap_or(false)
    }

    /// Validates the claims required by `FindAuthRecordByToken`:
    /// non-empty `id`, `collectionId` and a known `type`.
    ///
    /// Signature verification is *not* performed here.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::MissingTokenClaims`] or
    /// [`AuthError::UnknownTokenType`].
    pub fn validate_record_claims(&self) -> Result<()> {
        if self.id.is_empty()
            || self.collection_id.as_deref().unwrap_or_default().is_empty()
            || self.token_type.is_empty()
        {
            return Err(AuthError::MissingTokenClaims);
        }
        self.token_type()?;
        Ok(())
    }
}

/// Auth-token claims (`type=auth`, `refreshable=true`).
#[must_use]
pub fn auth_claims(record_id: impl Into<String>, collection_id: impl Into<String>) -> Claims {
    Claims::new(TokenType::Auth, record_id)
        .with_collection_id(collection_id)
        .with_refreshable(true)
}

/// Static auth-token claims (`type=auth`, `refreshable=false`), used by
/// impersonation and `NewStaticAuthToken`.
#[must_use]
pub fn static_auth_claims(
    record_id: impl Into<String>,
    collection_id: impl Into<String>,
) -> Claims {
    Claims::new(TokenType::Auth, record_id)
        .with_collection_id(collection_id)
        .with_refreshable(false)
}

/// Claims accepted by `POST /auth-refresh`.
///
/// PocketBase has no `authRefresh` token *type*: a refresh token is a regular
/// `auth` token with `refreshable=true`, and `auth-refresh` re-issues one only
/// when that claim is truthy (`apis/record_auth_refresh.go`). This helper is an
/// alias of [`auth_claims`] with an explicit name for call sites.
#[must_use]
pub fn refresh_claims(record_id: impl Into<String>, collection_id: impl Into<String>) -> Claims {
    auth_claims(record_id, collection_id)
}

/// Email-verification claims.
#[must_use]
pub fn verification_claims(
    record_id: impl Into<String>,
    collection_id: impl Into<String>,
    email: impl Into<String>,
) -> Claims {
    Claims::new(TokenType::Verification, record_id)
        .with_collection_id(collection_id)
        .with_email(email)
}

/// Password-reset claims.
#[must_use]
pub fn password_reset_claims(
    record_id: impl Into<String>,
    collection_id: impl Into<String>,
    email: impl Into<String>,
) -> Claims {
    Claims::new(TokenType::PasswordReset, record_id)
        .with_collection_id(collection_id)
        .with_email(email)
}

/// Email-change claims; carries both the current and the requested email.
#[must_use]
pub fn email_change_claims(
    record_id: impl Into<String>,
    collection_id: impl Into<String>,
    email: impl Into<String>,
    new_email: impl Into<String>,
) -> Claims {
    Claims::new(TokenType::EmailChange, record_id)
        .with_collection_id(collection_id)
        .with_email(email)
        .with_new_email(new_email)
}

/// Private-file claims (`type=file`). PocketBase does **not** embed the filename
/// in the token; the file path is resolved from the request and permission is
/// checked against the record (`apis/file.go`).
#[must_use]
pub fn file_claims(record_id: impl Into<String>, collection_id: impl Into<String>) -> Claims {
    Claims::new(TokenType::File, record_id).with_collection_id(collection_id)
}

/// Composes a record-token signing key: `token_key + collection_secret`.
///
/// # Errors
///
/// Returns [`AuthError::MissingSigningKey`] when both parts are empty, matching
/// Go's `if key == ""` guard in `core/record_tokens.go`.
pub fn compose_signing_key(token_key: &str, collection_secret: &str) -> Result<String> {
    let mut key = String::with_capacity(token_key.len() + collection_secret.len());
    key.push_str(token_key);
    key.push_str(collection_secret);
    if key.is_empty() {
        return Err(AuthError::MissingSigningKey);
    }
    Ok(key)
}

/// Signs `claims` with `secret`, preserving `claims.exp` exactly.
///
/// # Errors
///
/// Returns [`AuthError::MissingSigningKey`] for an empty secret and
/// [`AuthError::Signing`] when encoding fails.
pub fn sign(claims: &Claims, secret: &str) -> Result<String> {
    if secret.is_empty() {
        return Err(AuthError::MissingSigningKey);
    }
    use base64::Engine as _;
    use hmac::{Hmac, Mac as _};
    use sha2::Sha256;

    // Go's `security.NewToken` writes the header in `alg`,`typ` order; encode it
    // manually so tokens are byte-identical to PocketBase's.
    let header = r#"{"alg":"HS256","typ":"JWT"}"#;
    let payload = serde_json::to_vec(claims).map_err(|_| AuthError::Signing)?;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let signing_input = format!(
        "{}.{}",
        engine.encode(header.as_bytes()),
        engine.encode(payload)
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .map_err(|_| AuthError::MissingSigningKey)?;
    mac.update(signing_input.as_bytes());
    let signature = engine.encode(mac.finalize().into_bytes());
    Ok(format!("{signing_input}.{signature}"))
}

/// Signs `claims` with `exp = now + duration`.
///
/// # Errors
///
/// See [`sign`] and [`AuthError::InvalidDuration`].
pub fn sign_for(claims: Claims, secret: &str, duration: Duration, now: i64) -> Result<String> {
    let claims = claims.expires_in(duration, now)?;
    sign(&claims, secret)
}

/// Signs a record token, composing the key from `token_key + collection_secret`.
///
/// # Errors
///
/// See [`compose_signing_key`] and [`sign_for`].
pub fn sign_record_token(
    claims: Claims,
    token_key: &str,
    collection_secret: &str,
    duration: Duration,
    now: i64,
) -> Result<String> {
    let key = compose_signing_key(token_key, collection_secret)?;
    sign_for(claims, &key, duration, now)
}

/// Verifies signature and expiration of `token`, returning its claims.
///
/// Only HS256 is accepted. The expiration is checked against the current system
/// clock; use [`verify_at`] for deterministic time.
///
/// # Errors
///
/// * [`AuthError::TokenExpired`] — `exp <= now`.
/// * [`AuthError::InvalidAlgorithm`] — header algorithm is not HS256.
/// * [`AuthError::InvalidToken`] — malformed token, bad signature or bad claims.
/// * [`AuthError::MissingSigningKey`] — empty secret.
pub fn verify(token: &str, secret: &str) -> Result<Claims> {
    verify_at(token, secret, now_unix())
}

/// Verifies signature and expiration of `token` at an explicit UNIX timestamp.
///
/// # Errors
///
/// Same as [`verify`].
pub fn verify_at(token: &str, secret: &str, now: i64) -> Result<Claims> {
    let key =
        DecodingKey::from_secret(secret.as_bytes()).map_err(|_| AuthError::MissingSigningKey)?;

    let mut validation = Validation::new(Algorithm::HS256);
    // Expiration is checked manually below so callers can supply `now`.
    validation.validate_exp = false;
    validation.validate_nbf = false;
    validation.validate_aud = false;
    validation.leeway = 0;
    validation.required_spec_claims = HashSet::from(["exp".to_owned()]);

    let data = decode::<Claims>(token, &key, &validation).map_err(map_jwt_error)?;
    let claims = data.claims;
    if claims.exp <= now {
        return Err(AuthError::TokenExpired);
    }
    Ok(claims)
}

/// Verifies `token` and additionally requires one of `allowed` token types.
///
/// An empty `allowed` slice imposes no type restriction.
///
/// # Errors
///
/// Adds [`AuthError::InvalidTokenType`]/[`AuthError::UnknownTokenType`] to the
/// [`verify`] errors.
pub fn verify_allowed(token: &str, secret: &str, allowed: &[TokenType]) -> Result<Claims> {
    verify_allowed_at(token, secret, allowed, now_unix())
}

/// [`verify_allowed`] at an explicit timestamp.
///
/// # Errors
///
/// See [`verify_allowed`].
pub fn verify_allowed_at(
    token: &str,
    secret: &str,
    allowed: &[TokenType],
    now: i64,
) -> Result<Claims> {
    let claims = verify_at(token, secret, now)?;
    check_type(&claims, allowed)?;
    Ok(claims)
}

/// Verifies a record token (key = `token_key + collection_secret`).
///
/// # Errors
///
/// See [`verify_allowed`] and [`compose_signing_key`].
pub fn verify_record_token(
    token: &str,
    token_key: &str,
    collection_secret: &str,
    allowed: &[TokenType],
) -> Result<Claims> {
    verify_record_token_at(token, token_key, collection_secret, allowed, now_unix())
}

/// [`verify_record_token`] at an explicit timestamp.
///
/// # Errors
///
/// See [`verify_record_token`].
pub fn verify_record_token_at(
    token: &str,
    token_key: &str,
    collection_secret: &str,
    allowed: &[TokenType],
    now: i64,
) -> Result<Claims> {
    let key = compose_signing_key(token_key, collection_secret)?;
    verify_allowed_at(token, &key, allowed, now)
}

/// Parses claims **without verifying the signature** but still validates `exp`.
///
/// This mirrors `security.ParseUnverifiedJWT` + the record lookup step of
/// `FindAuthRecordByToken`: the integration layer needs the `id`/`collectionId`
/// claims to load the record and derive the signing key first.
///
/// # Errors
///
/// [`AuthError::TokenExpired`] or [`AuthError::InvalidToken`].
pub fn verify_unverified(token: &str, now: i64) -> Result<Claims> {
    let data = jsonwebtoken::dangerous::insecure_decode::<Claims>(token).map_err(map_jwt_error)?;
    if data.claims.exp <= now {
        return Err(AuthError::TokenExpired);
    }
    Ok(data.claims)
}

fn check_type(claims: &Claims, allowed: &[TokenType]) -> Result<()> {
    let actual = claims.token_type()?;
    if !allowed.is_empty() && !allowed.contains(&actual) {
        return Err(AuthError::invalid_token_type(allowed, &claims.token_type));
    }
    Ok(())
}

fn map_jwt_error(error: jsonwebtoken::errors::Error) -> AuthError {
    match error.kind() {
        ErrorKind::ExpiredSignature => AuthError::TokenExpired,
        ErrorKind::InvalidAlgorithm
        | ErrorKind::UnsupportedAlgorithm
        | ErrorKind::InvalidAlgorithmName => AuthError::InvalidAlgorithm,
        ErrorKind::MissingRequiredClaim(claim) => AuthError::MissingClaim(claim.clone()),
        ErrorKind::InvalidKeyFormat => AuthError::MissingSigningKey,
        _ => AuthError::InvalidToken,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// JWT generated by Go's `jwt.NewWithClaims(jwt.SigningMethodHS256, ...)`
    /// with claims `{type:"auth", id:"abc123def456",
    /// collectionId:"pbc_1234567890", refreshable:true, exp:2000000000}` and
    /// signing key `go-test-key`.
    const GO_JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.\
        eyJjb2xsZWN0aW9uSWQiOiJwYmNfMTIzNDU2Nzg5MCIsImV4cCI6MjAwMDAwMDAwMCwiaWQiOiJhYmMxMjNkZWY0NTYiLCJyZWZyZXNoYWJsZSI6dHJ1ZSwidHlwZSI6ImF1dGgifQ.\
        _ZJPZZV6FdpqhuannBP3DU3gxRbI7d5y061gcjsE4fs";

    #[test]
    fn auth_token_round_trip() {
        let claims = auth_claims("rec1", "col1");
        let token = sign_for(claims, "secret", Duration::from_secs(3600), 1_700_000_000).unwrap();
        let verified = verify_at(&token, "secret", 1_700_000_001).unwrap();

        assert_eq!(verified.id, "rec1");
        assert_eq!(verified.collection_id.as_deref(), Some("col1"));
        assert_eq!(verified.token_type(), Ok(TokenType::Auth));
        assert!(verified.is_refreshable());
        assert_eq!(verified.exp, 1_700_003_600);
    }

    #[test]
    fn claim_json_has_exactly_the_pocketbase_keys() {
        let claims = auth_claims("rec1", "col1").expires_at(2_000_000_000);
        let value = serde_json::to_value(&claims).unwrap();
        let object = value.as_object().unwrap();

        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["collectionId", "exp", "id", "refreshable", "type"]
        );
        assert_eq!(object.get("type"), Some(&Value::String("auth".into())));
        assert_eq!(object.get("exp"), Some(&Value::from(2_000_000_000_i64)));
        assert_eq!(object.get("refreshable"), Some(&Value::Bool(true)));
    }

    #[test]
    fn optional_claims_are_omitted_when_absent() {
        let claims = Claims::new(TokenType::File, "rec1").expires_at(1);
        let object = serde_json::to_value(&claims).unwrap();
        let object = object.as_object().unwrap();
        assert!(!object.contains_key("email"));
        assert!(!object.contains_key("newEmail"));
        assert!(!object.contains_key("collectionId"));
        assert!(!object.contains_key("refreshable"));
    }

    #[test]
    fn email_change_claims_carry_old_and_new_email() {
        let claims = email_change_claims("rec", "col", "old@example.com", "new@example.com");
        let object = serde_json::to_value(&claims).unwrap();
        assert_eq!(object["email"], "old@example.com");
        assert_eq!(object["newEmail"], "new@example.com");
        assert_eq!(claims.token_type(), Ok(TokenType::EmailChange));
    }

    #[test]
    fn verify_rejects_expired_token() {
        let claims = auth_claims("rec", "col").expires_at(1_000);
        let token = sign(&claims, "secret").unwrap();
        assert_eq!(
            verify_at(&token, "secret", 1_000),
            Err(AuthError::TokenExpired)
        );
        assert!(verify_at(&token, "secret", 999).is_ok());
    }

    #[test]
    fn verify_rejects_wrong_type() {
        let token = sign_for(
            file_claims("rec", "col"),
            "secret",
            Duration::from_secs(300),
            1_700_000_000,
        )
        .unwrap();

        let error =
            verify_allowed_at(&token, "secret", &[TokenType::Auth], 1_700_000_001).unwrap_err();
        assert_eq!(
            error,
            AuthError::InvalidTokenType {
                expected: "auth".into(),
                actual: "file".into(),
            }
        );
        assert!(verify_allowed_at(&token, "secret", &[TokenType::File], 1_700_000_001).is_ok());
    }

    #[test]
    fn verify_rejects_unknown_token_type() {
        let mut claims = auth_claims("rec", "col").expires_at(2_000_000_000);
        claims.token_type = "authRefresh".into();
        let token = sign(&claims, "secret").unwrap();
        let error = verify_allowed(&token, "secret", &[]).unwrap_err();
        assert_eq!(error, AuthError::UnknownTokenType("authRefresh".into()));
    }

    #[test]
    fn verify_rejects_tampered_signature() {
        let token = sign_for(
            auth_claims("rec", "col"),
            "secret",
            Duration::from_secs(300),
            1_700_000_000,
        )
        .unwrap();
        let mut tampered = token.clone();
        tampered.pop();
        tampered.push(if token.ends_with('A') { 'B' } else { 'A' });
        assert_eq!(
            verify_at(&tampered, "secret", 1_700_000_001),
            Err(AuthError::InvalidToken)
        );
    }

    #[test]
    fn verify_rejects_wrong_algorithm() {
        let claims = auth_claims("rec", "col").expires_at(2_000_000_000);
        let key = jsonwebtoken::EncodingKey::from_secret(b"secret").unwrap();
        let token =
            jsonwebtoken::encode(&jsonwebtoken::Header::new(Algorithm::HS512), &claims, &key)
                .unwrap();
        assert_eq!(verify(&token, "secret"), Err(AuthError::InvalidAlgorithm));
    }

    #[test]
    fn verify_rejects_wrong_secret() {
        let token = sign_for(
            auth_claims("rec", "col"),
            "secret",
            Duration::from_secs(300),
            1_700_000_000,
        )
        .unwrap();
        assert_eq!(
            verify_at(&token, "other", 1_700_000_001),
            Err(AuthError::InvalidToken)
        );
    }

    #[test]
    fn unverified_parse_checks_expiry_but_ignores_signature() {
        let claims = auth_claims("rec", "col").expires_at(1_000);
        let token = sign(&claims, "secret").unwrap();

        assert_eq!(
            verify_unverified(&token, 1_000),
            Err(AuthError::TokenExpired)
        );
        let parsed = verify_unverified(&token, 999).unwrap();
        assert_eq!(parsed.id, "rec");

        // A token signed with another key still parses unverified.
        let other = sign(&claims, "different").unwrap();
        assert!(verify_unverified(&other, 999).is_ok());
    }

    #[test]
    fn go_generated_token_verifies() {
        let claims = verify_at(GO_JWT, "go-test-key", 1_800_000_000).unwrap();
        assert_eq!(claims.id, "abc123def456");
        assert_eq!(claims.collection_id.as_deref(), Some("pbc_1234567890"));
        assert_eq!(claims.token_type(), Ok(TokenType::Auth));
        assert!(claims.is_refreshable());
        assert_eq!(claims.exp, 2_000_000_000);
    }

    #[test]
    fn record_token_key_composition_matches_go() {
        assert_eq!(
            compose_signing_key("tokenKey", "secret").unwrap(),
            "tokenKeysecret"
        );
        assert_eq!(
            compose_signing_key("", "only-secret").unwrap(),
            "only-secret"
        );
        assert_eq!(
            compose_signing_key("", ""),
            Err(AuthError::MissingSigningKey)
        );
    }

    #[test]
    fn record_token_sign_and_verify_requires_both_key_parts() {
        let token = sign_record_token(
            auth_claims("rec", "col"),
            "record-token-key",
            "collection-auth-secret",
            Duration::from_secs(60),
            1_700_000_000,
        )
        .unwrap();

        let claims = verify_record_token_at(
            &token,
            "record-token-key",
            "collection-auth-secret",
            &[TokenType::Auth],
            1_700_000_001,
        )
        .unwrap();
        assert_eq!(claims.id, "rec");

        // Using only one half of the key must fail.
        assert!(
            verify_record_token_at(&token, "record-token-key", "", &[], 1_700_000_001).is_err()
        );
    }

    #[test]
    fn empty_secret_cannot_sign() {
        assert_eq!(
            sign(&auth_claims("rec", "col"), ""),
            Err(AuthError::MissingSigningKey)
        );
    }

    #[test]
    fn static_auth_token_is_not_refreshable() {
        let claims = static_auth_claims("rec", "col").expires_at(2_000_000_000);
        assert!(!claims.is_refreshable());
        let token = sign(&claims, "secret").unwrap();
        let parsed = verify_at(&token, "secret", 1_700_000_000).unwrap();
        assert_eq!(parsed.refreshable, Some(false));
    }

    #[test]
    fn refresh_claims_are_refreshable_auth_tokens() {
        let claims = refresh_claims("rec", "col").expires_at(2_000_000_000);
        assert_eq!(claims.token_type(), Ok(TokenType::Auth));
        assert!(claims.is_refreshable());
        assert_eq!(claims, auth_claims("rec", "col").expires_at(2_000_000_000));
    }
}
