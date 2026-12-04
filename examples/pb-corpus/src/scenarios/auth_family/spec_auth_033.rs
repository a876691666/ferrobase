// id: spec-platform-auth-011
// pb_ref: POST /api/collections/{collection}/request-verification — apis/record_auth_verification_request.go:16
// design intent: for an unverified record the endpoint creates a short-lived
// `verification` JWT, renders the collection's verification template with
// `{TOKEN}` and answers `204`; an already-verified record also answers `204`
// without a mail. Unknown emails are indistinguishable (`204`, no mail). The
// `_superusers` collection is a special case: its records are always verified,
// so the endpoint refuses with `400 All superusers are verified by default.`
//
// 场景摘要：Auth collection with verificationTemplate; POST `{email}` → 204 and
// one mail; already-verified record → 204 with no mail; superusers collection
// → 400.

use std::sync::Arc;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{
    TokenLog, capture_verification_tokens, db_update, jwt_claims, register_user, seed_superuser,
};

#[tokio::test]
async fn spec_auth_033_request_verification_mails_only_unverified_accounts() {
    let tokens: TokenLog = Arc::default();
    let token_sink = Arc::clone(&tokens);
    let app = boot_with(move |hooks| {
        capture_verification_tokens(hooks, token_sink);
    })
    .await;
    let user = register_user(&app, "users", "verify@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    let reply = post_json(
        &app,
        "/api/collections/users/request-verification",
        json!({ "email": "verify@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "unverified account: {}", reply.text());
    let token = tokens
        .lock()
        .expect("verification token log")
        .first()
        .expect("the verification mail carried a token")
        .clone();
    let claims = jwt_claims(&token);
    assert_eq!(claims["type"], json!("verification"));
    assert_eq!(claims["id"], json!(user_id));
    assert_eq!(claims["email"], json!("verify@corpus.local"));
    assert_eq!(
        tokens.lock().expect("verification token log").len(),
        1,
        "the unverified account was mailed one token"
    );

    // Verified account: 204 without a mail.
    db_update(
        &app,
        "UPDATE users SET verified = 1 WHERE id = ?1",
        &user_id,
    )
    .await;
    let reply = post_json(
        &app,
        "/api/collections/users/request-verification",
        json!({ "email": "verify@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "verified account: {}", reply.text());
    assert_eq!(
        tokens.lock().expect("verification token log").len(),
        1,
        "a verified account gets no verification mail"
    );

    // Unknown email: same 204, no mail.
    let reply = post_json(
        &app,
        "/api/collections/users/request-verification",
        json!({ "email": "missing@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "unknown email: {}", reply.text());

    // The superusers collection is always verified.
    seed_superuser(&app, "root@corpus.local", "secret123").await;
    let reply = post_json(
        &app,
        "/api/collections/_superusers/request-verification",
        json!({ "email": "root@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 400, "superusers request: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("All superusers are verified by default.")
    );
}
