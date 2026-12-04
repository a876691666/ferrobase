// id: auth-002
// source: magooney-loon/pb-ext
//   https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/core/audit/collector.go#L108-L133
//   (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// go: the successful-login audit binds the generic record-auth hook on the
//     superusers collection, reads the authenticated record's email (falling
//     back to its id), tracks a success event and then lets the chain continue:
//
//     app.OnRecordAuthRequest(core.CollectionNameSuperusers).BindFunc(
//         func(e *core.RecordAuthRequestEvent) error {
//             identity := ""
//             if e.Record != nil {
//                 identity = e.Record.Email()
//                 if identity == "" {
//                     identity = e.Record.Id
//                 }
//             }
//             a.Track(Event{Kind: KindAuthSuccess, Outcome: OutcomeAllowed,
//                 AuthState: AuthSuperuser, Identity: identity})
//             return e.Next()
//         })
//
// rust: `on_record_auth_request` is the same slot on the Rust side. It fires
//     only after a method authenticated the record and the token was signed, so
//     a failed attempt never reaches it; the event carries both the record and
//     the signed token that the response then returns.

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;

use super::{login, seed_superuser};

/// One audit entry, flattened from the event for assertions.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SuccessAudit {
    collection: String,
    email: String,
    token: String,
}

/// Tracks a successful superuser login from the auth exit hook.
struct SuccessfulLoginAuditHook {
    log: Arc<Mutex<Vec<SuccessAudit>>>,
}

#[ferrobase_hook_derive::hook(
    module = "auth-002",
    RecordAuthRequest,
    tags = ["_superusers"]
)]
impl Hook<RecordAuthRequestEvent> for SuccessfulLoginAuditHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthRequestEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let record_email = event
            .record
            .as_ref()
            .map(|record| record.get_str("email"))
            .unwrap_or_default();
        self.log
            .lock()
            .expect("success audit log")
            .push(SuccessAudit {
                collection: event.collection.name.clone(),
                email: record_email,
                token: event.token.clone().unwrap_or_default(),
            });
        ctx.next().await
    }
}

#[tokio::test]
async fn auth_002_successful_superuser_login_fires_the_auth_hook_with_the_signed_token() {
    let seen: Arc<Mutex<Vec<SuccessAudit>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        successful_login_audit_hook_with_instance_record_auth_request(
            app.hooks_mut(),
            SuccessfulLoginAuditHook { log },
        );
    })
    .await;
    seed_superuser(&app, "root@corpus.local", "secret123").await;

    // A failed attempt never authenticates, so the success hook must not fire.
    let failed = login(&app, "_superusers", "root@corpus.local", "wrong-password").await;
    assert_eq!(failed.status, 400, "failed login: {}", failed.text());
    assert!(
        seen.lock().expect("success audit log").is_empty(),
        "OnRecordAuthRequest fires only after a successful authentication"
    );

    let reply = login(&app, "_superusers", "root@corpus.local", "secret123").await;
    assert_eq!(reply.status, 200, "successful login: {}", reply.text());
    let body = reply.json();
    let token = body["token"].as_str().expect("auth response token");
    assert!(token.len() > 20, "the response carries a signed token");
    assert_eq!(body["record"]["email"], json!("root@corpus.local"));
    assert_eq!(body["record"]["collectionName"], json!("_superusers"));

    let audit = seen.lock().expect("success audit log").clone();
    assert_eq!(audit.len(), 1, "the success hook fires exactly once");
    assert_eq!(audit[0].collection, "_superusers");
    assert_eq!(audit[0].email, "root@corpus.local");
    assert_eq!(
        audit[0].token, token,
        "the hook observes the same signed token the response returns"
    );
}
