// id: set-005
// source: pedrozadotdev/pocketblocks
//   https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L205-L219
//   (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go: AGPL source — behaviour summary only, never quoted code.
//   PocketBlocks binds `OnSettingsAfterUpdateRequest`: once
//   `PATCH /api/settings` has saved the new snapshot it clones
//   `app.Settings()` and refreshes its own cached store with it, so the
//   instance's mail/backup/rate-limit view follows the admin's change.
//
// v0.22- → v0.42.3 mapping:
//   `app.OnSettingsAfterUpdateRequest().Add` → `hooks.on_settings_reload.bind`:
//     Ferrobase's documents carry no "after update request" slot; the
//     equivalent signal is the reload hook with `source == Save`, which fires at
//     the end of `App::save_settings` after the new `Arc<Settings>` is visible
//     through `App::settings` (PocketBase's `OnSettingsReload` on the save path).
//   `core.SettingsUpdateEvent` → `SettingsEvent { old, new, source }`.
//   `app.Settings().Clone()` → `(*event.new).clone()` / `App::settings`.
//   `app.Dao().DB()` refresh → the snapshot is already published when the hook
//     runs, so a handler may read `App::settings` directly.

use std::sync::Arc;

use serde_json::json;

use super::{Corpus, Log, take};

/// Flattens the reload event into `(source, old app name, new app name)`.
fn source_label(source: ferrobase_core::SettingsReloadSource) -> &'static str {
    match source {
        ferrobase_core::SettingsReloadSource::Bootstrap => "bootstrap",
        ferrobase_core::SettingsReloadSource::Reload => "reload",
        ferrobase_core::SettingsReloadSource::Save => "save",
    }
}

#[tokio::test]
async fn settings_after_update_refreshes_the_cached_store() {
    let seen: Log<(String, String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_settings_reload.bind(move |event| {
            let entry = (
                source_label(event.source).to_owned(),
                event.old.meta.app_name.clone(),
                event.new.meta.app_name.clone(),
            );
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("settings reload log").push(entry);
                Ok(())
            })
        });
    })
    .await;

    // Binding happens before bootstrap, so the hook also sees the initial load.
    let bootstrap = take(&seen);
    assert_eq!(
        bootstrap,
        vec![("bootstrap".to_owned(), "Acme".to_owned(), "Acme".to_owned())],
        "the hook is live for the bootstrap load too"
    );

    let reply = corpus
        .patch("/api/settings", json!({"meta": {"appName": "Refreshed"}}))
        .await;
    assert_eq!(reply.status, 200, "settings PATCH: {}", reply.text());
    assert_eq!(reply.json()["meta"]["appName"], "Refreshed");

    let seen = take(&seen);
    assert_eq!(seen.len(), 2, "one reload per save: {seen:?}");
    assert_eq!(
        seen[1],
        ("save".to_owned(), "Acme".to_owned(), "Refreshed".to_owned()),
        "the after-update signal carries the old and the published snapshot"
    );

    // The store the plugin refreshes from is already the new one.
    assert_eq!(corpus.app.app().settings().meta.app_name, "Refreshed");
    let stored = ferrobase_core::Settings::load(
        corpus.app.app().db(),
        &corpus.app.app().config().settings_encryption(),
    )
    .await
    .expect("load settings")
    .expect("stored settings");
    assert_eq!(stored.meta.app_name, "Refreshed");
}
