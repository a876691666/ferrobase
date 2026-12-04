// id: spec-settings-003
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/settings_query.go#L47-L47
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/settings_query.go:47
// go: `App.Settings()` is replaced by a new snapshot and `OnSettingsReload`
//     fires. Extensions that derive state from settings (rate limiter, cron,
//     mailer) rebuild it from the published snapshot; the hook sees the old and
//     the new value so it can diff them.
//
// Design intent: a plugin re-reads `app.settings()` after every reload. The
// scenario PATCHes `meta.appName`, asserts the hook fires exactly once with
// `source == Save`, and that the value `app.settings()` returns inside the hook
// is already the new one (Ferrobase publishes the snapshot before the trigger,
// so `event.old` is the only way to see the previous value).
//
// Mapping note: Ferrobase's `SettingsEvent` is a plain trigger with no
// `e.Next()` (PocketBase's trigger hands the reload itself to `e.Next()`), so
// the Go "read before next / after next" pair collapses to `event.old` versus
// `event.new`/`app.settings()`.

use std::sync::Arc;

use ferrobase_core::SettingsReloadSource;
use serde_json::json;

use super::{Corpus, Log, take};

/// Flattens the reload event into `(source, old name, new name, live app name)`.
type Entry = (&'static str, String, String, String);

fn source_label(source: SettingsReloadSource) -> &'static str {
    match source {
        SettingsReloadSource::Bootstrap => "bootstrap",
        SettingsReloadSource::Reload => "reload",
        SettingsReloadSource::Save => "save",
    }
}

#[tokio::test]
async fn spec_settings_base_003() {
    let seen: Log<Entry> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_settings_reload.bind(move |event| {
            // The snapshot the app serves inside the hook — the value a plugin
            // rebuilding its state from `app.settings()` would read.
            let live = event
                .app
                .as_ref()
                .and_then(|handle| handle.upgrade())
                .map(|app| app.settings().meta.app_name.clone())
                .unwrap_or_default();
            let entry = (
                source_label(event.source),
                event.old.meta.app_name.clone(),
                event.new.meta.app_name.clone(),
                live,
            );
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("settings reload log").push(entry);
                Ok(())
            })
        });
    })
    .await;

    // Binding before bootstrap: the initial load fires the hook too. The
    // bootstrap event carries no live app handle yet (`event.app` is installed
    // by the composition root after the load), so `live` is empty there.
    assert_eq!(
        take(&seen),
        vec![(
            "bootstrap",
            "Acme".to_owned(),
            "Acme".to_owned(),
            String::new()
        )],
        "bootstrap publishes the default snapshot"
    );

    let reply = corpus
        .patch("/api/settings", json!({"meta": {"appName": "Reloaded"}}))
        .await;
    assert_eq!(reply.status, 200, "settings PATCH: {}", reply.text());
    assert_eq!(reply.json()["meta"]["appName"], "Reloaded");

    let seen = take(&seen);
    assert_eq!(seen.len(), 2, "one save reload: {seen:?}");
    assert_eq!(
        seen[1],
        (
            "save",
            "Acme".to_owned(),
            "Reloaded".to_owned(),
            "Reloaded".to_owned()
        ),
        "the event carries the old snapshot and the already-published new one"
    );
    assert_eq!(
        corpus.app.app().settings().meta.app_name,
        "Reloaded",
        "the live snapshot is the persisted one"
    );
}
