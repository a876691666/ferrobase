// id: spec-auth-002
// pb_ref: OnRecordAuthWithPasswordRequest — apis/record_auth_with_password.go:86
// design intent: the password-auth request hook fires after the identity lookup
// (the record may be absent) and before the credential comparison, so a handler
// sees the plaintext identity/password the client submitted and may reject the
// attempt (a handler error aborts the flow) or replace the record/password the
// default then verifies. A rejected pair answers PocketBase's generic
// `400 Failed to authenticate.` envelope with the `invalid login credentials`
// raw payload, never disclosing whether the identity exists.
//
// 场景摘要：绑 hook 断言 event.identity/event.password 是明文提交值；POST 正确
// 密码断言 200 + token；POST 错误密码断言 400 且错误消息是
// "Failed to authenticate."（不泄露用户是否存在）。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithPasswordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;

use super::{login, register_user};

/// One observed password-auth attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PasswordAttempt {
    identity: String,
    password: String,
    record_email: Option<String>,
}

/// Captures the plaintext credentials before the comparison.
struct PlaintextCredentialHook {
    log: Arc<Mutex<Vec<PasswordAttempt>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-002",
    RecordAuthWithPasswordRequest,
    tags = ["users"]
)]
impl Hook<RecordAuthWithPasswordRequestEvent> for PlaintextCredentialHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordAuthWithPasswordRequestEvent>,
    ) -> Result<(), Error> {
        let event = ctx.event();
        let attempt = PasswordAttempt {
            identity: event.identity.clone().unwrap_or_default(),
            password: event.password.clone().unwrap_or_default(),
            record_email: event.record.as_ref().map(|record| record.get_str("email")),
        };
        self.log.lock().expect("password attempt log").push(attempt);
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_002_with_password_hook_observes_the_plaintext_credentials() {
    let seen: Arc<Mutex<Vec<PasswordAttempt>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        plaintext_credential_hook_with_instance_record_auth_with_password_request(
            app.hooks_mut(),
            PlaintextCredentialHook { log: sink },
        );
    })
    .await;
    let user = register_user(&app, "users", "pw@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();

    let reply = login(&app, "users", "pw@corpus.local", "secret123").await;
    assert_eq!(reply.status, 200, "correct password: {}", reply.text());
    assert_eq!(reply.json()["record"]["id"], json!(user_id));

    let reply = login(&app, "users", "pw@corpus.local", "wrong-password").await;
    assert_eq!(reply.status, 400, "wrong password: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["status"], json!(400));
    assert_eq!(body["message"], json!("Failed to authenticate."));
    assert!(
        body["token"].is_null(),
        "a rejection carries no token: {body}"
    );

    // Same generic envelope for an identity that does not exist, so the error
    // does not leak account existence.
    let reply = login(&app, "users", "missing@corpus.local", "secret123").await;
    assert_eq!(reply.status, 400, "unknown identity: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Failed to authenticate."));

    let captured = seen.lock().expect("password attempt log").clone();
    assert_eq!(
        captured,
        [
            PasswordAttempt {
                identity: "pw@corpus.local".to_owned(),
                password: "secret123".to_owned(),
                record_email: Some("pw@corpus.local".to_owned()),
            },
            PasswordAttempt {
                identity: "pw@corpus.local".to_owned(),
                password: "wrong-password".to_owned(),
                record_email: Some("pw@corpus.local".to_owned()),
            },
            PasswordAttempt {
                identity: "missing@corpus.local".to_owned(),
                password: "secret123".to_owned(),
                record_email: None,
            },
        ],
        "the hook sees the plaintext submission and the resolved record (nil on a miss)"
    );

    // The hook did not veto anything: the successful attempt above still issued
    // a token for the record it resolved.
    let reply = login(&app, "users", "pw@corpus.local", "secret123").await;
    assert_eq!(reply.status, 200, "second login: {}", reply.text());
    assert!(
        reply.json()["token"]
            .as_str()
            .is_some_and(|token| token.len() > 20),
        "the default chain still signs the token"
    );
}
