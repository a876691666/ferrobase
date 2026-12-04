// id: spec-model-009
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:419 (OnModelAfterUpdateError)
// design intent: `OnModelAfterUpdateError` fires when an update fails (inline
// for an immediate save failure, deferred for a transaction rollback), so an
// extension can clean up the failed path. The scenario submits an update that
// violates a UNIQUE constraint: the callback fires once with the real error and
// the HTTP side keeps the 400 envelope with `validation_not_unique`; a
// successful update never fires the error slot.
//
// Ferrobase matches this contract: the model error slot fires once with a
// non-empty error and the success slot stays silent on the failed update.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelErrorEvent, ModelEvent, ModelValue};
use serde_json::json;

use crate::boot_with_app;

use super::patch_json;

use super::{Log, create_indexed_base, push, seed, snapshot, stored_text};

/// `OnModelAfterUpdateError` fires once with the real error.
struct AfterUpdateErrorHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_009",
    ModelAfterUpdateError,
    tags = ["spec_009"]
)]
impl Hook<ModelErrorEvent> for AfterUpdateErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let title = event
            .model
            .as_record()
            .map_or_else(String::new, |record| record.get_str("title"));
        push(
            &self.log,
            format!("error:{title}:{}:raw={:?}", event.error, event.raw),
        );
        Ok(())
    }
}

/// The success slot must stay silent on a failed update.
struct AfterUpdateSuccessHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_009",
    ModelAfterUpdateSuccess,
    tags = ["spec_009"]
)]
impl Hook<ModelEvent> for AfterUpdateSuccessHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if !matches!(&ctx.event().model, ModelValue::Record(_)) {
            return Ok(());
        }
        push(&self.log, "success");
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_009_after_update_error_unique_conflict() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        after_update_error_hook_with_instance_model_after_update_error(
            app.hooks_mut(),
            AfterUpdateErrorHook { log: log.clone() },
        );
        after_update_success_hook_with_instance_model_after_update_success(
            app.hooks_mut(),
            AfterUpdateSuccessHook { log: log.clone() },
        );
    })
    .await;

    create_indexed_base(&app, "spec_009", "title", true).await;
    let first = seed(&app, "spec_009", json!({"title": "one"})).await;
    let second = seed(&app, "spec_009", json!({"title": "two"})).await;
    assert_ne!(first, second);
    seen.lock().expect("observation log").clear();

    // The conflicting update fails with PocketBase's 400 unique envelope.
    let reply = patch_json(
        &app,
        &format!("/api/collections/spec_009/records/{second}"),
        json!({"title": "one"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "conflicting update response: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["message"], json!("Failed to update record."));
    assert_eq!(
        body["data"]["title"]["code"],
        json!("validation_not_unique"),
        "the HTTP envelope must name the unique-field error: {body}"
    );
    let lines = snapshot(&seen);
    assert_eq!(lines.len(), 1, "exactly one after-error line: {lines:?}");
    assert!(
        lines[0].starts_with("error:one:Failed to update record."),
        "the callback must receive the real error and the attempted model: {lines:?}"
    );
    assert!(
        !lines.contains(&"success".to_owned()),
        "a failed update must never fire the success slot"
    );
    assert_eq!(
        stored_text(
            &app,
            &format!("SELECT title FROM spec_009 WHERE id = '{second}'"),
        )
        .await
        .as_deref(),
        Some("two"),
        "the failed update must leave the stored value untouched"
    );

    // A successful update fires the success slot and no error slot.
    seen.lock().expect("observation log").clear();
    let reply = patch_json(
        &app,
        &format!("/api/collections/spec_009/records/{second}"),
        json!({"title": "three"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "successful update response: {}",
        reply.text()
    );
    assert_eq!(
        snapshot(&seen),
        ["success"],
        "a successful update fires only the success slot"
    );
}
