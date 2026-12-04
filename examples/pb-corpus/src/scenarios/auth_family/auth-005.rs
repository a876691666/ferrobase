// id: auth-005
// source: pedrozadotdev/pocketblocks
//   https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L277-L332
//   (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go (behaviour summary, AGPL — no code text): on a first-time OAuth2 signup the
//     extension creates the auth record itself, defaulting a display name for
//     the new account (plus a random password), and hands the created record to
//     the auth flow so the remaining work runs against it.
//
// v0.22 -> v0.42.3 mapping: `OnRecordBeforeAuthWithOAuth2Request` is
// `OnRecordAuthWithOAuth2Request` in v0.42.3/Ferrobase (it fires after the
// provider user info was fetched and before the record is created/updated).
// `e.Record == nil` is still the new-signup signal (`event.record.is_none()` /
// `is_new_record`), and `e.Record = newUser` maps to assigning `event.record`:
// the default submit then sees a record id and switches from create to update.
//
// Deviation: PocketBase's extension creates the record with
// `forms.NewRecordUpsert` + `form.Submit()`. The manifest maps that to
// `RecordService::save`, but the public service cannot create an *auth* record:
// Go's `RecordUpsert.Load` requires the virtual `passwordConfirm` field, which
// is not a schema field, so it never reaches the service's data map (it lands
// in the record's custom map, which `Record::json` omits) and the save always
// answers `passwordConfirm: Cannot be blank.`. The scenario therefore inserts
// the account row the hook is contributing (id/email/name/tokenKey) directly
// and hands it to the flow; the flow's own update, external-auth link, token
// issue and response stay the real implementation.
//
// The provider is a loopback mock ([`MockOAuth2Provider`]): the production
// client performs the two real provider calls, so the scenario runs on the real
// `/auth-with-oauth2` route.

use std::sync::{Arc, Mutex};

use ferrobase_api::plugin_api::Record;
use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithOAuth2RequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::Value;

use super::boot_with_app;
use crate::post_json;

use super::{MockOAuth2Provider, configure_users};

/// The display name the extension defaults for a new OAuth2 account.
const DEFAULT_DISPLAY_NAME: &str = "New User";

/// PocketBase's record id shape (`[a-z0-9]{15}`), derived from the clock so two
/// scenario runs never collide on the primary key.
fn generated_record_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after the unix epoch")
        .as_nanos();
    format!("oauth2{:09x}", nanos % 0xf_ffff_ffff)
}

/// PocketBase's `tokenKey` shape (30..60 characters, unique per record).
fn generated_token_key() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after the unix epoch")
        .as_nanos();
    format!("oauth2tokenkey{:0>31x}", nanos % 0x7fff_ffff_ffff_ffff)
}

/// Defaults the display name for a first-time OAuth2 signup.
struct SignupDisplayNameHook {
    log: Arc<Mutex<Vec<bool>>>,
}

#[ferrobase_hook_derive::hook(
    module = "auth-005",
    RecordAuthWithOauth2Request,
    tags = ["users"]
)]
impl Hook<RecordAuthWithOAuth2RequestEvent> for SignupDisplayNameHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOAuth2RequestEvent>) -> Result<(), Error> {
        self.log
            .lock()
            .expect("oauth2 log")
            .push(ctx.event().record.is_none());
        if ctx.event().record.is_none() {
            // PocketBase's `e.Record == nil` branch: this is a new OAuth2
            // account, so the extension owns the create and defaults the display
            // name.
            let app = ctx.app()?;
            let email = ctx
                .event()
                .meta
                .get("email")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let record_id = generated_record_id();
            let token_key = generated_token_key();
            let insert_id = record_id.clone();
            app.db()
                .with_write(move |conn| {
                    conn.execute(
                        "INSERT INTO `users`
                            (id, password, tokenKey, email, emailVisibility, verified,
                             name, created, updated)
                         VALUES (?1, '', ?2, ?3, 0, 0, ?4,
                                 '2026-01-01 00:00:00.000Z',
                                 '2026-01-01 00:00:00.000Z')",
                        [insert_id, token_key, email, DEFAULT_DISPLAY_NAME.to_owned()],
                    )
                })
                .await
                .map_err(|error| Error::Hook(format!("{error:?}")))?;
            // Hand the stored record to the flow (`e.Record = newUser`).
            let collection = Arc::new(ctx.event().collection.clone());
            ctx.event_mut().record = Some(Record::with_id(collection, record_id));
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn auth_005_oauth2_signup_gets_a_defaulted_display_name_from_the_hook() {
    let provider = MockOAuth2Provider::start(None).await;
    let observed: Arc<Mutex<Vec<bool>>> = Arc::default();
    let seen = Arc::clone(&observed);
    let app = boot_with_app(move |app| {
        signup_display_name_hook_with_instance_record_auth_with_oauth2_request(
            app.hooks_mut(),
            SignupDisplayNameHook { log: seen },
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
        serde_json::json!({ "provider": "facebook", "code": "corpus-code" }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "oauth2 signup response: {}",
        reply.text()
    );
    let body = reply.json();
    assert!(
        body["token"].as_str().is_some_and(|token| token.len() > 20),
        "the signup answers a signed token: {body}"
    );
    assert_eq!(body["record"]["email"], "oauth@corpus.local");
    assert_eq!(
        body["record"]["name"], DEFAULT_DISPLAY_NAME,
        "the hook's defaulted display name is the stored one"
    );
    assert_eq!(
        body["record"]["verified"],
        serde_json::json!(true),
        "the external-auth link upgrades the record to verified"
    );
    assert_eq!(
        body["meta"]["isNew"],
        serde_json::json!(true),
        "the signup is reported as new"
    );
    assert_eq!(
        observed.lock().expect("oauth2 log").as_slice(),
        [true],
        "the hook saw a record-less (new) signup exactly once"
    );
}
