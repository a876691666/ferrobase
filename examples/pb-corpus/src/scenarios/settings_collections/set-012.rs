// id: set-012
// source: rubenbe/opensoho
//   https://github.com/rubenbe/opensoho
//   (AGPL-3.0-only, aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664)
// go: AGPL source — behaviour summary only, never quoted code.
//   Opensoho binds `OnSettingsListRequest` to brand the admin UI: the handler
//   edits the `Meta.AppName` of the settings snapshot that is about to be
//   returned, so the instance presents the project's own name while the stored
//   settings keep PocketBase's default. `GET /api/settings` therefore answers
//   with the rewritten name.
//
// Mapping: `app.OnSettingsListRequest().BindFunc` →
//   `hooks.on_settings_list_request.bind`. Ferrobase triggers it from
//   `GET /api/settings` after the current snapshot was cloned and before the
//   response is serialized; assigning to `event.settings` replaces the snapshot
//   the terminal handler serializes, which is the same "clone then edit" shape
//   as `e.Settings.Meta.AppName = ...` (the event holds a clone, so the stored
//   settings are untouched).

use std::sync::Arc;

use ferrobase_core::ChainEvent;

use super::{Corpus, Log, take};

#[tokio::test]
async fn settings_list_request_overrides_the_app_name() {
    // (actor id, method, app name the snapshot had before the override)
    let seen: Log<(String, String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_settings_list_request.bind(move |event| {
            let entry = (
                event
                    .actor
                    .as_ref()
                    .map(|actor| actor.id.clone())
                    .unwrap_or_default(),
                event.context.method.clone(),
                event.settings.meta.app_name.clone(),
            );
            // The event carries a clone: edit it and let the terminal serializer
            // return the branded snapshot.
            let mut branded = (*event.settings).clone();
            branded.meta.app_name = "Opensoho".to_owned();
            event.settings = Arc::new(branded);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("settings list log").push(entry);
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus.get("/api/settings").await;
    assert_eq!(reply.status, 200, "read settings: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["meta"]["appName"], "Opensoho",
        "the list hook's snapshot is what the client receives: {body}"
    );
    // Only the branded field changed: the rest of the snapshot is the stored one.
    assert_eq!(body["meta"]["senderName"], "Support");
    assert_eq!(body["meta"]["appURL"], "http://localhost:8090");

    // The override is response-only; the app keeps serving the stored name.
    assert_eq!(corpus.app.app().settings().meta.app_name, "Acme");

    assert_eq!(
        take(&seen),
        vec![(
            "corpus_superuser".to_owned(),
            "GET".to_owned(),
            "Acme".to_owned()
        )],
        "the hook sees the stored snapshot once, with the superuser actor"
    );
}
