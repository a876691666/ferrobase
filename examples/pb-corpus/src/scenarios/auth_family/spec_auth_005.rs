// id: spec-auth-005
// pb_ref: OnRecordRequestPasswordResetRequest — apis/record_auth_password_reset_request.go:53
// design intent: requesting a password reset fires the hook after the record
// was resolved by email (the identity is on the event) and before the signed
// reset token/mail is produced. The default chain mails the reset link and arms
// PocketBase's 2 minute resend lock. Unknown emails answer the same `204` with
// no mail (enumeration protection) and never reach the hook.
//
// 场景摘要：对已存在邮箱 POST /request-password-reset 断言 204 且 mailer 收到
// 1 封；2 分钟内再请求断言仍 204 但 mailer 不增加（重发锁）；对不存在邮箱断言
// 204 且 0 封（防枚举）。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestPasswordResetRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{MailLog, capture_and_skip_mails, register_user};

/// Captures the identity of every reset request that resolved a record.
struct PasswordResetRequestHook {
    log: Arc<Mutex<Vec<(String, String)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-005",
    RecordRequestPasswordResetRequest,
    tags = ["users"]
)]
impl Hook<RecordRequestPasswordResetRequestEvent> for PasswordResetRequestHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordRequestPasswordResetRequestEvent>,
    ) -> Result<(), Error> {
        let event = ctx.event();
        let identity = event.identity.clone().unwrap_or_default();
        let record_email = event
            .record
            .as_ref()
            .map(|record| record.get_str("email"))
            .unwrap_or_default();
        self.log
            .lock()
            .expect("reset request log")
            .push((identity, record_email));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_005_request_password_reset_mails_once_and_arms_the_resend_lock() {
    let mails: MailLog = Arc::default();
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let (mail_sink, seen_sink) = (Arc::clone(&mails), Arc::clone(&seen));
    let app = boot_with_app(move |app| {
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        password_reset_request_hook_with_instance_record_request_password_reset_request(
            app.hooks_mut(),
            PasswordResetRequestHook { log: seen_sink },
        );
    })
    .await;
    register_user(&app, "users", "reset@corpus.local", "secret123").await;

    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "reset@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "reset request: {}", reply.text());
    assert_eq!(mails.lock().expect("mail log").len(), 1, "one reset mail");
    {
        let captured = seen.lock().expect("reset request log");
        assert_eq!(captured.len(), 1, "the hook fired for the known email");
        assert_eq!(captured[0].0, "reset@corpus.local");
        assert_eq!(captured[0].1, "reset@corpus.local");
    }

    // PocketBase's resend lock: the second request inside the 2 minute window
    // answers 204 but sends nothing and does not reach the hook.
    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "reset@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "locked reset request: {}", reply.text());
    assert_eq!(
        mails.lock().expect("mail log").len(),
        1,
        "the resend lock suppresses the second mail"
    );
    assert_eq!(
        seen.lock().expect("reset request log").len(),
        1,
        "the locked request is answered before the hook"
    );

    // An unknown email is answered 204 with no mail and never reaches the hook.
    let reply = post_json(
        &app,
        "/api/collections/users/request-password-reset",
        json!({ "email": "missing@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "unknown email: {}", reply.text());
    assert_eq!(
        mails.lock().expect("mail log").len(),
        1,
        "an unknown email must not be mailed"
    );
    assert_eq!(
        seen.lock().expect("reset request log").len(),
        1,
        "the hook only fires once a record was resolved"
    );
}
