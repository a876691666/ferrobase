// id: spec-auth-008
// pb_ref: OnRecordConfirmVerificationRequest — apis/record_auth_verification_confirm.go:44
// design intent: confirming a verification fires the hook after the token was
// validated and before `verified` is written. The default chain only saves when
// the stored record is still unverified; when the collection has password auth
// disabled it also sets a random password + rotates `tokenKey` before marking
// the record verified, so an account created through an external/OTP flow
// cannot later be pre-hijacked by claiming the email.
//
// 场景摘要：用合法 token POST /confirm-verification 断言 204 且记录
// verified==true；对 password auth 关闭的 collection 断言验证后 password 字段
// 被置为随机值（不再是空）。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordConfirmVerificationRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    MailLog, TokenLog, capture_and_skip_mails, capture_verification_tokens, configure_users,
    db_text, register_user,
};

/// Captures the confirmation token and pre-write verified flag.
struct ConfirmVerificationHook {
    log: Arc<Mutex<Vec<(String, bool)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-008",
    RecordConfirmVerificationRequest,
    tags = ["users"]
)]
impl Hook<RecordConfirmVerificationRequestEvent> for ConfirmVerificationHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordConfirmVerificationRequestEvent>,
    ) -> Result<(), Error> {
        let event = ctx.event();
        let token = event.token.clone().unwrap_or_default();
        let verified = event
            .record
            .as_ref()
            .is_some_and(|record| record.get_bool("verified"));
        self.log
            .lock()
            .expect("confirm verification log")
            .push((token, verified));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_008_confirm_verification_verifies_and_rotates_the_password_when_closed() {
    let tokens: TokenLog = Arc::default();
    let mails: MailLog = Arc::default();
    let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let (token_sink, mail_sink, seen_sink) =
        (Arc::clone(&tokens), Arc::clone(&mails), Arc::clone(&seen));
    let app = boot_with_app(move |app| {
        capture_verification_tokens(app.hooks_mut(), token_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        confirm_verification_hook_with_instance_record_confirm_verification_request(
            app.hooks_mut(),
            ConfirmVerificationHook { log: seen_sink },
        );
    })
    .await;

    // -- password auth enabled: verify only, keep the hash -----------------
    let user = register_user(&app, "users", "open@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let hash_before = db_text(
        &app,
        "SELECT password FROM users WHERE email = ?1",
        "open@corpus.local",
    )
    .await;
    let reply = post_json(
        &app,
        "/api/collections/users/request-verification",
        json!({ "email": "open@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "request verification: {}", reply.text());
    let token = tokens
        .lock()
        .expect("verification token log")
        .last()
        .expect("the verification mail carried a token")
        .clone();
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-verification",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(reply.status, 204, "confirm verification: {}", reply.text());
    assert_eq!(
        db_text(&app, "SELECT verified FROM users WHERE id = ?1", &user_id).await,
        "1",
        "the record is marked verified"
    );
    assert_eq!(
        db_text(&app, "SELECT password FROM users WHERE id = ?1", &user_id).await,
        hash_before,
        "with password auth enabled the confirmed password stays usable"
    );
    {
        let captured = seen.lock().expect("confirm verification log");
        assert_eq!(captured.len(), 1, "the hook fires once");
        assert_eq!(captured[0].0, token);
        assert!(!captured[0].1, "the record was unverified");
    }

    // -- password auth disabled: verification installs a random password --
    let user = register_user(&app, "users", "closed@corpus.local", "secret123").await;
    let closed_id = user["id"].as_str().expect("registered user id").to_owned();
    let hash_before = db_text(&app, "SELECT password FROM users WHERE id = ?1", &closed_id).await;
    let reply = post_json(
        &app,
        "/api/collections/users/request-verification",
        json!({ "email": "closed@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "second request: {}", reply.text());
    let token = tokens
        .lock()
        .expect("verification token log")
        .last()
        .expect("the second verification token")
        .clone();
    configure_users(&app, |options| options.password_auth.enabled = false).await;

    let reply = post_json(
        &app,
        "/api/collections/users/confirm-verification",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "confirm with password auth disabled: {}",
        reply.text()
    );
    assert_eq!(
        db_text(&app, "SELECT verified FROM users WHERE id = ?1", &closed_id).await,
        "1"
    );
    let hash_after = db_text(&app, "SELECT password FROM users WHERE id = ?1", &closed_id).await;
    assert_ne!(
        hash_after, hash_before,
        "verification replaces the password when password auth is disabled"
    );
    assert!(
        hash_after.starts_with("$2"),
        "the replacement is a fresh bcrypt hash, got {hash_after:?}"
    );
}
