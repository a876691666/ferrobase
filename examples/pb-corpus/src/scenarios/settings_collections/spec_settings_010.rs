// id: spec-platform-settings-010
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/settings.go#L122-L122
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/settings.go:122
// go: `POST /api/settings/apple/generate-client-secret` validates
//     `{clientId, teamId (10), keyId (10), privateKey (PEM), duration (1..) }`
//     and exchanges them for an ES256-signed Apple client secret: header
//     `{"alg":"ES256","kid":<keyId>,"typ":"JWT"}`, claims
//     `{"iss":<teamId>,"sub":<clientId>,"aud":["https://appleid.apple.com"],
//     "exp","iat"}`. A malformed form answers `400` with the field under
//     `data`; a key that cannot be parsed answers `400` with the raw ASN.1
//     error appended.
//
// Design intent: this endpoint saves an operator from hand-signing the Apple
// client secret. The scenario checks the JOSE shape (header and the Go claim
// order) without needing the Apple keys, plus the two validation paths that a
// mistyped form hits.

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::APPLE_PRIVATE_KEY;

/// The deterministic base64url header emitted for `kid = KEYID12345`.
const ES256_HEADER: &str = "eyJhbGciOiJFUzI1NiIsImtpZCI6IktFWUlEMTIzNDUiLCJ0eXAiOiJKV1QifQ";
/// Base64url prefix of the claims in Go's `RegisteredClaims` field order.
const CLAIMS_PREFIX: &str = "eyJpc3MiOiJURUFNSUQxMjM0Iiwic3ViIjoiY29tLmV4YW1wbGUuYXBwIiwiYXVkIjpbImh0dHBzOi8vYXBwbGVpZC5hcHBsZS5jb20iXSwiZXhwIjox";

#[tokio::test]
async fn spec_platform_settings_010() {
    let corpus = Corpus::boot(|_| {}).await;

    // The endpoint is superuser-only.
    let reply = crate::post_json(
        &corpus.app,
        "/api/settings/apple/generate-client-secret",
        json!({}),
    )
    .await;
    assert_eq!(reply.status, 401, "guest apple secret: {}", reply.text());

    // A valid form produces a three-segment ES256 JWT.
    let reply = corpus
        .post(
            "/api/settings/apple/generate-client-secret",
            json!({
                "clientId": "com.example.app",
                "teamId": "TEAMID1234",
                "keyId": "KEYID12345",
                "privateKey": APPLE_PRIVATE_KEY,
                "duration": 3600,
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "apple secret: {}", reply.text());
    let secret = reply.json()["secret"]
        .as_str()
        .expect("the response carries the signed secret")
        .to_owned();
    let parts: Vec<&str> = secret.split('.').collect();
    assert_eq!(parts.len(), 3, "a JWT has three segments: {secret}");
    assert_eq!(
        parts[0], ES256_HEADER,
        "the JOSE header is Go byte-identical"
    );
    assert!(
        parts[1].starts_with(CLAIMS_PREFIX),
        "the claims keep Go's iss/sub/aud/exp order: {}",
        parts[1]
    );
    assert!(!parts[2].is_empty(), "the signature segment is present");

    // A value that is not a PEM private key fails `privateKey` validation.
    let reply = corpus
        .post(
            "/api/settings/apple/generate-client-secret",
            json!({
                "clientId": "com.example.app",
                "teamId": "TEAMID1234",
                "keyId": "KEYID12345",
                "privateKey": "not a key",
                "duration": 3600,
            }),
        )
        .await;
    assert_eq!(reply.status, 400, "invalid private key: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["privateKey"],
        json!({"code": "validation_match_invalid", "message": "Must be in a valid format."}),
        "{body}"
    );

    // A zero duration is a required-field error, not a silent default.
    let reply = corpus
        .post(
            "/api/settings/apple/generate-client-secret",
            json!({
                "clientId": "com.example.app",
                "teamId": "TEAMID1234",
                "keyId": "KEYID12345",
                "privateKey": APPLE_PRIVATE_KEY,
                "duration": 0,
            }),
        )
        .await;
    assert_eq!(reply.status, 400, "zero duration: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["duration"],
        json!({"code": "validation_required", "message": "Cannot be blank."}),
        "{body}"
    );
}
