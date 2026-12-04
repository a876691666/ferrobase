// id: rec-011
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_user_hooks.go#L38-L47
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     // Only superusers (and the grants hook) change bonus_instances. Production's users collection has no update rule,
//     // so customers can't update their record at all; this keeps it that way if that rule ever opens up.
//     app.OnRecordUpdateRequest("users").BindFunc(func(e *core.RecordRequestEvent) error {
//         if !e.HasSuperuserAuth() {
//             if stored, err := e.App.FindRecordById("users", e.Record.Id); err == nil {
//                 e.Record.Set("bonus_instances", stored.GetInt("bonus_instances"))
//             }
//         }
//         return e.Next()
//     })
//
// rust: `e.HasSuperuserAuth()` → `event.actor.is_some_and(|a| a.is_superuser)`;
// `e.App.FindRecordById` → `RecordService::find_by_id`; `e.Record.Set` before
// `e.Next()` → the same mutation on the request event's record, which the
// default overlays onto the submitted patch (the scenario relies on the
// extension's whole point: only the protected field is pinned, the rest of the
// patch still applies). The scenario opens the update rule, exactly the
// situation the Go comment describes.

use ferrobase_api::hook_registry::AppInstallExt;
use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// `OnRecordUpdateRequest("users")`: a non-superuser cannot change the bonus.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct ProtectBonusInstancesHook;

#[ferrobase_hook_derive::hook(
    module = "users",
    RecordUpdateRequest,
    tags = ["users"],
    default
)]
impl Hook<RecordRequestEvent> for ProtectBonusInstancesHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        let is_superuser = ctx
            .event()
            .actor
            .as_ref()
            .is_some_and(|actor| actor.is_superuser);
        if !is_superuser {
            let app = ctx.app()?;
            let (id, collection) = {
                let event = ctx.event();
                (
                    event
                        .record
                        .as_ref()
                        .map(|record| record.id().to_owned())
                        .unwrap_or_default(),
                    event.collection.clone(),
                )
            };
            let stored = app
                .record_service()
                .find_by_id(&collection, &id)
                .await
                .ok()
                .flatten();
            if let Some(stored) = stored
                && let Some(record) = ctx.event_mut().record.as_mut()
            {
                record.set("bonus_instances", stored.get_i64("bonus_instances"));
            }
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn rec_011_protect_bonus_instances_from_non_superuser_updates() {
    let app = boot_with_app(move |app| {
        app.install_hooks(
            &[&PROTECT_BONUS_INSTANCES_HOOK_RECORD_UPDATE_REQUEST_DECL],
            &ferrobase_api::hook_registry::Selector::module("users"),
        );
    })
    .await;
    let users = open_users_collection(
        &app,
        vec![Field::text("name"), Field::number("bonus_instances")],
    )
    .await;
    assert!(
        users.update_rule.as_deref() == Some(""),
        "the scenario needs the open update rule the Go comment warns about"
    );
    // 15 characters: the built-in `users` id field has a fixed 15-char pattern.
    let user = "usrrec011corpus";
    seed_auth_user(&app, "users", user, "bonus@corpus.local").await;
    db_execute(
        &app,
        "UPDATE `users` SET `bonus_instances` = 5 WHERE `id` = ?1",
        user,
    )
    .await;
    let token = login(&app, "users", "bonus@corpus.local").await;
    let path = format!("/api/collections/users/records/{user}");

    // The record user can update their own record, but not the protected field.
    let reply = patch_json(
        &app,
        &path,
        json!({"bonus_instances": 999, "name": "Alice"}),
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, 200, "record user update: {}", reply.text());
    assert_eq!(
        reply.json()["bonus_instances"],
        json!(5),
        "the hook pins the stored value back onto the patch"
    );
    assert_eq!(reply.json()["name"], json!("Alice"));
    assert_eq!(
        db_i64(
            &app,
            "SELECT bonus_instances FROM users WHERE id = ?1",
            user
        )
        .await,
        5,
        "the protected field must not be written"
    );

    // A superuser (or the grants hook) may change it.
    let superuser = superuser_token(&app).await;
    let reply = patch_json(
        &app,
        &path,
        json!({"bonus_instances": 999}),
        Some(&superuser),
    )
    .await;
    assert_eq!(reply.status, 200, "superuser update: {}", reply.text());
    assert_eq!(reply.json()["bonus_instances"], json!(999));
    assert_eq!(
        db_i64(
            &app,
            "SELECT bonus_instances FROM users WHERE id = ?1",
            user
        )
        .await,
        999
    );
}
