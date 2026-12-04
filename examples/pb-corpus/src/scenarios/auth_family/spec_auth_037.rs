// id: spec-platform-auth-015
// pb_ref: POST /api/collections/{collection}/impersonate/{id} — apis/record_auth_impersonate.go:12
// design intent: a superuser can mint a static auth token for another record of
// the addressed auth collection without that record's password. `duration`
// defaults to the collection's auth-token duration (or 432000 seconds); the
// token is deliberately **not** refreshable (`refreshable: false`), is usable as
// a normal auth token for its record, and the caller must be a superuser (a
// guest is `401`, a regular auth record is `403`). The collection authRule is
// still enforced, while MFA is skipped because the auth method is empty.
//
// 场景摘要：Superuser POST impersonate/{id} with body `{duration:3600}` → 200
// `{token,record}`; the token is a static auth token (not refreshable) usable as
// the target; guest → 401; negative duration → 400 validation error.

use serde_json::json;

use crate::{boot, post_json};

use super::{
    get_authorized, jwt_claims, login_token, post_json_authorized, register_user, seed_superuser,
};

#[tokio::test]
async fn spec_auth_037_impersonation_mints_a_static_token_for_a_superuser() {
    let app = boot().await;
    seed_superuser(&app, "root@corpus.local", "secret123").await;
    let superuser_token = login_token(&app, "_superusers", "root@corpus.local", "secret123").await;
    let user = register_user(&app, "users", "target@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let path = format!("/api/collections/users/impersonate/{user_id}");

    // A guest cannot impersonate.
    let reply = post_json(&app, &path, json!({ "duration": 3600 })).await;
    assert_eq!(reply.status, 401, "guest: {}", reply.text());

    // A regular auth record cannot impersonate either.
    let user_token = login_token(&app, "users", "target@corpus.local", "secret123").await;
    let reply = post_json_authorized(&app, &path, json!({ "duration": 3600 }), &user_token).await;
    assert_eq!(reply.status, 403, "regular user: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The authorized record is not allowed to perform this action.")
    );

    // Go's `validation.Min(0)` on the duration field.
    let reply =
        post_json_authorized(&app, &path, json!({ "duration": -1 }), &superuser_token).await;
    assert_eq!(reply.status, 400, "negative duration: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("An error occurred while validating the submitted data.")
    );
    assert_eq!(
        reply.json()["data"]["duration"]["code"],
        json!("validation_min_greater_equal_than_required")
    );

    // The happy path.
    let reply =
        post_json_authorized(&app, &path, json!({ "duration": 3600 }), &superuser_token).await;
    assert_eq!(reply.status, 200, "impersonate: {}", reply.text());
    let body = reply.json();
    let impersonation = body["token"].as_str().expect("impersonation token");
    let claims = jwt_claims(impersonation);
    assert_eq!(claims["type"], json!("auth"));
    assert_eq!(claims["id"], json!(user_id));
    assert_eq!(
        claims["refreshable"],
        json!(false),
        "an impersonation token is static"
    );
    assert_eq!(body["record"]["id"], json!(user_id));

    // It is a usable auth token for the target record.
    let reply = get_authorized(
        &app,
        &format!("/api/collections/users/records/{user_id}"),
        impersonation,
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "the static token authenticates the target: {}",
        reply.text()
    );
    assert_eq!(reply.json()["id"], json!(user_id));
}
