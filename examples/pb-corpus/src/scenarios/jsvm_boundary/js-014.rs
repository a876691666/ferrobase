// id: js-014
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/mfa.pb.js#L12-L36
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). Two tagged hooks —
//     `onRecordCreate` and `onRecordUpdate` — compare `record.original()` with the
//     incoming value: on create the original snapshot is empty, on update it
//     holds the previously stored row, and the hook logs the transition before
//     calling `e.next()`.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `onRecordCreate`/`onRecordUpdate(tag)` → `hooks.on_record_create` /
// `hooks.on_record_update` bound with `bind_tagged(<collection>, ..)` (the tag
// form). `record.original()` → `Record::original()` (the loaded snapshot) and
// `record.get(...)` → `Record::get`. The hooks are observe-only here, matching
// the JS handler, which logs and forwards.
//
// Deviation (deviation:update-hook-original-empty) — CLOSED: PocketBase's
// update handler loads the stored row and then loads the submitted values onto
// it before `OnRecordUpdate` fires (`apis/record_crud.go:453-490`,
// `forms/record_upsert.go:89`), so `record.Original()` holds the previous row.
// Ferrobase now hands the `on_record_update` event the loaded row with the patch
// applied (`crates/ferrobase-api/src/record_hooks.rs::merged_update_record`, and
// `crates/ferrobase-api/src/records.rs:1971-1989`), so its `original()` is the
// stored row and the update snapshot matches PocketBase. The create snapshot
// matches PocketBase as well (empty).

use crate::boot_with_app;
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// One `(stage, old, new)` transition the hooks observed.
type Transition = (String, String, String);

/// Reads one `(stage, old, new)` transition off the event.
fn transition(stage: &str, event: &RecordEvent) -> Transition {
    let old = event
        .record
        .original()
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let new = event.record.get_str("label");
    (stage.to_owned(), old, new)
}

/// `onRecordCreate` on `mfa`: the original snapshot is empty here.
struct CreateSnapshotHook {
    log: Arc<Mutex<Vec<Transition>>>,
}

#[ferrobase_hook_derive::hook(module = "jsvm-boundary", RecordCreate, tags = ["mfa"])]
impl Hook<RecordEvent> for CreateSnapshotHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let entry = transition("create", ctx.event());
        self.log.lock().expect("transition log").push(entry);
        Ok(())
    }
}

/// `onRecordUpdate` on `mfa`: the original snapshot holds the stored row.
struct UpdateSnapshotHook {
    log: Arc<Mutex<Vec<Transition>>>,
}

#[ferrobase_hook_derive::hook(module = "jsvm-boundary", RecordUpdate, tags = ["mfa"])]
impl Hook<RecordEvent> for UpdateSnapshotHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let entry = transition("update", ctx.event());
        self.log.lock().expect("transition log").push(entry);
        Ok(())
    }
}

#[tokio::test]
async fn js_014_hooks_read_the_original_snapshot_on_create_and_update() {
    let seen: Arc<Mutex<Vec<Transition>>> = Arc::default();
    let (create_log, update_log) = (Arc::clone(&seen), Arc::clone(&seen));
    let app = boot_with_app(move |app| {
        // `onRecordCreate` / `onRecordUpdate` are two slots, and `#[hook]` is a
        // per-type impl, so each gets its own struct.
        create_snapshot_hook_with_instance_record_create(
            app.hooks_mut(),
            CreateSnapshotHook { log: create_log },
        );
        update_snapshot_hook_with_instance_record_update(
            app.hooks_mut(),
            UpdateSnapshotHook { log: update_log },
        );
    })
    .await;
    create_base(&app, "mfa", vec![Field::text("label")]).await;

    let reply = crate::post_json(
        &app,
        "/api/collections/mfa/records",
        json!({ "label": "first" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let id = reply.json()["id"].as_str().expect("created id").to_owned();

    let reply = app
        .oneshot(
            http::Method::PATCH,
            &format!("/api/collections/mfa/records/{id}"),
            Some(json!({ "label": "second" })),
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    let transitions = seen.lock().expect("transition log").clone();
    assert_eq!(
        transitions,
        vec![
            ("create".to_owned(), String::new(), "first".to_owned()),
            // PocketBase: ("update", "first", "second") — the before slot sees
            // the loaded row (the original snapshot) with the patch applied.
            ("update".to_owned(), "first".to_owned(), "second".to_owned()),
        ],
        "the create snapshot is empty; the update snapshot holds the stored row"
    );

    // The update hook only observed: the submitted value is what persisted.
    assert_eq!(
        find_first_string(app.app(), "SELECT `label` FROM `mfa` WHERE `id` = ?1", &id)
            .await
            .as_deref(),
        Some("second")
    );
}
