// id: spec-auth-007
// pb_ref: OnRecordRequestVerificationRequest — apis/record_auth_verification_request.go:53
// design intent: requesting email verification fires the hook after the record
// was resolved by email and before the verification token/mail is produced. The
// default chain only mails (and arms PocketBase's 2 minute resend lock) when the
// record is still unverified; an already-verified record answers `204` without a
// mail. Unknown emails answer the same `204` and never reach the hook.
//
// 场景摘要：对未验证账号 POST /request-verification 断言 204 且 mailer 1 封；
// 对已验证账号断言 204 且 0 封（事件里 record.verified 已为 true）。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestVerificationRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{MailLog, capture_and_skip_mails, db_update, register_user};

/// Captures the identity and verified flag of every verification request.
struct VerificationRequestHook {
    log: Arc<Mutex<Vec<(String, bool)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-007",
    RecordRequestVerificationRequest,
    tags = ["users"]
)]
impl Hook<RecordRequestVerificationRequestEvent> for VerificationRequestHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordRequestVerificationRequestEvent>,
    ) -> Result<(), Error> {
        let event = ctx.event();
        let identity = event.identity.clone().unwrap_or_default();
        let verified = event
            .record
            .as_ref()
            .is_some_and(|record| record.get_bool("verified"));
        self.log
            .lock()
            .expect("verification request log")
            .push((identity, verified));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_007_request_verification_mails_only_an_unverified_record() {
    let mails: MailLog = Arc::default();
    let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let (mail_sink, seen_sink) = (Arc::clone(&mails), Arc::clone(&seen));
    let app = boot_with_app(move |app| {
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        verification_request_hook_with_instance_record_request_verification_request(
            app.hooks_mut(),
            VerificationRequestHook { log: seen_sink },
        );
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
    assert_eq!(reply.status, 204, "verification request: {}", reply.text());
    assert_eq!(mails.lock().expect("mail log").len(), 1, "one mail");
    {
        let captured = seen.lock().expect("verification request log");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0], ("verify@corpus.local".to_owned(), false));
    }

    // Verified records still reach the hook but the default callback skips the
    // mail (Go's `if !record.Verified()` branch inside the callback).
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
    assert_eq!(reply.status, 204, "verified request: {}", reply.text());
    assert_eq!(
        mails.lock().expect("mail log").len(),
        1,
        "a verified record gets no verification mail"
    );
    {
        let captured = seen.lock().expect("verification request log");
        assert_eq!(captured.len(), 2, "a verified record still fires the hook");
        assert_eq!(captured[1], ("verify@corpus.local".to_owned(), true));
    }

    // Unknown email: same 204, no mail, no hook.
    let reply = post_json(
        &app,
        "/api/collections/users/request-verification",
        json!({ "email": "missing@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "unknown email: {}", reply.text());
    assert_eq!(mails.lock().expect("mail log").len(), 1);
    assert_eq!(
        seen.lock().expect("verification request log").len(),
        2,
        "the hook needs a resolved record"
    );
}
