// id: js-009
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/superusers.pb.js#L155-L169
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). The hook file binds the
//     same guard on four auth request hooks — password, OTP, refresh and OAuth2,
//     each tagged with the auth collection — so a deactivated account can never
//     obtain or renew a token through any auth method: the guard rejects before
//     the credential check / code verification / token refresh.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: the four JS bindings are four typed slots with the same tags and the
// same "before the credentials are accepted" position:
//
// | JS | Ferrobase |
// |---|---|
// | `onRecordAuthWithPasswordRequest` | `hooks.on_record_auth_with_password_request` |
// | `onRecordAuthWithOTPRequest` | `hooks.on_record_auth_with_otp_request` |
// | `onRecordAuthRefreshRequest` | `hooks.on_record_auth_refresh_request` |
// | `onRecordAuthWithOAuth2Request` | `hooks.on_record_auth_with_oauth2_request` |
//
// A handler rejection is the JS hook's own typed error:
// `Error::api(403, "This account has been disabled.", {})` renders PocketBase's
// `403` envelope verbatim. All four flows run through the real endpoints; the
// OAuth2 provider is the loopback fixture the `auth-family` group uses, so the
// only fake is the provider itself (PocketBase's own tests inject one too).

use std::sync::Arc;

use crate::boot_with_app;
use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_api::plugin_api::Record;
use ferrobase_core::Error;
use ferrobase_core::events::{
    RecordAuthRefreshRequestEvent, RecordAuthWithOAuth2RequestEvent, RecordAuthWithOtpRequestEvent,
    RecordAuthWithPasswordRequestEvent,
};
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// The guard's message (the JS hook's own error text).
const DISABLED_MESSAGE: &str = "This account has been disabled.";
/// Plain-text password of the seeded accounts.
const PASSWORD: &str = "corpus-password";

/// `function rejectIfDisabled(record)` from every JS hook.
fn reject_if_disabled(record: Option<&Record>) -> Result<(), Error> {
    if record.is_some_and(|record| record.get_bool("disabled")) {
        return Err(Error::api(403, DISABLED_MESSAGE, json!({})));
    }
    Ok(())
}

/// Binds the same guard on the four request slots.
///
/// A handler that allows the request must forward it with `event.next()`;
/// returning `Ok(())` without `next()` skips the flow's default handler, which
/// is exactly what PocketBase's `e.Next()` controls (the request would answer
/// `200 OK` with an empty body). Only the disabled branch rejects early.
///
/// `#[hook]` is a per-type impl, so the four bindings need four distinct types;
/// the shared logic lives in [`reject_if_disabled`] and each `call` is the same
/// three lines over its own event type.
#[derive(Default)]
struct PasswordGuardHook;

#[ferrobase_hook_derive::hook(
    module = "jsvm-boundary",
    RecordAuthWithPasswordRequest,
    tags = ["users"],
    default
)]
impl Hook<RecordAuthWithPasswordRequestEvent> for PasswordGuardHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordAuthWithPasswordRequestEvent>,
    ) -> Result<(), Error> {
        reject_if_disabled(ctx.event().record.as_ref())?;
        ctx.next().await
    }
}

#[derive(Default)]
struct OtpGuardHook;

#[ferrobase_hook_derive::hook(
    module = "jsvm-boundary",
    RecordAuthWithOtpRequest,
    tags = ["users"],
    default
)]
impl Hook<RecordAuthWithOtpRequestEvent> for OtpGuardHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOtpRequestEvent>) -> Result<(), Error> {
        reject_if_disabled(ctx.event().record.as_ref())?;
        ctx.next().await
    }
}

#[derive(Default)]
struct RefreshGuardHook;

#[ferrobase_hook_derive::hook(
    module = "jsvm-boundary",
    RecordAuthRefreshRequest,
    tags = ["users"],
    default
)]
impl Hook<RecordAuthRefreshRequestEvent> for RefreshGuardHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthRefreshRequestEvent>) -> Result<(), Error> {
        reject_if_disabled(ctx.event().record.as_ref())?;
        ctx.next().await
    }
}

#[derive(Default)]
struct OAuth2GuardHook;

#[ferrobase_hook_derive::hook(
    module = "jsvm-boundary",
    RecordAuthWithOauth2Request,
    tags = ["users"],
    default
)]
impl Hook<RecordAuthWithOAuth2RequestEvent> for OAuth2GuardHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOAuth2RequestEvent>) -> Result<(), Error> {
        reject_if_disabled(ctx.event().record.as_ref())?;
        ctx.next().await
    }
}

/// Installs the four guards.
fn bind_guards(app: &mut ferrobase_core::App) {
    app.install_hooks(
        &[
            &PASSWORD_GUARD_HOOK_RECORD_AUTH_WITH_PASSWORD_REQUEST_DECL,
            &OTP_GUARD_HOOK_RECORD_AUTH_WITH_OTP_REQUEST_DECL,
            &REFRESH_GUARD_HOOK_RECORD_AUTH_REFRESH_REQUEST_DECL,
            &OAUTH2_GUARD_HOOK_RECORD_AUTH_WITH_OAUTH2_REQUEST_DECL,
        ],
        &Selector::module("jsvm-boundary"),
    );
}

#[tokio::test]
async fn js_009_auth_request_hooks_refuse_a_disabled_account() {
    let provider = MockOAuth2Provider::start(None).await;
    let otp: OtpLog = Arc::default();
    let app = boot_with_app({
        let otp = Arc::clone(&otp);
        move |app| {
            bind_guards(app);
            capture_otp_requests(app.hooks_mut(), otp);
            skip_mails(app.hooks_mut());
        }
    })
    .await;
    configure_users(&app, |options| {
        options.otp.enabled = true;
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![provider.provider_config()]);
    })
    .await;
    add_field(&app, "users", Field::bool("disabled")).await;

    // --- password + refresh -------------------------------------------------
    let password_user = register_user(&app, "users", "js009-pw@corpus.local", PASSWORD).await;
    let password_id = password_user["id"]
        .as_str()
        .expect("password user id")
        .to_owned();

    let reply = crate::post_json(
        &app,
        "/api/collections/users/auth-with-password",
        json!({ "identity": "js009-pw@corpus.local", "password": PASSWORD }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let token = reply.json()["token"]
        .as_str()
        .expect("active login token")
        .to_owned();

    set_column(&app, "users", "disabled", &password_id, "1").await;

    let reply = crate::post_json(
        &app,
        "/api/collections/users/auth-with-password",
        json!({ "identity": "js009-pw@corpus.local", "password": PASSWORD }),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::FORBIDDEN,
        "body: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!(DISABLED_MESSAGE));

    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&token).expect("valid authorization value"),
    );
    let reply = app
        .oneshot(
            http::Method::POST,
            "/api/collections/users/auth-refresh",
            None,
            headers.clone(),
        )
        .await;
    assert_eq!(
        reply.status,
        StatusCode::FORBIDDEN,
        "body: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!(DISABLED_MESSAGE));

    // Re-activating the account lets the same token refresh again.
    set_column(&app, "users", "disabled", &password_id, "0").await;
    let reply = app
        .oneshot(
            http::Method::POST,
            "/api/collections/users/auth-refresh",
            None,
            headers,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    // --- OTP ---------------------------------------------------------------
    let otp_user = register_user(&app, "users", "js009-otp@corpus.local", PASSWORD).await;
    let otp_id = otp_user["id"].as_str().expect("otp user id").to_owned();

    let reply = crate::post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "js009-otp@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let challenge = reply.json()["otpId"].as_str().expect("otp id").to_owned();
    let code = otp
        .lock()
        .expect("otp log")
        .last()
        .expect("captured code")
        .1
        .clone();

    let reply = crate::post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": challenge, "password": code }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    set_column(&app, "users", "disabled", &otp_id, "1").await;
    let reply = crate::post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "js009-otp@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let challenge = reply.json()["otpId"].as_str().expect("otp id").to_owned();
    let code = otp
        .lock()
        .expect("otp log")
        .last()
        .expect("captured code")
        .1
        .clone();

    let reply = crate::post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": challenge, "password": code }),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::FORBIDDEN,
        "body: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!(DISABLED_MESSAGE));

    // --- OAuth2 -------------------------------------------------------------
    // The first provider login creates the account (the hook sees no record).
    let reply = crate::post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "facebook", "code": "corpus-code" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let oauth2_id = reply.json()["record"]["id"]
        .as_str()
        .expect("oauth2 record id")
        .to_owned();

    set_column(&app, "users", "disabled", &oauth2_id, "1").await;
    let reply = crate::post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "facebook", "code": "corpus-code" }),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::FORBIDDEN,
        "body: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!(DISABLED_MESSAGE));
}
