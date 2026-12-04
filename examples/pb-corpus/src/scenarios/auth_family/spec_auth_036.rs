// id: spec-platform-auth-014
// pb_ref: POST /api/collections/{collection}/confirm-email-change — apis/record_auth_email_change_confirm.go:11
// design intent: verifies the `emailChange` JWT (signature, expiry and the
// uniqueness of the target address), requires the account password, swaps
// `email`, sets `verified` and rotates `tokenKey` (so every pre-change token
// stops authenticating) in one write, answering `204`. Another account taking
// the target address after the token was issued makes the confirmation fail
// with `400`; an expired token is `400` as well.
//
// 场景摘要：Consume the mail token → 204 and record.email equals newEmail; the
// old token then fails refresh (tokenKey rotated); another user takes the email
// first → 400; expired token → 400.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{
    TokenLog, capture_email_change_tokens, configure_users, db_text, login_token,
    post_json_authorized, register_user,
};

#[tokio::test]
async fn spec_auth_036_confirm_email_change_swaps_the_address_and_rotates_the_session() {
    let tokens: TokenLog = Arc::default();
    let token_sink = Arc::clone(&tokens);
    let app = boot_with(move |hooks| {
        capture_email_change_tokens(hooks, token_sink);
    })
    .await;

    // -- an account that takes the target address first --------------------
    let blocked = register_user(&app, "users", "blocked@corpus.local", "secret123").await;
    let blocked_id = blocked["id"]
        .as_str()
        .expect("registered user id")
        .to_owned();
    let blocked_auth = login_token(&app, "users", "blocked@corpus.local", "secret123").await;
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "target@corpus.local" }),
        &blocked_auth,
    )
    .await;
    assert_eq!(reply.status, 204, "blocked request: {}", reply.text());
    let blocked_token = tokens
        .lock()
        .expect("email change token log")
        .last()
        .expect("the blocked change mail carried a token")
        .clone();
    // Someone else registers the target address before the confirmation.
    register_user(&app, "users", "target@corpus.local", "secret123").await;
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-email-change",
        json!({ "token": blocked_token, "password": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, 400, "taken target: {}", reply.text());
    assert_eq!(
        reply.json()["data"]["token"]["code"],
        json!("validation_invalid_token_email")
    );
    assert_eq!(
        db_text(&app, "SELECT email FROM users WHERE id = ?1", &blocked_id).await,
        "blocked@corpus.local",
        "the failed confirmation keeps the old address"
    );

    // -- a successful confirmation ------------------------------------------
    let user = register_user(&app, "users", "swap@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let old_auth = login_token(&app, "users", "swap@corpus.local", "secret123").await;
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "swapped@corpus.local" }),
        &old_auth,
    )
    .await;
    assert_eq!(reply.status, 204, "swap request: {}", reply.text());
    let swap_token = tokens
        .lock()
        .expect("email change token log")
        .last()
        .expect("the swap change mail carried a token")
        .clone();
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-email-change",
        json!({ "token": swap_token, "password": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, 204, "swap confirm: {}", reply.text());
    assert_eq!(
        db_text(&app, "SELECT email FROM users WHERE id = ?1", &user_id).await,
        "swapped@corpus.local"
    );
    assert_eq!(
        db_text(&app, "SELECT verified FROM users WHERE id = ?1", &user_id).await,
        "1"
    );

    // The old auth token was invalidated by the tokenKey rotation.
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/auth-refresh",
        json!({}),
        &old_auth,
    )
    .await;
    assert_eq!(
        reply.status,
        401,
        "the pre-change token no longer refreshes: {}",
        reply.text()
    );

    // -- an expired confirmation token --------------------------------------
    let late = register_user(&app, "users", "late@corpus.local", "secret123").await;
    let late_id = late["id"].as_str().expect("registered user id").to_owned();
    // The login token keeps its normal lifetime; only the confirmation token is
    // shortened so the expiry branch can be observed quickly.
    let late_auth = login_token(&app, "users", "late@corpus.local", "secret123").await;
    configure_users(&app, |options| options.email_change_token.duration = 1).await;
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "too-late@corpus.local" }),
        &late_auth,
    )
    .await;
    assert_eq!(reply.status, 204, "late request: {}", reply.text());
    let late_token = tokens
        .lock()
        .expect("email change token log")
        .last()
        .expect("the late change mail carried a token")
        .clone();
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-email-change",
        json!({ "token": late_token, "password": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, 400, "expired token: {}", reply.text());
    assert_eq!(
        reply.json()["data"]["token"]["code"],
        json!("validation_invalid_token")
    );
    assert_eq!(
        db_text(&app, "SELECT email FROM users WHERE id = ?1", &late_id).await,
        "late@corpus.local"
    );
    assert_eq!(tokens.lock().expect("email change token log").len(), 3);
}
