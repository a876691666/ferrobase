// id: set-007
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase
//   (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// path: apis/settings.go:57-75
// go:
//   if err := e.BindBody(&event.NewSettings); err != nil {
//       return e.BadRequestError("An error occurred while loading the submitted data.", err)
//   }
//   return e.App.OnSettingsUpdateRequest().Trigger(event, func(e *core.SettingsUpdateRequestEvent) error {
//       err := e.App.Save(e.NewSettings)
//       if err != nil {
//           return e.BadRequestError("An error occurred while saving the new settings.", err)
//       }
//       return execAfterSuccessTx(true, e.App, func() error {
//           appSettings, err := e.App.Settings().Clone()
//           if err != nil { return e.InternalServerError("Failed to clone app settings.", err) }
//           return e.JSON(http.StatusOK, appSettings)
//       })
//   })
//
// Mapping: `e.NewSettings` is a mutable pointer — the hook may replace the
// snapshot and PocketBase saves the replacement. Ferrobase exposes the same
// contract as `SettingsUpdateRequestEvent::new` (assigning to it replaces the
// snapshot that is validated and persisted) plus the terminal `next()` that
// runs `Settings.Validate` + `App::save_settings`; the response is the stored
// snapshot, exactly like `e.Settings().Clone()` above.

use std::sync::Arc;

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{Corpus, Log, take};

#[tokio::test]
async fn settings_update_request_persists_the_new_snapshot() {
    // (old app name, submitted app name, name the handler forced)
    let seen: Log<(String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_settings_update_request.bind(move |event| {
            let old = event.old.meta.app_name.clone();
            let submitted = event.new.meta.app_name.clone();
            // e.NewSettings is mutable: replace the whole snapshot, not a patch.
            let mut replacement = (*event.new).clone();
            replacement.meta.app_name = format!("{submitted} (saved)");
            event.new = Arc::new(replacement);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("settings update log")
                    .push((old, submitted));
                // `next()` is PocketBase's `e.Next()`: validate + save the
                // snapshot currently in `event.new`.
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus
        .patch("/api/settings", json!({"meta": {"appName": "Patched"}}))
        .await;
    assert_eq!(reply.status, 200, "settings PATCH: {}", reply.text());
    assert_eq!(
        reply.json()["meta"]["appName"],
        "Patched (saved)",
        "the response must be the stored snapshot, not the submitted body"
    );

    // event.old is the pre-PATCH snapshot; event.new is the merged body.
    assert_eq!(
        take(&seen),
        vec![("Acme".to_owned(), "Patched".to_owned())],
        "the update hook fires once with the merged snapshot"
    );

    // The handler's replacement is the one validated and persisted.
    assert_eq!(corpus.app.app().settings().meta.app_name, "Patched (saved)");
    let stored = ferrobase_core::Settings::load(
        corpus.app.app().db(),
        &corpus.app.app().config().settings_encryption(),
    )
    .await
    .expect("load settings")
    .expect("stored settings");
    assert_eq!(
        stored.meta.app_name, "Patched (saved)",
        "e.NewSettings replacement must reach the _params row"
    );

    let reply = corpus.get("/api/settings").await;
    assert_eq!(reply.status, 200, "read settings: {}", reply.text());
    assert_eq!(reply.json()["meta"]["appName"], "Patched (saved)");
}
