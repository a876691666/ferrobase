// id: set-001
// source: pedrozadotdev/pocketblocks
//   https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L95-L106
//   (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go: AGPL source — behaviour summary only, never quoted code.
//   PocketBlocks binds `OnSettingsBeforeUpdateRequest`. The handler diffs the
//   pre-update settings (`e.OldSettings`) against the merged snapshot
//   (`e.NewSettings`); when the base URL that every outgoing mail action link is
//   built from changed, it rejects the request with
//   `apis.NewBadRequestError(...)`, so `PATCH /api/settings` answers `400` and
//   the new snapshot is never validated or saved.
//
// v0.22- → v0.42.3 mapping:
//   `app.OnSettingsBeforeUpdateRequest().Add` → `hooks.on_settings_update_request.bind`
//     (Ferrobase triggers it from `PATCH /api/settings` after the body was bound
//     and merged, before `Settings.Validate`/`Save` — the same stage).
//   `e.OldSettings` / `e.NewSettings` → `event.old` / `event.new`.
//   `apis.NewBadRequestError(message, nil)` → `Error::api(400, message, json!({}))`
//     (a typed hook error is rendered verbatim, status/message/data included).

use ferrobase_core::{ChainEvent, Error};
use serde_json::json;

use super::{Corpus, Log, take};

#[tokio::test]
async fn settings_update_rejects_a_changed_mail_action_url() {
    // Every event records the (old, new) mail-action base URL the handler saw.
    let seen: Log<(String, String)> = Log::default();
    let log = std::sync::Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_settings_update_request.bind(move |event| {
            let old_url = event.old.meta.app_url.clone();
            let new_url = event.new.meta.app_url.clone();
            let rejected = old_url != new_url;
            let log = std::sync::Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("settings update log")
                    .push((old_url, new_url));
                if rejected {
                    return Err(Error::api(
                        400,
                        "Mail action URLs cannot be changed.",
                        json!({}),
                    ));
                }
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    // A PATCH that leaves the mail-action base URL alone still works.
    let reply = corpus
        .patch("/api/settings", json!({"meta": {"appName": "Corpus"}}))
        .await;
    assert_eq!(reply.status, 200, "accepted PATCH: {}", reply.text());
    assert_eq!(reply.json()["meta"]["appName"], "Corpus");

    // Changing `meta.appURL` (the prefix of every action link) is rejected by
    // the hook before Validate/Save, so the PATCH never reaches the store.
    let reply = corpus
        .patch(
            "/api/settings",
            json!({"meta": {"appURL": "https://other.example"}}),
        )
        .await;
    assert_eq!(reply.status, 400, "rejected PATCH: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["status"], 400);
    assert_eq!(
        body["message"], "Mail action URLs cannot be changed.",
        "the hook's typed error is rendered verbatim: {body}"
    );
    assert_eq!(
        body["data"],
        json!({}),
        "PocketBase's NewBadRequestError(message, nil) carries an empty data object"
    );

    // Neither the in-memory snapshot nor the persisted row changed.
    assert_eq!(
        corpus.app.app().settings().meta.app_url,
        "http://localhost:8090"
    );
    let stored = ferrobase_core::Settings::load(
        corpus.app.app().db(),
        &corpus.app.app().config().settings_encryption(),
    )
    .await
    .expect("load settings")
    .expect("stored settings");
    assert_eq!(stored.meta.app_url, "http://localhost:8090");
    assert_eq!(stored.meta.app_name, "Corpus");

    assert_eq!(
        take(&seen),
        vec![
            (
                "http://localhost:8090".to_owned(),
                "http://localhost:8090".to_owned()
            ),
            (
                "http://localhost:8090".to_owned(),
                "https://other.example".to_owned()
            ),
        ],
        "the hook must see old/new on every PATCH"
    );
}
