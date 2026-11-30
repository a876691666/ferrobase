//! Private file access tokens (`apis/file.go`, `core/record_tokens.go`).
//!
//! `POST /api/files/token` returns a short-lived JWT (default 3 minutes) with
//! claims `{type:"file", id, collectionId, exp}`. PocketBase deliberately does
//! **not** put the filename in the token: the download handler resolves the
//! record and file from the URL and then evaluates the collection's `viewRule`
//! with the token's record as the auth context.
//!
//! The token is signed like any other record token, with the *file-token*
//! secret: `record.tokenKey() + collection.fileToken.secret`.
//!
//! The token does **not** authorize a specific record id: Go loads the token's
//! record as `requestInfo.Auth` and evaluates the *target* record's `viewRule`,
//! so one token can open any protected file its record may view. The rule
//! evaluation belongs to the integration layer; [`file_token_authorizes`] is
//! only a pure claims-subject predicate for callers that need that check.

use std::time::Duration;

use crate::error::Result;
use crate::jwt::{Claims, TokenType, file_claims, sign_record_token, verify_record_token_at};

/// Default file token duration in seconds (3 minutes).
pub const DEFAULT_FILE_TOKEN_DURATION_SECS: i64 = 180;

/// Builds `file` token claims (see [`file_claims`]).
#[must_use]
pub fn claims(record_id: impl Into<String>, collection_id: impl Into<String>) -> Claims {
    file_claims(record_id, collection_id)
}

/// Signs a file token for `record_id`/`collection_id`.
///
/// # Errors
///
/// See [`crate::jwt::sign_record_token`].
pub fn sign_file_token(
    record_id: &str,
    collection_id: &str,
    token_key: &str,
    file_token_secret: &str,
    duration: Duration,
    now: i64,
) -> Result<String> {
    sign_record_token(
        file_claims(record_id, collection_id),
        token_key,
        file_token_secret,
        duration,
        now,
    )
}

/// Verifies a file token and requires `type=file`.
///
/// # Errors
///
/// See [`crate::jwt::verify_record_token_at`]; in particular
/// [`crate::AuthError::TokenExpired`] and [`crate::AuthError::InvalidTokenType`].
pub fn verify_file_token(
    token: &str,
    token_key: &str,
    file_token_secret: &str,
    now: i64,
) -> Result<Claims> {
    let claims =
        verify_record_token_at(token, token_key, file_token_secret, &[TokenType::File], now)?;
    claims.validate_record_claims()?;
    Ok(claims)
}

/// Pure authorization check: does this `file` token grant access to the given
/// record/collection? (Signature/expiry must already have been verified.)
#[must_use]
pub fn file_token_authorizes(claims: &Claims, record_id: &str, collection_id: &str) -> bool {
    claims.id == record_id
        && claims.collection_id.as_deref() == Some(collection_id)
        && claims.token_type == TokenType::File.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AuthError;

    const TOKEN_KEY: &str = "record-token-key";
    const FILE_SECRET: &str = "collection-file-token-secret";
    const NOW: i64 = 1_700_000_000;

    fn token() -> String {
        sign_file_token(
            "rec1",
            "col1",
            TOKEN_KEY,
            FILE_SECRET,
            Duration::from_secs(180),
            NOW,
        )
        .unwrap()
    }

    #[test]
    fn file_token_round_trip() {
        let token = token();
        let claims = verify_file_token(&token, TOKEN_KEY, FILE_SECRET, NOW + 1).unwrap();
        assert_eq!(claims.token_type(), Ok(TokenType::File));
        assert_eq!(claims.id, "rec1");
        assert_eq!(claims.collection_id.as_deref(), Some("col1"));
        assert_eq!(claims.exp, NOW + 180);
        assert!(!claims.is_refreshable());
        assert!(file_token_authorizes(&claims, "rec1", "col1"));
        assert!(!file_token_authorizes(&claims, "rec2", "col1"));
        assert!(!file_token_authorizes(&claims, "rec1", "col2"));
    }

    #[test]
    fn file_token_expires_after_three_minutes() {
        let token = token();
        assert!(verify_file_token(&token, TOKEN_KEY, FILE_SECRET, NOW + 179).is_ok());
        assert_eq!(
            verify_file_token(&token, TOKEN_KEY, FILE_SECRET, NOW + 180),
            Err(AuthError::TokenExpired)
        );
    }

    #[test]
    fn file_token_requires_file_type() {
        // An auth token signed with the file secret must not be accepted.
        let auth = crate::jwt::auth_claims("rec1", "col1");
        let auth_token = crate::jwt::sign_record_token(
            auth,
            TOKEN_KEY,
            FILE_SECRET,
            Duration::from_secs(180),
            NOW,
        )
        .unwrap();

        let error = verify_file_token(&auth_token, TOKEN_KEY, FILE_SECRET, NOW + 1).unwrap_err();
        assert!(matches!(error, AuthError::InvalidTokenType { .. }));
    }

    #[test]
    fn file_token_requires_the_file_secret() {
        let token = token();
        assert_eq!(
            verify_file_token(&token, TOKEN_KEY, "wrong-secret", NOW + 1),
            Err(AuthError::InvalidToken)
        );
    }

    #[test]
    fn file_token_requires_record_claims() {
        let claims = Claims::new(TokenType::File, "rec1");
        let token = crate::jwt::sign_record_token(
            claims,
            TOKEN_KEY,
            FILE_SECRET,
            Duration::from_secs(180),
            NOW,
        )
        .unwrap();
        assert_eq!(
            verify_file_token(&token, TOKEN_KEY, FILE_SECRET, NOW + 1),
            Err(AuthError::MissingTokenClaims)
        );
    }
}
