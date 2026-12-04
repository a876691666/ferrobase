// id: spec-auth-014
// pb_ref: OnRecordAuthRequest — apis/record_helpers.go:71 (refresh path)
// design intent: `auth-refresh` reuses the shared auth exit. The default chain
// reads the token's `refreshable` claim: an impersonation token is static
// (`refreshable: false`), so the refresh skips re-signing and returns the very
// token the client sent, while a normal login token is renewed. The hook is
// still fired for both, because it is the shared exit rather than a
// password-specific step.
//
// 场景摘要：先用 impersonate（refreshable=false 的 token）POST /auth-refresh，
// 断言 200 且返回的 token 与请求 token 逐字相同；再换普通登录 token 断言返回的
// token 不同（已重签）。

use serde_json::json;

use crate::boot;

use super::{jwt_claims, login_token, post_json_authorized, register_user, seed_superuser};

#[tokio::test]
async fn spec_auth_014_refresh_keeps_a_static_impersonation_token() {
    let app = boot().await;
    seed_superuser(&app, "root@corpus.local", "secret123").await;
    let superuser_token = login_token(&app, "_superusers", "root@corpus.local", "secret123").await;
    let user = register_user(&app, "users", "impersonated@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    let reply = post_json_authorized(
        &app,
        &format!("/api/collections/users/impersonate/{user_id}"),
        json!({ "duration": 3600 }),
        &superuser_token,
    )
    .await;
    assert_eq!(reply.status, 200, "impersonate: {}", reply.text());
    let impersonation = reply.json();
    let static_token = impersonation["token"]
        .as_str()
        .expect("impersonation answers a token")
        .to_owned();
    let claims = jwt_claims(&static_token);
    assert_eq!(claims["id"], json!(user_id));
    assert_eq!(
        claims["refreshable"],
        json!(false),
        "an impersonation token is static"
    );

    let reply = post_json_authorized(
        &app,
        "/api/collections/users/auth-refresh",
        json!({}),
        &static_token,
    )
    .await;
    assert_eq!(reply.status, 200, "static refresh: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["token"],
        json!(static_token),
        "a non-refreshable token is returned verbatim"
    );
    assert_eq!(body["record"]["id"], json!(user_id));

    // A normal login token is renewed.
    let normal = login_token(&app, "users", "impersonated@corpus.local", "secret123").await;
    assert_eq!(jwt_claims(&normal)["refreshable"], json!(true));
    // The JWT payload has second precision: wait so the renewed token differs.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/auth-refresh",
        json!({}),
        &normal,
    )
    .await;
    assert_eq!(reply.status, 200, "normal refresh: {}", reply.text());
    let renewed = reply.json()["token"]
        .as_str()
        .expect("refreshed token")
        .to_owned();
    assert_ne!(
        renewed, normal,
        "a refreshable token is re-signed by the refresh"
    );
    assert_eq!(jwt_claims(&renewed)["id"], json!(user_id));
}
