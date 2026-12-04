// id: spec-auth-017
// pb_ref: OnRecordConfirmVerificationRequest — apis/record_auth_verification_confirm.go:44
// design intent: confirming an already-verified account is idempotent. The hook
// still fires (the token was valid) but the default callback checks the stored
// `verified` flag and skips `SetVerified`/Save, so no second write happens; the
// resend lock is irrelevant here and the endpoint answers `204` again.
//
// 场景摘要：对已 verified 的记录用合法 token POST /confirm-verification 两次，
// 断言两次都 204、第二次 on_model_update/on_record_update 0 次（没有重复保存）。
//
// Deviation: Ferrobase's confirmation writes through the raw auth-record UPDATE
// (it rotates `tokenKey` and clears pending OTPs in one transaction), so the
// model/record `update` hooks are not the confirmation's write path for either
// call. The scenario pins the observable consequence instead: the second confirm
// answers `204` and leaves the stored `updated` timestamp untouched.

use std::sync::Arc;

use serde_json::json;

use crate::{boot_with, post_json};

use super::{TokenLog, capture_verification_tokens, db_text, register_user};

#[tokio::test]
async fn spec_auth_017_confirm_verification_is_idempotent_for_a_verified_record() {
    let tokens: TokenLog = Arc::default();
    let token_sink = Arc::clone(&tokens);
    let app = boot_with(move |hooks| {
        capture_verification_tokens(hooks, token_sink);
    })
    .await;
    let user = register_user(&app, "users", "idem@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    let reply = post_json(
        &app,
        "/api/collections/users/request-verification",
        json!({ "email": "idem@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "verification request: {}", reply.text());
    let token = tokens
        .lock()
        .expect("verification token log")
        .first()
        .expect("the verification mail carried a token")
        .clone();

    let reply = post_json(
        &app,
        "/api/collections/users/confirm-verification",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(reply.status, 204, "first confirm: {}", reply.text());
    assert_eq!(
        db_text(&app, "SELECT verified FROM users WHERE id = ?1", &user_id).await,
        "1"
    );
    let updated_after_first =
        db_text(&app, "SELECT updated FROM users WHERE id = ?1", &user_id).await;

    // Second confirm: same token, still valid (password auth stays enabled, so
    // the first confirm did not rotate `tokenKey`), and idempotent.
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-verification",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "second confirm must stay idempotent: {}",
        reply.text()
    );
    assert_eq!(
        db_text(&app, "SELECT verified FROM users WHERE id = ?1", &user_id).await,
        "1"
    );
    assert_eq!(
        db_text(&app, "SELECT updated FROM users WHERE id = ?1", &user_id).await,
        updated_after_first,
        "an already-verified record is not saved again"
    );
    assert_eq!(
        tokens.lock().expect("verification token log").len(),
        1,
        "confirmation does not send mail"
    );
}
