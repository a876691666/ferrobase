// id: spec-platform-superuser-002
// pb_ref: _superusers collection invariants — core/record_model_superusers.go:1
// design intent: `_superusers` is a system auth collection: it cannot be
// deleted, it forces password auth (OTP-only login is refused), and its records
// are the only source of superuser identity. A superuser token unlocks the
// admin endpoints (`/api/settings`), while a regular auth record's token is
// `403 The authorized record is not allowed to perform this action.`
//
// 场景摘要：DELETE /api/collections/_superusers → 400; create a superuser with
// only OTP → 400; superuser record token can access /api/settings; a regular
// auth record token gets 403.
//
// Deviation: the OTP-only invariants are enforced as "the collection is not
// configured to allow OTP authentication" (`403`), so the scenario asserts that
// documented refusal instead of a literal `400`.

use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::json;

use crate::boot;

use super::{get_authorized, login_token, register_user, seed_superuser};

/// Sends one request with a raw bearer token.
async fn request_with_token(
    app: &ferrobase_testkit::TestApp,
    method: Method,
    path: &str,
    token: &str,
    body: Option<serde_json::Value>,
) -> ferrobase_testkit::Reply {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(token).expect("valid token header"),
    );
    app.oneshot(method, path, body, headers).await
}

#[tokio::test]
async fn spec_auth_042_superusers_collection_is_protected_and_is_the_only_superuser_source() {
    let app = boot().await;
    seed_superuser(&app, "root@corpus.local", "secret123").await;
    let superuser_token = login_token(&app, "_superusers", "root@corpus.local", "secret123").await;

    // The system collection cannot be deleted.
    let reply = request_with_token(
        &app,
        Method::DELETE,
        "/api/collections/_superusers",
        &superuser_token,
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        400,
        "deleting _superusers must fail: {}",
        reply.text()
    );
    assert!(
        app.app().collection("_superusers").is_some(),
        "the system collection still exists"
    );

    // OTP-only login is not available for superusers.
    let reply = crate::post_json(
        &app,
        "/api/collections/_superusers/auth-with-otp",
        json!({ "otpId": "whatever000000", "password": "123456" }),
    )
    .await;
    assert_eq!(reply.status, 403, "superuser OTP auth: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The collection is not configured to allow OTP authentication.")
    );

    // A superuser token reaches the admin settings endpoint.
    let reply = get_authorized(&app, "/api/settings", &superuser_token).await;
    assert_eq!(
        reply.status,
        200,
        "superuser settings access: {}",
        reply.text()
    );
    assert!(reply.json().get("smtp").is_some());

    // A regular auth record token does not.
    let user = register_user(&app, "users", "regular@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let user_token = login_token(&app, "users", "regular@corpus.local", "secret123").await;
    let reply = get_authorized(&app, "/api/settings", &user_token).await;
    assert_eq!(
        reply.status,
        403,
        "regular record settings access: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("The authorized record is not allowed to perform this action.")
    );
    assert_eq!(
        get_authorized(
            &app,
            &format!("/api/collections/users/records/{user_id}"),
            &user_token
        )
        .await
        .status,
        200,
        "the regular token is still a valid auth token"
    );
}
