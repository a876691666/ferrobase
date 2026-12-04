// id: spec-model-001
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:252 (OnModelValidate)
// design intent: any model about to be validated fires `OnModelValidate`, so an
// extension can rewrite a field (or append a cross-field rule) before the
// default field validation and the INSERT; the rewritten value is what gets
// persisted. The scenario rewrites `title` to upper case and asserts the 200
// response and the stored row both carry the upper-cased value.
//
// deviation: Ferrobase's record-path model slots are observe-only (the model
// event owns a copy; "a mutation made on the model event does not reach the
// write", `crates/ferrobase-api/tests/model_hooks.rs`). The documented
// write-back stage at exactly this point is `on_record_validate`, which fires
// immediately after `on_model_validate` and before the schema pass
// (`crates/ferrobase-api/src/record_hooks.rs`). This scenario binds both: the
// model slot watches the submitted value, the record validate slot performs the
// rewrite, and the default field validation runs on the rewritten value. The
// model-slot write-back is core ticket G1.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelEvent, ModelValue, RecordEvent};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, post_json};

use super::{Log, push, snapshot, stored_text};

/// The model-side observer: sees the submitted value before the rewrite.
struct ValidateObserverHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_001",
    ModelValidate,
    tags = ["spec_001"]
)]
impl Hook<ModelEvent> for ValidateObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        // A collection save reaches the same slot with a Collection payload and
        // owns a chain: it must call `next()` to save.
        if !matches!(ctx.event().model, ModelValue::Record(_)) {
            return ctx.next().await;
        }
        let title = ctx
            .event()
            .model
            .as_record()
            .map(|record| record.get_str("title"))
            .unwrap_or_default();
        push(&self.log, format!("model-validate:{title}"));
        ctx.next().await
    }
}

/// The documented write-back slot: rewrites `title` before the schema pass.
struct ValidateRewriteHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_001",
    RecordValidate,
    tags = ["spec_001"]
)]
impl Hook<RecordEvent> for ValidateRewriteHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let submitted = ctx.event().record.get_str("title");
        // The write-back slot: the value the schema pass below validates and
        // the INSERT persists.
        ctx.event_mut()
            .record
            .set("title", submitted.to_uppercase());
        push(&self.log, format!("record-validate:{submitted}"));
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_001_validate_rewrites_title_before_persistence() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        validate_observer_hook_with_instance_model_validate(
            app.hooks_mut(),
            ValidateObserverHook { log: log.clone() },
        );
        validate_rewrite_hook_with_instance_record_validate(
            app.hooks_mut(),
            ValidateRewriteHook { log: log.clone() },
        );
    })
    .await;

    create_base(&app, "spec_001", vec![Field::text("title")]).await;

    let reply = post_json(
        &app,
        "/api/collections/spec_001/records",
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
        reply.json()["title"],
        json!("HI"),
        "the response must carry the rewritten title"
    );
    assert_eq!(
        stored_text(&app, "SELECT title FROM spec_001 LIMIT 1")
            .await
            .as_deref(),
        Some("HI"),
        "the rewrite must be persisted, proving it ran before the INSERT"
    );

    // Both slots observed the submitted value in the documented order.
    assert_eq!(
        snapshot(&seen),
        ["model-validate:hi", "record-validate:hi"],
        "OnModelValidate must run before the write-back validate stage"
    );
}
