// id: auth-008
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/record_auth_with_oauth2.go#L154-L172
//   (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go: the endpoint fires `OnRecordAuthWithOAuth2Request` after the provider user
//     info was fetched, and the built-in handler itself finishes the login:
//     it submits the external auth (`oauth2Submit`), computes the response
//     `meta` from the OAuth2 user (`meta["isNew"] = e.IsNewRecord`) and returns
//     `apis.RecordAuthResponse(...)`:
//
//     return e.App.OnRecordAuthWithOAuth2Request().Trigger(event, func(e *core.RecordAuthWithOAuth2RequestEvent) error {
//         if err := oauth2Submit(e, externalAuthRel); err != nil {
//             return firstApiError(err, e.BadRequestError("Failed to authenticate.", err))
//         }
//         meta := map[string]any{}
//         rawOAuth2User, err := json.Marshal(e.OAuth2User)
//         ...
//         meta["isNew"] = e.IsNewRecord
//         return RecordAuthResponse(e.RequestEvent, e.Record, core.MFAMethodOAuth2, meta)
//     })
//
// rust: the extension is a handler on `on_record_auth_with_oauth2_request`.
//     Ferrobase performs `oauth2Submit` and builds `RecordAuthResponse` in the
//     chain's default element, which a handler reaches through `event.next()`
//     (PocketBase's `e.Next()`); the observable contract is identical: the
//     request answers `{token, meta, record}` with `meta.isNew` reflecting the
//     pre-hook "record did not exist" value. The scenario pins both halves: the
//     hook sees the provider user info and the new-signup flag, and the default
//     completes the login.

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithOAuth2RequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::{Value, json};

use super::boot_with_app;
use crate::post_json;

use super::{MockOAuth2Provider, configure_users};

/// One captured `OnRecordAuthWithOAuth2Request` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OAuth2Seen {
    provider: String,
    is_new_record: bool,
    record_id: String,
    meta_email: String,
}

/// Captures the provider user info before the default completes the login.
struct ProviderUserCaptureHook {
    log: Arc<Mutex<Vec<OAuth2Seen>>>,
}

#[ferrobase_hook_derive::hook(
    module = "auth-008",
    RecordAuthWithOauth2Request,
    tags = ["users"]
)]
impl Hook<RecordAuthWithOAuth2RequestEvent> for ProviderUserCaptureHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOAuth2RequestEvent>) -> Result<(), Error> {
        let event = ctx.event();
        self.log.lock().expect("oauth2 log").push(OAuth2Seen {
            provider: event.provider.clone().unwrap_or_default(),
            is_new_record: event.is_new_record,
            record_id: event
                .record
                .as_ref()
                .map(|record| record.id().to_owned())
                .unwrap_or_default(),
            meta_email: event
                .meta
                .get("email")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        });
        // The default chain element runs `oauth2Submit` and builds
        // `RecordAuthResponse`, like Go's handler body.
        ctx.next().await
    }
}

#[tokio::test]
async fn auth_008_auth_with_oauth2_completes_inside_the_request_hook() {
    let provider = MockOAuth2Provider::start(Some("Provider User")).await;
    let seen: Arc<Mutex<Vec<OAuth2Seen>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        provider_user_capture_hook_with_instance_record_auth_with_oauth2_request(
            app.hooks_mut(),
            ProviderUserCaptureHook { log: sink },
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
        json!({ "provider": "facebook", "code": "corpus-code" }),
    )
    .await;
    assert_eq!(reply.status, 200, "oauth2 response: {}", reply.text());
    let first = reply.json();
    assert!(
        first["token"]
            .as_str()
            .is_some_and(|token| token.len() > 20),
        "the default answers a signed token: {first}"
    );
    let record_id = first["record"]["id"]
        .as_str()
        .expect("the response carries the record")
        .to_owned();
    assert_eq!(first["record"]["email"], "oauth@corpus.local");
    assert_eq!(first["record"]["name"], "Provider User");
    assert_eq!(first["record"]["verified"], json!(true));
    assert_eq!(first["meta"]["isNew"], json!(true));
    assert_eq!(first["meta"]["id"], "provider-user-1");
    assert_eq!(first["meta"]["email"], "oauth@corpus.local");

    // A second login with the same provider account reuses the linked record,
    // so the hook reports the pre-hook record and `meta.isNew == false`.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "facebook", "code": "corpus-code" }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "second oauth2 response: {}",
        reply.text()
    );
    let second = reply.json();
    assert_eq!(second["record"]["id"], json!(record_id));
    assert_eq!(second["meta"]["isNew"], json!(false));

    let captured = seen.lock().expect("oauth2 log").clone();
    assert_eq!(captured.len(), 2, "the hook fires once per request");
    assert_eq!(
        captured[0],
        OAuth2Seen {
            provider: "facebook".to_owned(),
            is_new_record: true,
            record_id: String::new(),
            meta_email: "oauth@corpus.local".to_owned(),
        },
        "the new signup reaches the hook without a record"
    );
    assert_eq!(
        captured[1],
        OAuth2Seen {
            provider: "facebook".to_owned(),
            is_new_record: false,
            record_id,
            meta_email: "oauth@corpus.local".to_owned(),
        },
        "the linked login reaches the hook with the resolved record"
    );
}
