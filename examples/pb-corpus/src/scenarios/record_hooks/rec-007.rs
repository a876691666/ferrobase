// id: rec-007
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_ssh_keys.go#L17-L43
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     func registerSSHKeyHooks(app core.App) {
//         app.OnRecordCreateRequest("ssh_keys").Bind(&hook.Handler[*core.RecordRequestEvent]{
//             Func: func(e *core.RecordRequestEvent) error {
//                 if e.Auth == nil {
//                     return apis.NewBadRequestError("Authentication required.", nil)
//                 }
//                 e.Record.Set("user", e.Auth.Id)
//                 if err := validateSSHKeyRecord(e.App, e.Record, e.Auth.Id); err != nil {
//                     return err
//                 }
//                 return e.Next()
//             },
//         })
//         // … update:
//                 if e.Record.GetString("user") != e.Auth.Id {
//                     return apis.NewForbiddenError("You can only update your own SSH keys.", nil)
//                 }
//                 if err := validateSSHKeyRecord(e.App, e.Record, e.Auth.Id); err != nil {
//                     return err
//                 }
//                 return e.Next()
//     }
//
// rust: `e.Auth` → `event.actor`, `e.Record.Set` before `e.Next()` → the same
// mutation on the request event's record (the default overlays it, PocketBase's
// `form.SetRecord(e.Record)`); `apis.NewBadRequestError`/`NewForbiddenError` →
// `Error::api(status, message, data)`, rendered verbatim by the request-stage
// hook mapping.
//
// The update leg's `e.Record.GetString("user")` reads the stored owner through
// `RecordService::find_by_id`, because Ferrobase's update-request event carries
// only the target id. That is **stricter** than PocketBase, not equivalent:
// PocketBase holds one `*core.Record` across the whole pipeline
// (`apis/record_crud.go:453` reads the row, `:494` hands that same pointer to
// `NewRecordUpsert`, `:498` `form.Load(data)` overwrites it in place, `:510`
// fires the hook), so unless `user` is a hidden field its value there is
// already the *submitted* one. This scenario never submits `user` on PATCH, so
// the two implementations agree on every assertion below; an update that did
// submit `user` would be rejected here and accepted by PocketBase.
//
// `validateSSHKeyRecord` is a format check on the submitted `key`, ported to
// the same prefix test. The create leg validates unconditionally (Go calls it
// outside any branch); the update leg only when the body carries a `key`, which
// is the one place this port is narrower than the Go source.

use super::*;
use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_core::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

/// PocketBase's `apis.NewBadRequestError("Authentication required.", nil)`.
fn authentication_required() -> ferrobase_core::Error {
    ferrobase_core::Error::api(400, "Authentication required.", json!({}))
}

/// `validateSSHKeyRecord`: an OpenSSH public key starts with `ssh-`.
fn validate_ssh_key(key: &str) -> Result<(), ferrobase_core::Error> {
    if key.starts_with("ssh-") {
        Ok(())
    } else {
        Err(ferrobase_core::Error::api(
            400,
            "Invalid SSH key.",
            json!({}),
        ))
    }
}

/// The submitted `key` of the request body, if any.
fn submitted_key(event: &RecordRequestEvent) -> Option<String> {
    event
        .request()
        .and_then(|request| request.json::<Value>().ok())
        .and_then(|body| body.get("key").and_then(Value::as_str).map(str::to_owned))
}

/// Forces `user` to the authenticated actor and validates the submitted key.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct SshKeyCreateHook;

#[ferrobase_hook_derive::hook(
    module = "ssh_keys",
    RecordCreateRequest,
    tags = ["ssh_keys"],
    default
)]
impl Hook<RecordRequestEvent> for SshKeyCreateHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordRequestEvent>,
    ) -> Result<(), ferrobase_core::Error> {
        let event = ctx.event_mut();
        let actor = event.actor.clone().ok_or_else(authentication_required)?;
        if let Some(record) = event.record.as_mut() {
            record.set("user", actor.id.clone());
        }
        let key = submitted_key(event).unwrap_or_default();
        validate_ssh_key(&key)?;
        ctx.next().await
    }
}

/// Update: only the owner may touch the row.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct SshKeyUpdateHook;

#[ferrobase_hook_derive::hook(
    module = "ssh_keys",
    RecordUpdateRequest,
    tags = ["ssh_keys"],
    default
)]
impl Hook<RecordRequestEvent> for SshKeyUpdateHook {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, RecordRequestEvent>,
    ) -> Result<(), ferrobase_core::Error> {
        // Request events are router-fired, so the handle is structurally
        // present: a missing one is a broken composition root, not a request
        // that may skip the owner check (PocketBase has no such branch either).
        let app = ctx.app()?;
        let (actor, id, collection) = {
            let event = ctx.event_mut();
            let actor = event.actor.clone().ok_or_else(authentication_required)?;
            let id = event
                .record
                .as_ref()
                .map(|record| record.id().to_owned())
                .unwrap_or_default();
            (actor, id, event.collection.clone())
        };
        // The lookup is PocketBase's eager-loaded `e.Record`: a database
        // failure is an error, not "no owner to compare", so it propagates
        // instead of skipping the check (`.ok()` would fail open).
        let stored = app.record_service().find_by_id(&collection, &id).await?;
        if let Some(stored) = stored
            && stored.get_str("user") != actor.id
        {
            return Err(ferrobase_core::Error::api(
                403,
                "You can only update your own SSH keys.",
                json!({}),
            ));
        }
        if let Some(key) = submitted_key(ctx.event()) {
            validate_ssh_key(&key)?;
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn rec_007_force_ssh_keys_user_to_the_authenticated_user() {
    let app = boot_with_app(move |app| {
        app.install_hooks(
            &[
                &SSH_KEY_CREATE_HOOK_RECORD_CREATE_REQUEST_DECL,
                &SSH_KEY_UPDATE_HOOK_RECORD_UPDATE_REQUEST_DECL,
            ],
            &Selector::module("ssh_keys"),
        );
    })
    .await;
    create_base(
        &app,
        "ssh_keys",
        vec![Field::text("user"), Field::text("key")],
    )
    .await;
    create_auth_collection(&app, "accounts", vec![Field::text("name")]).await;
    seed_auth_user(&app, "accounts", "usr_alice", "alice@corpus.local").await;
    seed_auth_user(&app, "accounts", "usr_bob", "bob@corpus.local").await;
    let alice = login(&app, "accounts", "alice@corpus.local").await;

    // No `e.Auth`: the extension's own 400, not the create envelope.
    let reply = post_json(
        &app,
        "/api/collections/ssh_keys/records",
        json!({"user": "usr_bob", "key": "ssh-ed25519 AAA"}),
    )
    .await;
    assert_eq!(reply.status, 400, "anonymous create: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Authentication required."));
    assert_eq!(reply.json()["data"], json!({}));

    // The submitted `user` is overwritten with the authenticated id.
    let reply = send(
        &app,
        http::Method::POST,
        "/api/collections/ssh_keys/records",
        Some(json!({"user": "usr_bob", "key": "ssh-ed25519 AAA"})),
        Some(&alice),
    )
    .await;
    assert_eq!(reply.status, 200, "alice create: {}", reply.text());
    let created = reply.json();
    assert_eq!(
        created["user"], "usr_alice",
        "`e.Record.Set(\"user\", e.Auth.Id)` must win over the submitted owner"
    );
    let key_id = created["id"].as_str().expect("created key id").to_owned();
    assert_eq!(
        db_string(&app, "SELECT user FROM ssh_keys WHERE id = ?1", &key_id)
            .await
            .as_deref(),
        Some("usr_alice")
    );

    // A malformed key is rejected by `validateSSHKeyRecord`.
    let reply = send(
        &app,
        http::Method::POST,
        "/api/collections/ssh_keys/records",
        Some(json!({"key": "not-a-key"})),
        Some(&alice),
    )
    .await;
    assert_eq!(reply.status, 400, "bad key: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Invalid SSH key."));

    // Bob may not update Alice's key.
    let bob = login(&app, "accounts", "bob@corpus.local").await;
    let reply = patch_json(
        &app,
        &format!("/api/collections/ssh_keys/records/{key_id}"),
        json!({"key": "ssh-rsa BBB"}),
        Some(&bob),
    )
    .await;
    assert_eq!(reply.status, 403, "bob update: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("You can only update your own SSH keys.")
    );
    assert_eq!(
        db_string(&app, "SELECT key FROM ssh_keys WHERE id = ?1", &key_id)
            .await
            .as_deref(),
        Some("ssh-ed25519 AAA"),
        "the forbidden update must not write"
    );

    // Alice may update her own key.
    let reply = patch_json(
        &app,
        &format!("/api/collections/ssh_keys/records/{key_id}"),
        json!({"key": "ssh-rsa CCC"}),
        Some(&alice),
    )
    .await;
    assert_eq!(reply.status, 200, "alice update: {}", reply.text());
    assert_eq!(reply.json()["key"], "ssh-rsa CCC");

    // Anonymous updates are rejected with the same 400 message.
    let reply = patch_json(
        &app,
        &format!("/api/collections/ssh_keys/records/{key_id}"),
        json!({"key": "ssh-rsa DDD"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 400, "anonymous update: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Authentication required."));
}
