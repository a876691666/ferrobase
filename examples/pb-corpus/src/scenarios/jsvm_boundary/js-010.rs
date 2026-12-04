// id: js-010
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/superusers.pb.js#L100-L107
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). `onRecordCreateExecute`
//     on the superusers collection: when the submitted record has no `active`
//     value yet, the hook forces it to `true`, so both API and CLI/`$app.save`
//     creates land with an active account.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `onRecordCreateExecute` → `hooks.on_record_create_execute`, the
// documented write-back slot ("force a field after validation"). The JS hook's
// mutation is what the INSERT writes, and the slot fires for **both** entry
// points because the HTTP handler and `RecordService::save` share one record
// pipeline — which is what this scenario asserts (two creates, two hook runs).

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::boot_with_app;
use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_api::plugin_api::Record;
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Create-execute hook runs; the two creates below must both be observed.
static HOOK_RUNS: AtomicUsize = AtomicUsize::new(0);

/// Defaults `active` before the INSERT.
///
/// Stateless on purpose: the counter is a process-wide `static`, so `Default`
/// plus `default` installs it by selector without a caller-built instance.
#[derive(Default)]
struct DefaultActiveHook;

#[ferrobase_hook_derive::hook(
    module = "jsvm-boundary",
    RecordCreateExecute,
    tags = ["accounts"],
    default
)]
impl Hook<RecordEvent> for DefaultActiveHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // `if (e.Record.get('active') === null) e.Record.set('active', true)`
        let event = ctx.event_mut();
        if event.record.get("active").is_null() {
            event.record.set("active", true);
        }
        HOOK_RUNS.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn js_010_create_execute_defaults_active_for_http_and_service_saves() {
    let app = boot_with_app(|app| {
        app.install_hooks(
            &[&DEFAULT_ACTIVE_HOOK_RECORD_CREATE_EXECUTE_DECL],
            &Selector::module("jsvm-boundary"),
        );
    })
    .await;
    let collection = create_base(
        &app,
        "accounts",
        vec![Field::text("email"), Field::bool("active")],
    )
    .await;

    // 1. The HTTP path (`POST .../records`, the admin UI / API entry point).
    let reply = crate::post_json(
        &app,
        "/api/collections/accounts/records",
        json!({ "email": "api@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json()["active"],
        json!(true),
        "the execute hook's default is the written value"
    );
    let api_id = reply.json()["id"].as_str().expect("created id").to_owned();

    // 2. The `$app.save` path: the Rust extension calls the same pipeline.
    let mut record = Record::new(collection);
    record.set("email", "service@corpus.local");
    let outcome = app
        .app()
        .record_service()
        .save(&mut record, None)
        .await
        .expect("save through the record service");
    assert!(outcome.created, "the service call performed a create");
    assert!(outcome.record.get_bool("active"));
    let service_id = outcome.record.id().to_owned();
    assert_ne!(api_id, service_id);

    assert_eq!(
        HOOK_RUNS.load(Ordering::SeqCst),
        2,
        "on_record_create_execute fires once per create, for both entry points"
    );

    // Both rows persisted the defaulted value. `active` is a bool column, so it
    // is stored as SQLite's `1`/`0` integer.
    for id in [api_id, service_id] {
        assert_eq!(
            find_first_i64(
                app.app(),
                "SELECT `active` FROM `accounts` WHERE `id` = ?1",
                &id
            )
            .await,
            Some(1),
            "record {id} was stored active"
        );
    }

    // An explicit value survives: the hook only fills the missing case.
    let reply = crate::post_json(
        &app,
        "/api/collections/accounts/records",
        json!({ "email": "inactive@corpus.local", "active": false }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["active"], json!(false));
}
