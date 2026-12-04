// id: spec-platform-auth-004
// pb_ref: POST /api/collections/{collection}/auth-refresh — apis/record_auth_refresh.go:9
// design intent: exchanges a still-valid auth token for a fresh token and the
// record. The token must be a record-auth token of the addressed collection and
// the record must still satisfy the collection `authRule`; a missing token is
// `401 The request requires valid record authorization token.`, a token from
// another collection is `403`, and a non-record token (the file token issued by
// `POST /api/files/token`) is rejected because it never loads as a record auth
// context.
//
// 场景摘要：POST with a fresh password-auth token and empty body → 200
// {token,record} where token differs; POST without Authorization → 401; POST
// with a file token → 401/403; body {} only.

use serde_json::json;

use crate::{boot, post_json};

use super::{get_authorized, jwt_claims, login_token, post_json_authorized, register_user};

#[tokio::test]
async fn spec_auth_026_auth_refresh_renews_only_a_same_collection_record_token() {
    let app = boot().await;
    let user = register_user(&app, "users", "refresh@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let token = login_token(&app, "users", "refresh@corpus.local", "secret123").await;

    // The JWT payload has second precision: wait so the renewed token differs.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/auth-refresh",
        json!({}),
        &token,
    )
    .await;
    assert_eq!(reply.status, 200, "refresh: {}", reply.text());
    let body = reply.json();
    let renewed = body["token"].as_str().expect("renewed token");
    assert_ne!(renewed, token, "the refresh re-signs the token");
    assert_eq!(body["record"]["id"], json!(user_id));
    assert_eq!(body["record"]["email"], json!("refresh@corpus.local"));
    assert_eq!(jwt_claims(renewed)["id"], json!(user_id));

    // No token: rejected by RequireSameCollectionContextAuth.
    let reply = post_json(&app, "/api/collections/users/auth-refresh", json!({})).await;
    assert_eq!(reply.status, 401, "no token: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The request requires valid record authorization token.")
    );

    // A file token is a signed token, but not a record-auth context.
    let reply = post_json_authorized(&app, "/api/files/token", json!({}), &token).await;
    assert_eq!(reply.status, 200, "file token: {}", reply.text());
    let file_token = reply.json()["token"]
        .as_str()
        .expect("files/token answers a token")
        .to_owned();
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/auth-refresh",
        json!({}),
        &file_token,
    )
    .await;
    assert!(
        reply.status == 401 || reply.status == 403,
        "a file token cannot refresh an auth session: {} {}",
        reply.status,
        reply.text()
    );

    // The renewed token still authenticates normal record reads.
    let reply = get_authorized(
        &app,
        &format!("/api/collections/users/records/{user_id}"),
        renewed,
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "the renewed token is a valid auth token: {}",
        reply.text()
    );
    assert_eq!(reply.json()["id"], json!(user_id));
}
