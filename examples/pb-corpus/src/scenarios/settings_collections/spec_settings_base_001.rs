// id: spec-settings-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/settings.go#L34-L34
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/settings.go:34
// go: `GET /api/settings` fires `OnSettingsListRequest` with a *clone* of the
//     current settings before the response is written. A handler may redact or
//     inject read-only derived fields in `e.Settings`; the stored snapshot is
//     untouched. The serializer also strips secrets (`smtp.password` is never
//     sent, even when one is stored).
//
// Design intent: an admin panel brands the instance and hides a credential from
// the settings response, while the mailer keeps using the real value. The
// scenario stores a password through `PATCH /api/settings` first, then asserts
// three things at once: the hook's edit is what the client receives, the
// response never carries the password, and `app.settings()` still holds both
// the stored name and the stored password (clone semantics).

use std::sync::Arc;

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_settings_base_001() {
    // (actor id, app name the hook was handed) — one entry per `GET /api/settings`.
    let seen: Log<(String, String)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_settings_list_request.bind(move |event| {
            let entry = (
                event
                    .actor
                    .as_ref()
                    .map(|actor| actor.id.clone())
                    .unwrap_or_default(),
                event.settings.meta.app_name.clone(),
            );
            // The event carries a clone: brand it and hide the credential in it.
            let mut view = (*event.settings).clone();
            view.meta.app_name = format!("{} (corpus)", view.meta.app_name);
            view.smtp.password.clear();
            event.settings = Arc::new(view);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("settings list log").push(entry);
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    // Persist a credential so the clone check has something to protect.
    let reply = corpus
        .patch(
            "/api/settings",
            json!({"smtp": {"password": "corpus-smtp-secret"}}),
        )
        .await;
    assert_eq!(reply.status, 200, "settings PATCH: {}", reply.text());

    let reply = corpus.get("/api/settings").await;
    assert_eq!(reply.status, 200, "settings GET: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["meta"]["appName"], "Acme (corpus)",
        "the hook-edited clone is what the client receives: {body}"
    );
    assert!(
        body["smtp"].get("password").is_none(),
        "a stored credential is never serialized: {body}"
    );

    // The edit was response-only: the app keeps the stored snapshot.
    assert_eq!(
        corpus.app.app().settings().meta.app_name,
        "Acme",
        "the list hook must not persist the branded name"
    );
    assert_eq!(
        corpus.app.app().settings().smtp.password,
        "corpus-smtp-secret",
        "the list hook must not clear the password the mailer reads"
    );

    assert_eq!(
        take(&seen),
        vec![("corpus_superuser".to_owned(), "Acme".to_owned())],
        "one list hook per GET, carrying the stored snapshot and the superuser actor"
    );
}
