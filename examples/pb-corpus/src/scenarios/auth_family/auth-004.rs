// id: auth-004
// source: pedrozadotdev/pocketblocks
//   https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L253-L264
//   (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go (behaviour summary, AGPL — no code text): PocketBlocks rejects an email
//     change before it is processed when the extension decides the users update
//     rule forbids it, answering `apis.NewForbiddenError()` and stopping the
//     flow.
//
// v0.22 -> v0.42.3 mapping: `OnRecordBeforeRequestEmailChangeRequest` is
// `OnRecordRequestEmailChangeRequest` in v0.42.3/Ferrobase. `apis.NewForbiddenError()`
// maps to `ferrobase_core::Error::api(403, "", {})`: an empty message is
// normalized to PocketBase's default 403 message, exactly like Go's
// `router.NewApiError(403, "", nil)`.

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEmailChangeRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;

use super::{get_authorized, login_token, post_json_authorized, register_user};

/// Vetoes every email-change request.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct ForbidEmailChangeHook;

#[ferrobase_hook_derive::hook(
    module = "auth-004",
    RecordRequestEmailChangeRequest,
    tags = ["users"],
    default
)]
impl Hook<RecordRequestEmailChangeRequestEvent> for ForbidEmailChangeHook {
    async fn call(
        &self,
        _ctx: &mut Ctx<'_, RecordRequestEmailChangeRequestEvent>,
    ) -> Result<(), Error> {
        // The extension's own rule check lives outside Ferrobase; the contract
        // this scenario pins is the veto: the typed 403 reaches the client and
        // no confirmation token/mail is produced.
        Err(Error::api(403, "", json!({})))
    }
}

#[tokio::test]
async fn auth_004_request_email_change_can_be_forbidden_by_the_hook() {
    let app = boot_with_app(move |app| {
        use ferrobase_api::hook_registry::{AppInstallExt, Selector};
        app.install_hooks(
            &[&FORBID_EMAIL_CHANGE_HOOK_RECORD_REQUEST_EMAIL_CHANGE_REQUEST_DECL],
            &Selector::module("auth-004"),
        );
    })
    .await;

    let user = register_user(&app, "users", "blocked@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let auth_token = login_token(&app, "users", "blocked@corpus.local", "secret123").await;

    let reply = post_json_authorized(
        &app,
        "/api/collections/users/request-email-change",
        json!({ "newEmail": "not-allowed@corpus.local" }),
        &auth_token,
    )
    .await;

    assert_eq!(reply.status, 403, "forbidden change: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["status"], json!(403));
    assert_eq!(
        body["message"],
        json!("You are not allowed to perform this request."),
        "PocketBase's default 403 message"
    );
    assert_eq!(body["data"], json!({}));

    // Nothing was requested: the record still carries the old address.
    let reply = get_authorized(
        &app,
        &format!("/api/collections/users/records/{user_id}"),
        &auth_token,
    )
    .await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(reply.json()["email"], json!("blocked@corpus.local"));
}
