//! `POST /api/settings/apple/generate-client-secret`.
//!
//! Ports `forms/apple_client_secret_create.go`: validates the Apple developer
//! identifiers, parses the PKCS#8 EC private key and signs an ES256 JWT with
//! `kid` set to the Apple key id.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use ferrobase_core::App;
use jsonwebtoken::{Algorithm, EncodingKey};
use serde_json::{Map, Value, json};

use crate::auth::require_superuser;
use crate::error::ApiError;

const LOAD_ERROR: &str = "An error occurred while loading the submitted data.";
const VALIDATE_ERROR: &str = "Invalid client secret data.";
const APPLE_AUDIENCE: &str = "https://appleid.apple.com";
const MAX_DURATION: i64 = 15_777_000;

/// `POST /api/settings/apple/generate-client-secret`
pub(crate) async fn generate_client_secret(
    State(_app): State<Arc<App>>,
    request: Request,
) -> Response {
    match *request.method() {
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        Method::POST => {
            if let Err(error) = require_superuser(&request) {
                return error.into_response();
            }
            // Go binds urlencoded/multipart bodies too (`form` tags), where
            // every value is a string; `duration` is converted from its form
            // text while a JSON number must stay an integer.
            let form_encoded = crate::request_body::is_urlencoded(&request)
                || crate::request_body::is_multipart(&request);
            let Some(object) = crate::request_body::read_object(request).await else {
                return ApiError::bad_request(LOAD_ERROR).into_response();
            };
            generate(object, form_encoded)
        }
        // Go registers only POST for this path; GET/HEAD reach the static file
        // catch-all (`File not found.`) and other methods get the generic 404.
        _ => ApiError::unsupported_method(request.method()).into_response(),
    }
}

fn generate(object: Map<String, Value>, form_encoded: bool) -> Response {
    let client_id = match required_string(&object, "clientId") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let team_id = match required_string(&object, "teamId") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let key_id = match required_string(&object, "keyId") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let private_key = match required_string(&object, "privateKey") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let duration = match required_integer(&object, "duration", form_encoded) {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };

    let mut errors = Map::new();
    if client_id.is_empty() {
        errors.insert("clientId".to_owned(), required_error());
    }
    if team_id.is_empty() {
        errors.insert("teamId".to_owned(), required_error());
    } else if team_id.chars().count() != 10 {
        errors.insert("teamId".to_owned(), length_invalid_error(10));
    }
    if key_id.is_empty() {
        errors.insert("keyId".to_owned(), required_error());
    } else if key_id.chars().count() != 10 {
        errors.insert("keyId".to_owned(), length_invalid_error(10));
    }
    if private_key.is_empty() {
        errors.insert("privateKey".to_owned(), required_error());
    } else if !is_private_key(&private_key) {
        errors.insert("privateKey".to_owned(), match_error());
    }
    if duration == 0 {
        errors.insert("duration".to_owned(), required_error());
    } else if duration < 1 {
        errors.insert("duration".to_owned(), min_error(1));
    } else if duration > MAX_DURATION {
        errors.insert("duration".to_owned(), max_error(MAX_DURATION));
    }

    if !errors.is_empty() {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            VALIDATE_ERROR,
            Value::Object(errors),
        )
        .into_response();
    }

    match sign(&client_id, &team_id, &key_id, &private_key, duration) {
        Ok(secret) => Json(json!({ "secret": secret })).into_response(),
        Err(error) => ApiError::bad_request(format!(
            "Failed to generate client secret. Raw error: \n{error}"
        ))
        .into_response(),
    }
}

fn sign(
    client_id: &str,
    team_id: &str,
    key_id: &str,
    private_key: &str,
    duration: i64,
) -> Result<String, String> {
    sign_at(
        client_id,
        team_id,
        key_id,
        private_key,
        duration,
        chrono::Utc::now().timestamp(),
    )
}

/// Signs the Apple client secret JWT as of `now` (Unix seconds).
///
/// Go's `Submit` hands a `jwt.RegisteredClaims` value to golang-jwt v5.3.1,
/// which serializes the header/claims with `encoding/json`:
///
/// * header: a `map[string]any` sorted by key — `{"alg","kid","typ"}`;
/// * claims: the `RegisteredClaims` struct field order — `iss`, `sub`, `aud`,
///   `exp`, `nbf`, `iat`, `jti` (only the populated ones are emitted), with
///   `aud` always an array and the numeric dates as integers.
///
/// The JOSE parts are therefore written by hand in that exact byte order (a
/// `serde` struct would fix the order too, but Go's `encoding/json` also
/// HTML-escapes claim strings, which `serde_json` does not). Signing still goes
/// through `jsonwebtoken`, so ES256 (and its key parsing) is shared with the
/// rest of the crate.
fn sign_at(
    client_id: &str,
    team_id: &str,
    key_id: &str,
    private_key: &str,
    duration: i64,
    now: i64,
) -> Result<String, String> {
    let key = match EncodingKey::from_ec_pem(private_key.trim().as_bytes()) {
        Ok(key) => key,
        Err(error) => {
            // Go wraps `jwt.ParseECPrivateKeyFromPEM`: a missing PEM block is
            // jwt's `ErrKeyMustBePEMEncoded`, a malformed key surfaces the raw
            // `encoding/asn1` error from `x509.ParsePKCS8PrivateKey`.
            return Err(match pem_der(private_key) {
                Some(der) => go_pkcs8_error(&der).unwrap_or_else(|| error.to_string()),
                None => "invalid key: Key must be a PEM encoded PKCS1 or PKCS8 key".to_owned(),
            });
        }
    };

    let signing_input = go_signing_input(client_id, team_id, key_id, now, now + duration);
    let signature = jsonwebtoken::crypto::sign(signing_input.as_bytes(), &key, Algorithm::ES256)
        .map_err(|error| error.to_string())?;

    Ok(format!("{signing_input}.{signature}"))
}

/// Builds `base64url(header).base64url(claims)` exactly as golang-jwt v5.3.1
/// does for `jwt.NewWithClaims(jwt.SigningMethodES256, &jwt.RegisteredClaims{...})`
/// with `token.Header["kid"] = keyId`.
fn go_signing_input(client_id: &str, team_id: &str, key_id: &str, iat: i64, exp: i64) -> String {
    // `json.Marshal` sorts map keys: alg < kid < typ.
    let header = format!(
        r#"{{"alg":"ES256","kid":{},"typ":"JWT"}}"#,
        go_json_string(key_id)
    );
    // `RegisteredClaims` field order: iss, sub, aud, exp, nbf, iat, jti.
    let claims = format!(
        r#"{{"iss":{},"sub":{},"aud":["{APPLE_AUDIENCE}"],"exp":{exp},"iat":{iat}}}"#,
        go_json_string(team_id),
        go_json_string(client_id)
    );
    format!(
        "{}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(header.as_bytes()),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.as_bytes()),
    )
}

/// Quotes a JSON string the way Go's `encoding/json` does.
///
/// `encoding/json` (including Go 1.26's implementation) escapes `<`, `>`, `&`
/// and U+2028/U+2029 for HTML/JS safety, and uses `\b`/`\f` for 0x08/0x0c; the
/// remaining control characters become lowercase `\u00XX` escapes. `serde_json`
/// does not HTML-escape, so claim values (`clientId`, `teamId`, `keyId`) need
/// this to stay byte-identical.
fn go_json_string(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\u{0008}' => quoted.push_str("\\b"),
            '\u{0009}' => quoted.push_str("\\t"),
            '\u{000a}' => quoted.push_str("\\n"),
            '\u{000c}' => quoted.push_str("\\f"),
            '\u{000d}' => quoted.push_str("\\r"),
            '\u{0000}'..='\u{001f}' => {
                quoted.push_str(&format!("\\u{:04x}", u32::from(character)));
            }
            '<' => quoted.push_str("\\u003c"),
            '>' => quoted.push_str("\\u003e"),
            '&' => quoted.push_str("\\u0026"),
            '\u{2028}' => quoted.push_str("\\u2028"),
            '\u{2029}' => quoted.push_str("\\u2029"),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// Extracts the DER bytes of a `-----BEGIN PRIVATE KEY-----` PEM block.
fn pem_der(value: &str) -> Option<Vec<u8>> {
    const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
    const END: &str = "-----END PRIVATE KEY-----";
    use base64::Engine as _;

    let start = value.find(BEGIN)? + BEGIN.len();
    let rest = &value[start..];
    let end = rest.find(END)?;
    let body: String = rest[..end]
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body.as_bytes())
        .ok()
}

/// Reconstructs the raw `encoding/asn1` error Go reports for a DER blob that
/// `x509.ParsePKCS8PrivateKey` cannot parse.
///
/// Only the structural failures that malformed PEM bodies produce are mapped;
/// `None` means the bytes are structurally a PKCS#8 sequence and the caller
/// keeps the JWT library error.
fn go_pkcs8_error(der: &[u8]) -> Option<String> {
    let Some(&first) = der.first() else {
        return Some("asn1: syntax error: truncated tag or length".to_owned());
    };
    if first != 0x30 {
        return Some(go_tags_mismatch_error(der));
    }
    // Skip the outer SEQUENCE tag and its length; a truncated header/inner
    // value is `sequence truncated`, exactly like encoding/asn1.
    let (length, offset) = go_length(der, 1)?;
    if offset + length > der.len() {
        return Some("asn1: syntax error: sequence truncated".to_owned());
    }
    if length == 0 {
        return Some("asn1: syntax error: sequence truncated".to_owned());
    }
    None
}

/// Parses a DER length at `offset`, returning the length and the next offset.
fn go_length(der: &[u8], offset: usize) -> Option<(usize, usize)> {
    let first = *der.get(offset)?;
    if first < 0x80 {
        return Some((usize::from(first), offset + 1));
    }
    let count = usize::from(first & 0x7f);
    if count == 0 || count > std::mem::size_of::<usize>() {
        return None;
    }
    let mut length = 0usize;
    for index in 0..count {
        length = (length << 8) | usize::from(*der.get(offset + 1 + index)?);
    }
    Some((length, offset + 1 + count))
}

/// Go's `StructuralError` for a non-SEQUENCE outer tag (`tags don't match`).
fn go_tags_mismatch_error(der: &[u8]) -> String {
    let first = der[0];
    let class = first >> 6;
    let tag = first & 0x1f;
    let is_compound = first & 0x20 != 0;
    let (length, offset) = go_length(der, 1).unwrap_or((0, 2));
    format!(
        "asn1: structure error: tags don't match (16 vs {{class:{class} tag:{tag} length:{length} isCompound:{is_compound}}}) {{optional:false explicit:false application:false private:false defaultValue:<nil> tag:<nil> stringType:0 timeType:0 set:false omitEmpty:false}} pkcs8 @{offset}"
    )
}

fn is_private_key(value: &str) -> bool {
    let pattern = r"(?m)-----BEGIN PRIVATE KEY-----[\s\S]+-----END PRIVATE KEY-----";
    regex::Regex::new(pattern)
        .map(|regex| regex.is_match(value))
        .unwrap_or(false)
}

fn required_string(object: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    match crate::request_body::field(object, key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ApiError::bad_request(LOAD_ERROR)),
    }
}

fn required_integer(
    object: &Map<String, Value>,
    key: &str,
    form_encoded: bool,
) -> Result<i64, ApiError> {
    match crate::request_body::field(object, key) {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(number)) => number
            .as_i64()
            .ok_or_else(|| ApiError::bad_request(LOAD_ERROR)),
        // The form binder converts the raw form text (Go's `strconv.Atoi`);
        // JSON has no string-to-int coercion.
        Some(Value::String(text)) if form_encoded => text
            .parse::<i64>()
            .map_err(|_| ApiError::bad_request(LOAD_ERROR)),
        Some(_) => Err(ApiError::bad_request(LOAD_ERROR)),
    }
}

fn validation_item(code: &str, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

fn required_error() -> Value {
    validation_item("validation_required", "Cannot be blank.")
}

/// Go's `validation.Length(10, 10)` uses the dedicated "exactly" error.
fn length_invalid_error(length: i64) -> Value {
    json!({
        "code": "validation_length_invalid",
        "message": format!("The length must be exactly {length}."),
        "params": { "min": length, "max": length },
    })
}

fn match_error() -> Value {
    validation_item("validation_match_invalid", "Must be in a valid format.")
}

fn min_error(threshold: i64) -> Value {
    json!({
        "code": "validation_min_greater_equal_than_required",
        "message": format!("Must be no less than {threshold}."),
        "params": { "threshold": threshold },
    })
}

fn max_error(threshold: i64) -> Value {
    json!({
        "code": "validation_max_less_equal_than_required",
        "message": format!("Must be no greater than {threshold}."),
        "params": { "threshold": threshold },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use ferrobase_auth::jwt;
    use http_body_util::BodyExt;
    use jsonwebtoken::{DecodingKey, Validation, decode, decode_header};
    use tower::ServiceExt;

    const TEST_PRIVATE_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgunkpcZW/WUJ5cVt/
et3oAK9WRihOx8PD3Lr4li/VEvyhRANCAAS9y2xRutaHhhVJQMu6IXFILAddf6Ru
pEsKHh1y5Gd+bdN6qVuOG/4L3uxx40wR2VmzWrC7uNYiWB9TMjY9dorF
-----END PRIVATE KEY-----"#;

    const TEST_PUBLIC_KEY: &str = r#"-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEvctsUbrWh4YVSUDLuiFxSCwHXX+k
bqRLCh4dcuRnfm3Teqlbjhv+C97sceNMEdlZs1qwu7jWIlgfUzI2PXaKxQ==
-----END PUBLIC KEY-----"#;

    /// Fixed signing instant for the oracle vector: 2024-01-02T03:04:05Z.
    const FIXED_IAT: i64 = 1_704_164_645;

    /// Go v0.42.3 `/api/settings/apple/generate-client-secret` oracle output
    /// (golang-jwt v5.3.1, Go 1.26 `encoding/json`) for [`TEST_PRIVATE_KEY`],
    /// `clientId = com.example.app`, `teamId = TEAMID1234`,
    /// `keyId = KEYID12345`, `duration = 3600` and `iat = 1704164645`.
    ///
    /// The signature is one of the infinitely many valid samples: Go's
    /// `ecdsa.Sign(rand.Reader, ...)` draws a fresh nonce per call, so two Go
    /// runs of the same claims produce different signature bytes.
    const GO_TOKEN: &str = "eyJhbGciOiJFUzI1NiIsImtpZCI6IktFWUlEMTIzNDUiLCJ0eXAiOiJKV1QifQ\
.eyJpc3MiOiJURUFNSUQxMjM0Iiwic3ViIjoiY29tLmV4YW1wbGUuYXBwIiwiYXVkIjpbImh0dHBzOi8vYXBwbGVpZC5hcHBsZS5jb20iXSwiZXhwIjoxNzA0MTY4MjQ1LCJpYXQiOjE3MDQxNjQ2NDV9\
.V_nXhZHM4QJG7dwx4UmZN6P--9BGnHwX3N9-mqRxMy5n5wH0Fw7Ypsw5frYRwZRXAgQkoonK1ZpzO9BYK5ZEHA";

    /// `GO_TOKEN`'s `base64url(header).base64url(claims)` prefix.
    const GO_SIGNING_INPUT: &str = "eyJhbGciOiJFUzI1NiIsImtpZCI6IktFWUlEMTIzNDUiLCJ0eXAiOiJKV1QifQ\
.eyJpc3MiOiJURUFNSUQxMjM0Iiwic3ViIjoiY29tLmV4YW1wbGUuYXBwIiwiYXVkIjpbImh0dHBzOi8vYXBwbGVpZC5hcHBsZS5jb20iXSwiZXhwIjoxNzA0MTY4MjQ1LCJpYXQiOjE3MDQxNjQ2NDV9";

    async fn test_app() -> (axum::Router, String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-apple-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();

        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_test', '', 'tokenkey_test', 'su@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .unwrap()
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_test", collection.id.clone());
        let token = jwt::sign_for(
            claims,
            &format!("tokenkey_test{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();

        let app = Arc::new(app);
        (router(app), token)
    }

    fn post(token: &str, body: String) -> HttpRequest<Body> {
        HttpRequest::builder()
            .method("POST")
            .uri("/api/settings/apple/generate-client-secret")
            .header(header::AUTHORIZATION, token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    async fn body_json(response: Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    #[tokio::test]
    async fn validation_matches_go_form() {
        let (router, token) = test_app().await;

        let response = router
            .clone()
            .oneshot(post(&token, "{}".to_owned()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(value["message"], "Invalid client secret data.");
        for field in ["clientId", "teamId", "keyId", "privateKey", "duration"] {
            assert_eq!(
                value["data"][field]["code"], "validation_required",
                "{field}"
            );
        }

        let body = json!({
            "clientId": "com.example.app",
            "teamId": "short",
            "keyId": "short",
            "privateKey": "not a key",
            "duration": 15_777_001,
        });
        let response = router
            .oneshot(post(&token, body.to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(value["data"]["teamId"]["code"], "validation_length_invalid");
        assert_eq!(
            value["data"]["teamId"]["message"],
            "The length must be exactly 10."
        );
        assert_eq!(value["data"]["keyId"]["code"], "validation_length_invalid");
        assert_eq!(
            value["data"]["keyId"]["message"],
            "The length must be exactly 10."
        );
        assert_eq!(
            value["data"]["privateKey"]["code"],
            "validation_match_invalid"
        );
        assert_eq!(
            value["data"]["duration"]["code"],
            "validation_max_less_equal_than_required"
        );
    }

    /// F: a malformed EC key surfaces Go's raw `encoding/asn1` error (not the
    /// JWT library's `InvalidKeyFormat.`).
    #[tokio::test]
    async fn invalid_ec_key_returns_go_asn1_error_text() {
        let (router, token) = test_app().await;
        let body = json!({
            "clientId": "com.example.app",
            "teamId": "TEAMID1234",
            "keyId": "KEYID12345",
            "privateKey": "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----",
            "duration": 3600,
        });
        let response = router
            .oneshot(post(&token, body.to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(
            value["message"],
            "Failed to generate client secret. Raw error: \nasn1: structure error: \
             tags don't match (16 vs {class:0 tag:0 length:0 isCompound:false}) \
             {optional:false explicit:false application:false private:false \
             defaultValue:<nil> tag:<nil> stringType:0 timeType:0 set:false \
             omitEmpty:false} pkcs8 @2."
        );
    }

    #[tokio::test]
    async fn generates_verifiable_es256_jwt() {
        let (router, token) = test_app().await;
        let body = json!({
            "clientId": "com.example.app",
            "teamId": "TEAMID1234",
            "keyId": "KEYID12345",
            "privateKey": TEST_PRIVATE_KEY,
            "duration": 3600,
        });
        let response = router
            .oneshot(post(&token, body.to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        let secret = value["secret"].as_str().expect("secret").to_owned();

        let header = decode_header(&secret).unwrap();
        assert_eq!(header.alg, Algorithm::ES256);
        assert_eq!(header.kid.as_deref(), Some("KEYID12345"));
        // The endpoint path must emit Go's member order too, not just `sign_at`.
        let (header_part, rest) = secret.split_once('.').unwrap();
        assert_eq!(
            header_part,
            "eyJhbGciOiJFUzI1NiIsImtpZCI6IktFWUlEMTIzNDUiLCJ0eXAiOiJKV1QifQ"
        );
        let payload = &rest[..rest.find('.').unwrap()];
        let payload = String::from_utf8(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .unwrap(),
        )
        .unwrap();
        assert!(
            payload.starts_with(
                r#"{"iss":"TEAMID1234","sub":"com.example.app","aud":["https://appleid.apple.com"],"exp":"#
            ),
            "{payload}"
        );
        assert!(payload.contains(r#","iat":"#), "{payload}");

        let mut validation = Validation::new(Algorithm::ES256);
        validation.validate_exp = false;
        validation.set_audience(&[APPLE_AUDIENCE]);
        let key = DecodingKey::from_ec_pem(TEST_PUBLIC_KEY.as_bytes()).unwrap();
        let decoded = decode::<Value>(&secret, &key, &validation).unwrap();
        let claims = decoded.claims;
        // F: Go emits `jwt.ClaimStrings{"https://appleid.apple.com"}`, i.e. an
        // array, not a bare string.
        assert_eq!(claims["aud"], json!([APPLE_AUDIENCE]));
        assert_eq!(claims["sub"], "com.example.app");
        assert_eq!(claims["iss"], "TEAMID1234");
        assert_eq!(
            claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
            3600
        );
    }

    /// W14: JOSE header/claims must be byte-identical to Go v0.42.3's
    /// golang-jwt v5.3.1 output for the same key/claims/time.
    ///
    /// `GO_SIGNING_INPUT` was captured from the Go oracle at the fixed instant
    /// and is compared byte for byte (header `alg,kid,typ`; claims
    /// `iss,sub,aud,exp,iat`; base64url without padding). Go's ECDSA nonce is
    /// random (`crypto/ecdsa` reads `crypto/rand`), so the full token bytes can
    /// never be reproduced: only the signature segment differs from the capture,
    /// and both signatures are valid ES256 over the same signing input. The
    /// Rust signer (p256, RFC 6979) is deterministic, so the emitted full token
    /// is instead checked to be valid and to carry the oracle's claims.
    #[test]
    fn signing_input_is_go_byte_identical_at_a_fixed_time() {
        let secret = sign_at(
            "com.example.app",
            "TEAMID1234",
            "KEYID12345",
            TEST_PRIVATE_KEY,
            3600,
            FIXED_IAT,
        )
        .unwrap();

        let (signing_input, signature) = secret.rsplit_once('.').expect("signature");
        assert_eq!(signing_input, GO_SIGNING_INPUT);
        assert_eq!(signing_input, GO_TOKEN.rsplit_once('.').unwrap().0);
        assert_eq!(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(signature)
                .expect("signature base64")
                .len(),
            64,
            "ES256 signatures are 64 raw bytes (r || s)"
        );

        let mut validation = Validation::new(Algorithm::ES256);
        validation.validate_exp = false;
        validation.set_audience(&[APPLE_AUDIENCE]);
        let key = DecodingKey::from_ec_pem(TEST_PUBLIC_KEY.as_bytes()).unwrap();
        let decoded = decode::<Value>(&secret, &key, &validation).unwrap();
        assert_eq!(decoded.claims["iss"], "TEAMID1234");
        assert_eq!(decoded.claims["sub"], "com.example.app");
        assert_eq!(decoded.claims["aud"], json!([APPLE_AUDIENCE]));
        assert_eq!(decoded.claims["exp"], json!(FIXED_IAT + 3600));
        assert_eq!(decoded.claims["iat"], json!(FIXED_IAT));

        // The captured Go token covers the same signing input and claims, so it
        // verifies against the same key.
        let go_decoded = decode::<Value>(GO_TOKEN, &key, &validation).unwrap();
        assert_eq!(go_decoded.claims, decoded.claims);
    }

    /// Go's `encoding/json` HTML-escapes claim strings, which `serde_json` does
    /// not; the hand-written encoder must match Go byte for byte. `clientId` is
    /// free-form and `teamId`/`keyId` only have a length check, so these values
    /// are reachable through the API.
    #[test]
    fn claim_strings_use_go_encoding_json_escaping() {
        let secret = sign_at(
            "a<b&c>d \u{2028} \"q\" \\ \t\n",
            "TEAM<&>123",
            "KEYID<123>",
            TEST_PRIVATE_KEY,
            3600,
            FIXED_IAT,
        )
        .unwrap();
        let (signing_input, _) = secret.rsplit_once('.').unwrap();
        let (header, payload) = signing_input.split_once('.').unwrap();
        let decode = |part: &str| {
            String::from_utf8(
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(part)
                    .unwrap(),
            )
            .unwrap()
        };

        assert_eq!(
            decode(header),
            r#"{"alg":"ES256","kid":"KEYID\u003c123\u003e","typ":"JWT"}"#
        );
        assert_eq!(
            decode(payload),
            r#"{"iss":"TEAM\u003c\u0026\u003e123","sub":"a\u003cb\u0026c\u003ed \u2028 \"q\" \\ \t\n","aud":["https://appleid.apple.com"],"exp":1704168245,"iat":1704164645}"#
        );
    }

    /// D: only POST is registered for the Apple path; GET/HEAD fall through to
    /// the static file handler, other methods get the generic resource 404.
    #[tokio::test]
    async fn unsupported_methods_use_the_router_fallbacks_before_auth() {
        let (router, token) = test_app().await;
        let uri = "/api/settings/apple/generate-client-secret";

        for (method, expected) in [
            ("GET", Some("File not found.")),
            // Axum strips a HEAD response body; only the status is observable.
            ("HEAD", None),
            ("PUT", Some("The requested resource wasn't found.")),
            ("PATCH", Some("The requested resource wasn't found.")),
            ("DELETE", Some("The requested resource wasn't found.")),
        ] {
            let response = router
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method}");
            let value = body_json(response).await;
            if let Some(expected) = expected {
                assert_eq!(value["message"], expected, "{method}");
            }
        }

        // The registered method remains auth-gated.
        let (router, _token) = test_app().await;
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let _ = token;
    }
}
