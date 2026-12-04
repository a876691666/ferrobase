// id: auth-001
// source: magooney-loon/pb-ext
//   https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/core/audit/collector.go#L81-L105
//   (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// go: the extension binds the superuser password-auth request hook, lets the
//     default chain run, and on failure records an audit event with the
//     submitted identity and request metadata:
//
//     app.OnRecordAuthWithPasswordRequest(core.CollectionNameSuperusers).BindFunc(
//         func(e *core.RecordAuthWithPasswordRequestEvent) error {
//             err := e.Next()
//             if err == nil {
//                 return nil
//             }
//             a.Track(Event{
//                 Kind:      KindAuthFailure,
//                 Outcome:   OutcomeDenied,
//                 AuthState: AuthAnonymous,
//                 Identity:  e.Identity,
//                 IP:        e.RealIP(),
//                 Error:     err.Error(),
//             })
//             return err
//         })
//
// rust: the handler runs before the credential check and forwards with
//     `event.next()`. The failed credential check is the default chain
//     element's `400 Failed to authenticate.` envelope, and the hook observed
//     the submitted identity exactly once. Ferrobase stores the default's
//     response in an opaque slot (see `HookResponse`), so a handler cannot read
//     the status back to log *only* the failure the way Go's `e.Next()`
//     error does; the observable audit contract is the identity the handler
//     saw plus the failing envelope the client receives.

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithPasswordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;

use super::{login, seed_superuser};

/// Records the submitted identity of every superuser password-auth attempt.
struct SuperuserIdentityAuditHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "auth-001",
    RecordAuthWithPasswordRequest,
    tags = ["_superusers"]
)]
impl Hook<RecordAuthWithPasswordRequestEvent> for SuperuserIdentityAuditHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordAuthWithPasswordRequestEvent>,
    ) -> Result<(), Error> {
        // PocketBase's `e.Identity`; the hook fires after the record lookup and
        // before the password comparison.
        let identity = ctx.event().identity.clone().unwrap_or_default();
        self.log.lock().expect("audit log").push(identity);
        ctx.next().await
    }
}

#[tokio::test]
async fn auth_001_failed_superuser_password_login_reaches_the_request_hook() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        superuser_identity_audit_hook_with_instance_record_auth_with_password_request(
            app.hooks_mut(),
            SuperuserIdentityAuditHook { log },
        );
    })
    .await;
    seed_superuser(&app, "root@corpus.local", "secret123").await;

    let reply = login(&app, "_superusers", "root@corpus.local", "wrong-password").await;

    assert_eq!(reply.status, 400, "failed login: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["status"], json!(400));
    assert_eq!(
        body["message"],
        json!("Failed to authenticate."),
        "PocketBase's invalid-credentials envelope"
    );
    assert_eq!(body["data"], json!({}));
    assert!(
        body["token"].is_null(),
        "a failed login must not answer a token: {body}"
    );

    assert_eq!(
        seen.lock().expect("audit log").as_slice(),
        ["root@corpus.local"],
        "the request hook must observe the submitted identity once"
    );
}
