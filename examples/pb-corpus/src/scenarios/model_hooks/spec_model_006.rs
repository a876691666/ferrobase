// id: spec-model-006
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:375 (OnModelUpdate)
// design intent: `OnModelUpdate` is the generic two-stage update slot. Code
// before `e.Next()` runs before validation and the UPDATE and may rewrite the
// model; code after `e.Next()` runs after the UPDATE. A rewrite made in the
// before half is what the UPDATE writes, and every later execute slot observes
// the rewritten value.
//
// deviation: Ferrobase's record-path model update slots are observe-only and
// not chained (core ticket G1); `on_record_update` fires immediately before
// `on_model_update` and carries the documented write-back. This scenario
// rewrites `title` on `on_record_update` and asserts the PATCH response, the
// stored row and both model update slots all carry the rewritten value.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelEvent, ModelValue, RecordEvent};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base};

use super::patch_json;

use super::{Log, push, seed, snapshot, stored_text};

/// The documented write-back: rewrites `title` on `on_record_update` (it fires
/// immediately before `on_model_update`).
struct RecordUpdateRewriteHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_006",
    RecordUpdate,
    tags = ["spec_006"]
)]
impl Hook<RecordEvent> for RecordUpdateRewriteHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.event_mut().record.set("title", "UPDATED");
        push(&self.log, "record-before");
        Ok(())
    }
}

/// Observes the rewritten value at `on_model_update`.
struct ModelUpdateObserverHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_006",
    ModelUpdate,
    tags = ["spec_006"]
)]
impl Hook<ModelEvent> for ModelUpdateObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if !matches!(&ctx.event().model, ModelValue::Record(_)) {
            return ctx.next().await;
        }
        let title = ctx
            .event()
            .model
            .as_record()
            .map(|record| record.get_str("title"))
            .unwrap_or_default();
        push(&self.log, format!("model-update:{title}"));
        ctx.next().await
    }
}

/// Observes the rewritten value at `on_model_update_execute`.
struct ModelUpdateExecuteObserverHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_006",
    ModelUpdateExecute,
    tags = ["spec_006"]
)]
impl Hook<ModelEvent> for ModelUpdateExecuteObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if !matches!(&ctx.event().model, ModelValue::Record(_)) {
            return ctx.next().await;
        }
        let title = ctx
            .event()
            .model
            .as_record()
            .map(|record| record.get_str("title"))
            .unwrap_or_default();
        push(&self.log, format!("model-execute:{title}"));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_model_006_update_rewrites_title_before_the_update() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        record_update_rewrite_hook_with_instance_record_update(
            app.hooks_mut(),
            RecordUpdateRewriteHook { log: log.clone() },
        );
        model_update_observer_hook_with_instance_model_update(
            app.hooks_mut(),
            ModelUpdateObserverHook { log: log.clone() },
        );
        model_update_execute_observer_hook_with_instance_model_update_execute(
            app.hooks_mut(),
            ModelUpdateExecuteObserverHook { log: log.clone() },
        );
    })
    .await;

    create_base(&app, "spec_006", vec![Field::text("title")]).await;
    let id = seed(&app, "spec_006", json!({"title": "old"})).await;
    seen.lock().expect("observation log").clear();

    let reply = patch_json(
        &app,
        &format!("/api/collections/spec_006/records/{id}"),
        json!({"title": "new"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "update response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["title"],
        json!("UPDATED"),
        "the response carries the value the model before stage rewrote"
    );
    assert_eq!(
        stored_text(&app, "SELECT title FROM spec_006 LIMIT 1")
            .await
            .as_deref(),
        Some("UPDATED"),
        "the rewrite must be what the UPDATE persists"
    );
    assert_eq!(
        snapshot(&seen),
        [
            "record-before",
            "model-update:UPDATED",
            "model-execute:UPDATED"
        ],
        "both model update slots must observe only the rewritten value"
    );
}
