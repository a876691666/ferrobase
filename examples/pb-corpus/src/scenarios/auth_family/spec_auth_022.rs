// id: spec-auth-022
// pb_ref: OnRecordAuthWithOAuth2Request — apis/record_auth_with_oauth2.go:154
// design intent: `is_new_record` is computed before the hook (it is exactly
// "the pre-hook record is nil") and is read-only information the extension uses
// to decide whether the submitted `createData` supplement applies. The response
// carries PocketBase's OAuth2 `meta` object: the provider user info plus
// `isNew`, so the client can tell a signup from a linked login.
//
// 场景摘要：首次 OAuth2 登录时在 hook 里断言 event.is_new_record==true 且
// event.create_data 是提交的 createData；断言响应 meta 里既有 provider 的
// OAuth2 用户字段也有 isNew。
//
// Deviation: Ferrobase's typed event does not expose the request's
// `createData` map (Go's `RecordAuthWithOAuth2RequestEvent.CreateData`); the
// submitted supplement is applied by the default chain and observable through
// the created record, which is what the scenario pins instead. `is_new_record`
// and the response `meta` are the same.

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithOAuth2RequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::{Value, json};

use super::boot_with_app;
use crate::post_json;

use super::{MockOAuth2Provider, configure_users};

/// Captures the pre-hook new-record flag and the provider user info.
struct NewRecordFlagHook {
    log: Arc<Mutex<Vec<(bool, Value)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-022",
    RecordAuthWithOauth2Request,
    tags = ["users"]
)]
impl Hook<RecordAuthWithOAuth2RequestEvent> for NewRecordFlagHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOAuth2RequestEvent>) -> Result<(), Error> {
        let event = ctx.event();
        self.log
            .lock()
            .expect("oauth2 log")
            .push((event.is_new_record, event.meta.clone()));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_022_oauth2_reports_is_new_on_the_event_and_in_the_response_meta() {
    let provider = MockOAuth2Provider::start(None).await;
    let seen: Arc<Mutex<Vec<(bool, Value)>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        new_record_flag_hook_with_instance_record_auth_with_oauth2_request(
            app.hooks_mut(),
            NewRecordFlagHook { log: sink },
        );
    })
    .await;
    configure_users(&app, |options| {
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![provider.provider_config()]);
    })
    .await;

    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({
            "provider": "facebook",
            "code": "signup-code",
            "createData": { "name": "Create Data Name" },
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "oauth2 signup: {}", reply.text());
    let body = reply.json();

    let meta = body["meta"]
        .as_object()
        .expect("the OAuth2 response carries its meta object");
    assert_eq!(meta["isNew"], json!(true));
    assert_eq!(meta["id"], json!("provider-user-1"));
    assert_eq!(meta["email"], json!("oauth@corpus.local"));
    assert!(
        body["token"].as_str().is_some_and(|token| token.len() > 20),
        "the signup is authenticated: {body}"
    );
    assert_eq!(
        body["record"]["name"],
        json!("Create Data Name"),
        "the submitted createData supplement is applied to the new record"
    );

    {
        let captured = seen.lock().expect("oauth2 log");
        assert_eq!(captured.len(), 1);
        assert!(captured[0].0, "the first login is reported as a new record");
        assert_eq!(
            captured[0].1["email"],
            json!("oauth@corpus.local"),
            "the event meta is the provider user info"
        );
    }

    // A returning login is not new, in the event and in the response meta.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "facebook", "code": "login-code" }),
    )
    .await;
    assert_eq!(reply.status, 200, "oauth2 login: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["meta"]["isNew"], json!(false));
    assert_eq!(
        body["meta"]["email"],
        json!("oauth@corpus.local"),
        "the provider fields stay in the response meta"
    );
    assert!(!seen.lock().expect("oauth2 log")[1].0);
}
