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
use ferrobase_core::App;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;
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

    match sign(client_id, team_id, key_id, private_key, duration) {
        Ok(secret) => Json(json!({ "secret": secret })).into_response(),
        Err(error) => ApiError::bad_request(format!(
            "Failed to generate client secret. Raw error: \n{error}"
        ))
        .into_response(),
    }
}

fn sign(
    client_id: String,
    team_id: String,
    key_id: String,
    private_key: String,
    duration: i64,
) -> Result<String, String> {
    let key = match EncodingKey::from_ec_pem(private_key.trim().as_bytes()) {
        Ok(key) => key,
        Err(error) => {
            // Go wraps `jwt.ParseECPrivateKeyFromPEM`: a missing PEM block is
            // jwt's `ErrKeyMustBePEMEncoded`, a malformed key surfaces the raw
            // `encoding/asn1` error from `x509.ParsePKCS8PrivateKey`.
            return Err(match pem_der(&private_key) {
                Some(der) => go_pkcs8_error(&der).unwrap_or_else(|| error.to_string()),
                None => "invalid key: Key must be a PEM encoded PKCS1 or PKCS8 key".to_owned(),
            });
        }
    };

    let now = chrono::Utc::now().timestamp();
    let claims = AppleClaims {
        aud: [APPLE_AUDIENCE],
        sub: client_id,
        iss: team_id,
        iat: now,
        exp: now + duration,
    };

    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(key_id);
    header.typ = Some("JWT".to_owned());

    jsonwebtoken::encode(&header, &claims, &key).map_err(|error| error.to_string())
}

#[derive(Debug, Serialize)]
struct AppleClaims<'a> {
    aud: [&'a str; 1],
    sub: String,
    iss: String,
    iat: i64,
    exp: i64,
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
