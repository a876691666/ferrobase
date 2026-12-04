// id: spec-auth-015
// pb_ref: OnRecordAuthWithPasswordRequest — apis/record_auth_with_password.go:86
// design intent: the identity lookup deliberately ignores "not found", so the
// hook still fires with `record == nil` and the default then runs PocketBase's
// dummy password check and answers the same `400 Failed to authenticate.` — the
// client cannot tell an unknown identity from a wrong password. Because the
// hook may replace `record`, an extension can implement custom identity
// resolution: assigning an existing record makes the default verify that
// record's stored hash and sign a token for it.
//
// 场景摘要：提交不存在的邮箱 + 任意密码，在 hook 里断言 event.record == nil；
// 不接管时断言 400 且消息与「密码错误」完全相同；在 hook 里把 record 赋值为
// 另一邮箱的记录，断言该请求以那条记录登录成功（200 且 token 的 id 匹配）。

use std::sync::{Arc, Mutex};

use ferrobase_api::plugin_api::Record;
use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithPasswordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{jwt_claims, register_user};

/// Resolves an identity the default lookup missed.
struct IdentityResolutionHook {
    log: Arc<Mutex<Vec<(String, bool)>>>,
    target: Arc<Mutex<Option<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-015",
    RecordAuthWithPasswordRequest,
    tags = ["users"]
)]
impl Hook<RecordAuthWithPasswordRequestEvent> for IdentityResolutionHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordAuthWithPasswordRequestEvent>,
    ) -> Result<(), Error> {
        let identity = ctx.event().identity.clone().unwrap_or_default();
        self.log
            .lock()
            .expect("password hook log")
            .push((identity.clone(), ctx.event().record.is_some()));
        if identity == "alias@corpus.local" {
            // Custom identity resolution: hand the default chain the existing
            // account the alias should authenticate as.
            let target = self
                .target
                .lock()
                .expect("target record id")
                .clone()
                .expect("the scenario registered the target first");
            let collection = std::sync::Arc::new(ctx.event().collection.clone());
            ctx.event_mut().record = Some(Record::with_id(collection, target));
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_015_password_hook_can_resolve_an_identity_the_default_lookup_missed() {
    let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let target_id: Arc<Mutex<Option<String>>> = Arc::default();
    let (seen_sink, target_sink) = (Arc::clone(&seen), Arc::clone(&target_id));
    let app = boot_with_app(move |app| {
        identity_resolution_hook_with_instance_record_auth_with_password_request(
            app.hooks_mut(),
            IdentityResolutionHook {
                log: seen_sink,
                target: target_sink,
            },
        );
    })
    .await;
    let target = register_user(&app, "users", "target@corpus.local", "secret123").await;
    *target_id.lock().expect("target record id") = Some(
        target["id"]
            .as_str()
            .expect("registered user id")
            .to_owned(),
    );
    let target_id = target["id"]
        .as_str()
        .expect("registered user id")
        .to_owned();

    // A miss without a takeover is indistinguishable from a wrong password.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-password",
        json!({ "identity": "missing@corpus.local", "password": "anything" }),
    )
    .await;
    assert_eq!(reply.status, 400, "unknown identity: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Failed to authenticate."));
    {
        let captured = seen.lock().expect("password hook log");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, "missing@corpus.local");
        assert!(!captured[0].1, "event.record is nil when the lookup missed");
    }

    // The alias resolves to the target account: the default verifies the
    // replaced record's stored hash with the submitted password.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-password",
        json!({ "identity": "alias@corpus.local", "password": "secret123" }),
    )
    .await;
    assert_eq!(reply.status, 200, "resolved alias: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["record"]["id"],
        json!(target_id),
        "the token belongs to the resolved record"
    );
    let token = body["token"].as_str().expect("auth token");
    assert_eq!(jwt_claims(token)["id"], json!(target_id));
    assert_eq!(body["record"]["email"], json!("target@corpus.local"));

    let captured = seen.lock().expect("password hook log");
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[1],
        ("alias@corpus.local".to_owned(), false),
        "the alias itself resolves no record before the hook assigns one"
    );
}
