// id: spec-settings-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/settings.go#L61-L61
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/settings.go:61
// go: `PATCH /api/settings` fires `OnSettingsUpdateRequest` with both
//     `e.OldSettings` and `e.NewSettings` (the submitted patch merged over the
//     current snapshot) before anything is validated or saved. A handler may
//     audit the delta, replace `e.NewSettings`, or take over persistence: a
//     handler that answers the request itself and does not call `e.Next()`
//     skips `App.Save` entirely.
//
// Design intent: a change-audit plugin records every `meta.appName` delta and
// the dashboard's read-only "preview" mode answers the PATCH without touching
// the database. The scenario asserts both shapes: first PATCH audits the delta
// and goes through the default save; the second one stops the chain, answers
// PocketBase's empty `200 OK`, and leaves the stored name untouched.
//
// Mapping note: Ferrobase's response slot is not constructible from this crate
// (no `axum` dependency), so "answered without calling next" is asserted through
// the observable contract it shares with PocketBase: `200` with an empty body
// and no persistence.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_settings_base_002() {
    // (old app name, new app name) — one entry per PATCH.
    let seen: Log<(String, String)> = Log::default();
    let log = Arc::clone(&seen);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_settings_update_request.bind(move |event| {
            let entry = (
                event.old.meta.app_name.clone(),
                event.new.meta.app_name.clone(),
            );
            let call = counter.fetch_add(1, Ordering::SeqCst);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("settings update log").push(entry);
                if call == 0 {
                    // Audit only: let the default validate/save/serialize run.
                    event.next().await?;
                }
                // Second PATCH: stop the chain. PocketBase answers the empty
                // `200 OK` and `App.Save` never runs.
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus
        .patch("/api/settings", json!({"meta": {"appName": "Audited"}}))
        .await;
    assert_eq!(reply.status, 200, "audited PATCH: {}", reply.text());
    assert_eq!(
        reply.json()["meta"]["appName"],
        "Audited",
        "the default save is what the first handler let through"
    );
    assert_eq!(corpus.app.app().settings().meta.app_name, "Audited");

    let reply = corpus
        .patch("/api/settings", json!({"meta": {"appName": "TakenOver"}}))
        .await;
    assert_eq!(reply.status, 200, "taken-over PATCH: {}", reply.text());
    assert_eq!(
        reply.text(),
        "",
        "a handler that never calls next answers the empty 200 body"
    );
    assert_eq!(
        corpus.app.app().settings().meta.app_name,
        "Audited",
        "the skipped chain must not persist the second patch"
    );

    assert_eq!(
        take(&seen),
        vec![
            ("Acme".to_owned(), "Audited".to_owned()),
            ("Audited".to_owned(), "TakenOver".to_owned()),
        ],
        "the audit hook sees the old snapshot and the post-merge new one"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2, "one event per PATCH");
}
