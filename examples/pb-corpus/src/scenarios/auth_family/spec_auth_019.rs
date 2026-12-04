// id: spec-auth-019
// pb_ref: OnRecordRequestEmailChangeRequest — apis/record_auth_email_change_request.go:41
// design intent: the email-change request endpoint is guarded by
// `RequireSameCollectionContextAuth`, so the hook is only reached with a valid
// record token from the addressed auth collection; `event.record` is always
// non-nil and belongs to that collection. A superuser token from another
// collection is rejected before the hook fires (403, with the authenticated
// collection name in the message), exactly like PocketBase's route middleware.
//
// 场景摘要：用 superuser token 调 users 的 /request-email-change 断言被拒绝
// （跨 collection 401/403）且 hook 0 次；用 users 自己的 token 断言 hook 里
// event.record.collection().name=="users"。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEmailChangeRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    MailLog, capture_and_skip_mails, login_token, post_json_authorized, register_user,
    seed_superuser,
};

/// Captures the addressed and record collections of an email-change request.
struct SameCollectionRequestHook {
    log: Arc<Mutex<Vec<(String, String)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-019",
    RecordRequestEmailChangeRequest,
    tags = ["users"]
)]
impl Hook<RecordRequestEmailChangeRequestEvent> for SameCollectionRequestHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordRequestEmailChangeRequestEvent>,
    ) -> Result<(), Error> {
        let event = ctx.event();
        let request_collection = event.collection.name.clone();
        let record_collection = event
            .record
            .as_ref()
            .map(|record| record.collection().name.clone())
            .unwrap_or_default();
        self.log
            .lock()
            .expect("email change hook log")
            .push((request_collection, record_collection));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_019_email_change_requires_a_same_collection_auth_record() {
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let mails: MailLog = Arc::default();
    let (seen_sink, mail_sink) = (Arc::clone(&seen), Arc::clone(&mails));
    let app = boot_with_app(move |app| {
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        same_collection_request_hook_with_instance_record_request_email_change_request(
            app.hooks_mut(),
            SameCollectionRequestHook { log: seen_sink },
        );
    })
    .await;
    seed_superuser(&app, "root@corpus.local", "secret123").await;
    let superuser_token = login_token(&app, "_superusers", "root@corpus.local", "secret123").await;
    let user = register_user(&app, "users", "same@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let user_token = login_token(&app, "users", "same@corpus.local", "secret123").await;

    // A superuser token is a different collection's auth context.
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "cross@corpus.local" }),
        &superuser_token,
    )
    .await;
    assert_eq!(
        reply.status,
        403,
        "cross-collection token: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("The request requires auth record from _superusers collection.")
    );
    assert!(
        seen.lock().expect("email change hook log").is_empty(),
        "the middleware rejects the request before the hook"
    );
    assert_eq!(
        mails.lock().expect("mail log").len(),
        0,
        "no mail for a rejected request"
    );

    // A guest is rejected with 401 as well.
    let reply = post_json(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "guest@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 401, "guest request: {}", reply.text());

    // The collection's own token reaches the hook with a non-nil record.
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "same-new@corpus.local" }),
        &user_token,
    )
    .await;
    assert_eq!(reply.status, 204, "same-collection token: {}", reply.text());
    let captured = seen.lock().expect("email change hook log").clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].0, "users");
    assert_eq!(
        captured[0].1, "users",
        "the event record belongs to the addressed collection"
    );
    assert_eq!(mails.lock().expect("mail log").len(), 1);
    assert_eq!(
        super::db_text(&app, "SELECT email FROM users WHERE id = ?1", &user_id).await,
        "same@corpus.local",
        "the request does not change the address"
    );
}
