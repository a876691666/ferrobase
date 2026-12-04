// id: spec-auth-003
// pb_ref: OnRecordAuthWithOAuth2Request — apis/record_auth_with_oauth2.go:154
// design intent: the hook fires after the provider code was exchanged for the
// provider user info and before the external account is linked to (or creates)
// a local auth record. The event carries the provider name, the provider user
// info (`meta`, Go's `OAuth2User`) and the pre-hook `is_new_record` flag; a
// `record` is present only when an existing local record was resolved. A
// handler may replace `record` to link the external account to an existing
// account instead of creating one.
//
// 场景摘要：绑 hook 断言 event.o_auth2_user 非空、event.provider_name 匹配、
// event.is_new_record 与 Record 是否为空一致。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithOAuth2RequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::{Value, json};

use super::boot_with_app;
use crate::post_json;

use super::{MockOAuth2Provider, configure_users};

/// One OAuth2 request-hook observation.
#[derive(Clone, Debug)]
struct OAuth2Seen {
    provider: String,
    is_new_record: bool,
    record_id: Option<String>,
    user_info: Value,
}

/// Captures the provider user info and the new-record flag.
struct ProviderInfoCaptureHook {
    log: Arc<Mutex<Vec<OAuth2Seen>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-003",
    RecordAuthWithOauth2Request,
    tags = ["users"]
)]
impl Hook<RecordAuthWithOAuth2RequestEvent> for ProviderInfoCaptureHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOAuth2RequestEvent>) -> Result<(), Error> {
        let event = ctx.event();
        self.log.lock().expect("oauth2 log").push(OAuth2Seen {
            provider: event.provider.clone().unwrap_or_default(),
            is_new_record: event.is_new_record,
            record_id: event.record.as_ref().map(|record| record.id().to_owned()),
            user_info: event.meta.clone(),
        });
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_003_oauth2_hook_observes_provider_user_info_and_the_new_record_flag() {
    let provider = MockOAuth2Provider::start(Some("OAuth User")).await;
    let seen: Arc<Mutex<Vec<OAuth2Seen>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        provider_info_capture_hook_with_instance_record_auth_with_oauth2_request(
            app.hooks_mut(),
            ProviderInfoCaptureHook { log: sink },
        );
    })
    .await;
    configure_users(&app, |options| {
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![provider.provider_config()]);
    })
    .await;

    // First login: no local record yet.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "facebook", "code": "first-code" }),
    )
    .await;
    assert_eq!(reply.status, 200, "first login: {}", reply.text());
    let first = reply.json();
    assert_eq!(first["meta"]["isNew"], json!(true));
    let record_id = first["record"]["id"]
        .as_str()
        .expect("the response carries the created record")
        .to_owned();

    // Second login: the same provider account resolves the linked record.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "facebook", "code": "second-code" }),
    )
    .await;
    assert_eq!(reply.status, 200, "second login: {}", reply.text());
    assert_eq!(reply.json()["meta"]["isNew"], json!(false));

    let captured = seen.lock().expect("oauth2 log").clone();
    assert_eq!(captured.len(), 2, "the hook fires once per request");

    assert_eq!(captured[0].provider, "facebook");
    assert!(
        captured[0].is_new_record,
        "a first-time provider account is a new record"
    );
    assert_eq!(
        captured[0].record_id, None,
        "is_new_record is derived from the record being nil"
    );
    assert_eq!(
        captured[0].user_info["email"],
        json!("oauth@corpus.local"),
        "the provider user info is the event's meta payload"
    );
    assert_eq!(captured[0].user_info["name"], json!("OAuth User"));
    assert_eq!(captured[0].user_info["id"], json!("provider-user-1"));

    assert_eq!(captured[1].provider, "facebook");
    assert!(
        !captured[1].is_new_record,
        "a returning provider account is not a new record"
    );
    assert_eq!(
        captured[1].record_id.as_deref(),
        Some(record_id.as_str()),
        "is_new_record is consistent with the resolved record"
    );
    assert_eq!(captured[1].user_info["email"], json!("oauth@corpus.local"));
}
