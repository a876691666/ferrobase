// id: set-002
// source: pedrozadotdev/pocketblocks
//   https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L108-L133
//   (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go: AGPL source — behaviour summary only, never quoted code.
//   PocketBlocks binds `OnAdminAfterCreateRequest`: after a *new* admin record
//   was created it reads the new admin id (`e.Admin.Id`), clones the app
//   settings, merges the id into its own module settings and writes the merged
//   snapshot back through the app (`app.Dao().DB()` + `settings.Merge`), so the
//   instance's store knows about the new owner. A failure is surfaced as
//   `apis.NewApiError`.
//
// v0.22- → v0.42.3 mapping:
//   `app.OnAdminAfterCreateRequest().Add` → `hooks.on_record_create_success
//     .bind_tagged("_superusers", ..)`: the admin family became the
//     `_superusers` auth collection, so "after a superuser was created" is the
//     record after-create-success stage for that collection.
//   `e.Admin.Id` → `event.record.id()`.
//   `settings.Clone()` + `settings.Merge(clone)` + DB write → clone the
//     `SharedSettings` snapshot and `App::save_settings` (which publishes and
//     persists it, exactly like PocketBase's `App.Save(settings)`).

use std::sync::Arc;

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::{Corpus, Log, take};

/// Mirrors the new superuser into `settings.meta.app_name` on create success.
struct SuperuserCreateHook {
    log: Log<(String, String)>,
}

#[ferrobase_hook_derive::hook(
    module = "settings",
    RecordCreateSuccess,
    tags = ["_superusers"]
)]
impl Hook<RecordEvent> for SuperuserCreateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let created_id = ctx.event().record.id().to_owned();
        let app = ctx.app()?;
        self.log
            .lock()
            .expect("superuser create log")
            .push((created_id.clone(), app.settings().meta.app_name.clone()));

        // settings.Clone() + merge: the new owner is recorded in the same
        // snapshot the admin UI reads back.
        let mut settings = (*app.settings()).clone();
        settings.meta.app_name = format!("Store {created_id}");
        app.save_settings(settings).await?;
        Ok(())
    }
}

#[tokio::test]
async fn superuser_create_success_updates_the_settings_store() {
    // (created superuser id, app name the store had before the write)
    let seen: Log<(String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot_app(move |app| {
        superuser_create_hook_with_instance_record_create_success(
            app.hooks_mut(),
            SuperuserCreateHook { log },
        );
    })
    .await;

    let reply = corpus
        .post(
            "/api/collections/_superusers/records",
            json!({
                "email": "second-admin@example.com",
                "password": "second-password-123",
                "passwordConfirm": "second-password-123",
                "emailVisibility": true,
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "create superuser: {}", reply.text());
    let created = reply.json();
    let id = created["id"]
        .as_str()
        .expect("the create response carries the new superuser id")
        .to_owned();
    assert!(!id.is_empty());
    assert_eq!(created["email"], "second-admin@example.com");

    // The hook ran once, saw the new admin id, and the merge is what the app
    // now serves and persists.
    let seen = take(&seen);
    assert_eq!(seen.len(), 1, "one superuser create, one success event");
    assert_eq!(seen[0].0, id, "the hook sees the created admin's id");
    assert_eq!(
        seen[0].1, "Acme",
        "before the merge the store was untouched"
    );

    assert_eq!(
        corpus.app.app().settings().meta.app_name,
        format!("Store {id}"),
        "the hook's merged snapshot is the published one"
    );
    let stored = ferrobase_core::Settings::load(
        corpus.app.app().db(),
        &corpus.app.app().config().settings_encryption(),
    )
    .await
    .expect("load settings")
    .expect("stored settings");
    assert_eq!(
        stored.meta.app_name,
        format!("Store {id}"),
        "settings.Merge reached the _params row, not only memory"
    );

    let reply = corpus.get("/api/settings").await;
    assert_eq!(reply.status, 200, "read settings: {}", reply.text());
    assert_eq!(reply.json()["meta"]["appName"], format!("Store {id}"));
}
