// id: spec-model-002
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:280 (OnModelCreate)
// design intent: `OnModelCreate` is the two-stage generic create slot. Code
// before `e.Next()` runs before validation and the INSERT and may rewrite the
// model; code after `e.Next()` runs after the INSERT (still possibly
// uncommitted) and observes the same model object. A handler returning an error
// aborts the create, persists nothing and fires `OnModelAfterCreateError`.
//
// mapping: two facts make the rewrite and the observation the same object.
// PocketBase nests the record chain inside the model slot and passes the *same*
// `*core.Record` to both events (`core/record_model.go:75-90` builds the record
// event from the model event; `core/events.go:273-284` keeps `me.Model` and
// `re.Record` pointing at one instance), so code on either slot mutates what
// the save persists. Ferrobase fires `on_model_create` as a chain whose
// terminal default is the save body (`trigger_model_write_chain`,
// `crates/ferrobase-api/src/record_hooks.rs:858`), and carries the same
// `ModelValue::Record` through `on_record_create`.
//
// The rewrite therefore happens on `on_record_create` and the model slots match
// on the *rewritten* value: that observation is the assertion this scenario
// makes, not a second rewrite. The abort half is asserted on the model slot
// itself, where a handler error must persist nothing and fire the after-error
// slot.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{Error, ModelErrorEvent, ModelEvent, ModelValue, RecordEvent};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, post_json};

use super::{Log, push, snapshot, stored_count, stored_text};

/// The create-side rewrite (PocketBase's "before e.Next()" half).
struct RecordCreateRewriteHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_002",
    RecordCreate,
    tags = ["spec_002"]
)]
impl Hook<RecordEvent> for RecordCreateRewriteHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.event_mut().record.set("hook_flag", true);
        push(&self.log, "record-before");
        Ok(())
    }
}

/// `OnModelCreate` observes the record the create is about to persist.
struct ModelCreateObserverHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_002",
    ModelCreate,
    tags = ["spec_002"]
)]
impl Hook<ModelEvent> for ModelCreateObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        // Not a record model: nothing to observe, continue the chain.
        if let ModelValue::Record(record) = &ctx.event().model {
            let flag = record.get_bool("hook_flag");
            push(&self.log, format!("model-create:{flag}"));
        }
        ctx.next().await
    }
}

/// `OnModelCreateExecute` is the last observation before the INSERT.
struct ModelCreateExecuteObserverHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_002",
    ModelCreateExecute,
    tags = ["spec_002"]
)]
impl Hook<ModelEvent> for ModelCreateExecuteObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if let ModelValue::Record(record) = &ctx.event().model {
            let flag = record.get_bool("hook_flag");
            push(&self.log, format!("model-execute:{flag}"));
        }
        ctx.next().await
    }
}

/// The abort half: a record model reaching `OnModelCreate` fails the create.
struct ModelCreateAbortHook;

#[ferrobase_hook_derive::hook(
    module = "spec_model_002",
    ModelCreate,
    tags = ["spec_002_abort"]
)]
impl Hook<ModelEvent> for ModelCreateAbortHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if matches!(&ctx.event().model, ModelValue::Record(_)) {
            return Err(hook_error("create aborted by model hook"));
        }
        ctx.next().await
    }
}

/// The after-error slot that observes the abort.
struct ModelCreateErrorObserverHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_002",
    ModelAfterCreateError,
    tags = ["spec_002_abort"]
)]
impl Hook<ModelErrorEvent> for ModelCreateErrorObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let new = event
            .model
            .as_record()
            .is_some_and(|record| record.original_id().is_empty());
        push(&self.log, format!("after-error:new={new}:{}", event.error));
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_002_create_slot_rewrites_then_observes_and_aborts() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        record_create_rewrite_hook_with_instance_record_create(
            app.hooks_mut(),
            RecordCreateRewriteHook { log: log.clone() },
        );
        model_create_observer_hook_with_instance_model_create(
            app.hooks_mut(),
            ModelCreateObserverHook { log: log.clone() },
        );
        model_create_execute_observer_hook_with_instance_model_create_execute(
            app.hooks_mut(),
            ModelCreateExecuteObserverHook { log: log.clone() },
        );
        // The abort half: a failing `OnModelCreate` fires the error slot and
        // writes nothing.
        model_create_abort_hook_with_instance_model_create(app.hooks_mut(), ModelCreateAbortHook);
        model_create_error_observer_hook_with_instance_model_after_create_error(
            app.hooks_mut(),
            ModelCreateErrorObserverHook { log: log.clone() },
        );
    })
    .await;

    create_base(
        &app,
        "spec_002",
        vec![Field::text("title"), Field::bool("hook_flag")],
    )
    .await;
    create_base(
        &app,
        "spec_002_abort",
        vec![Field::text("title"), Field::bool("hook_flag")],
    )
    .await;
    seen.lock().expect("observation log").clear();

    // The rewrite is visible to the returned record and the stored row, and
    // every model slot observed the same rewritten object.
    let reply = post_json(
        &app,
        "/api/collections/spec_002/records",
        json!({"title": "hi"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "create response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["hook_flag"],
        json!(true),
        "the response must carry the rewritten model value"
    );
    assert_eq!(
        stored_text(&app, "SELECT title FROM spec_002 LIMIT 1")
            .await
            .as_deref(),
        Some("hi")
    );
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM spec_002 WHERE hook_flag = 1").await,
        1,
        "the rewrite must be persisted"
    );
    assert_eq!(
        snapshot(&seen),
        ["record-before", "model-create:true", "model-execute:true",],
        "the model slots must see the same already-rewritten object"
    );

    // The abort path keeps the record-create envelope, writes nothing, and
    // fires the model after-error slot with the original model still `new`.
    seen.lock().expect("observation log").clear();
    let reply = post_json(
        &app,
        "/api/collections/spec_002_abort/records",
        json!({"title": "never"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "aborted create response: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!("Failed to create record."));
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM spec_002_abort").await,
        0,
        "an aborted OnModelCreate must persist nothing"
    );
    let abort_lines = snapshot(&seen);
    assert_eq!(
        abort_lines.len(),
        1,
        "one after-error line: {abort_lines:?}"
    );
    assert!(
        abort_lines[0].starts_with("after-error:new=true:create aborted by model hook"),
        "the error slot must carry the real error and the still-new model: {abort_lines:?}"
    );
}
