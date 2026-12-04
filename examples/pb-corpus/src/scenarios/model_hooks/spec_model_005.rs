// id: spec-model-005
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:335 (OnModelAfterCreateError)
// design intent: `OnModelAfterCreateError` fires when a create fails (an
// immediate save failure runs it inline, a transaction rollback runs it
// deferred), and the extension gets the real error plus the attempted model so
// it can compensate. The scenario provokes a UNIQUE-index conflict: the
// callback fires once with a non-empty error, the model still reports as new,
// and the HTTP side keeps PocketBase's 400 envelope with
// `validation_not_unique` on the field.
//
// Ferrobase matches this contract on the record path: the model error slot
// fires once, `event.error` carries the pipeline failure text, and the
// attempted record has an empty `original_id()` (still new).

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelErrorEvent, ModelEvent, ModelValue};
use serde_json::json;

use crate::{boot_with_app, post_json};

use super::{Log, push, seed, snapshot, stored_count};

/// `OnModelAfterCreateError` fires once with the real error and the attempted
/// model.
struct AfterCreateErrorHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_005",
    ModelAfterCreateError,
    tags = ["spec_005"]
)]
impl Hook<ModelErrorEvent> for AfterCreateErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let record = event.model.as_record();
        let new = record.is_some_and(|record| record.original_id().is_empty());
        let title = record.map_or_else(String::new, |record| record.get_str("title"));
        push(
            &self.log,
            format!(
                "after-error:{title}:new={new}:error={}:raw={:?}",
                event.error, event.raw
            ),
        );
        Ok(())
    }
}

/// The success slot must stay silent on a failed create.
struct AfterCreateSuccessHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_005",
    ModelAfterCreateSuccess,
    tags = ["spec_005"]
)]
impl Hook<ModelEvent> for AfterCreateSuccessHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if !matches!(&ctx.event().model, ModelValue::Record(_)) {
            return Ok(());
        }
        push(&self.log, "after-success");
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_005_after_create_error_unique_conflict() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        after_create_error_hook_with_instance_model_after_create_error(
            app.hooks_mut(),
            AfterCreateErrorHook { log: log.clone() },
        );
        after_create_success_hook_with_instance_model_after_create_success(
            app.hooks_mut(),
            AfterCreateSuccessHook { log: log.clone() },
        );
    })
    .await;

    // A full single-column UNIQUE index is what PocketBase reports as
    // `validation_not_unique` before the INSERT.
    let unique = super::create_indexed_base(&app, "spec_005", "title", true).await;
    assert!(unique.unique_index_for("title").is_some());

    seed(&app, "spec_005", json!({"title": "same"})).await;
    seen.lock().expect("observation log").clear();

    let reply = post_json(
        &app,
        "/api/collections/spec_005/records",
        json!({"title": "same"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "conflicting create response: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["message"], json!("Failed to create record."));
    assert_eq!(
        body["data"]["title"]["code"],
        json!("validation_not_unique"),
        "the HTTP envelope must name the unique-field error: {body}"
    );

    let lines = snapshot(&seen);
    assert_eq!(lines.len(), 1, "exactly one after-error line: {lines:?}");
    assert!(
        lines[0].starts_with("after-error:same:new=true:error="),
        "the callback sees the attempted record still marked new: {lines:?}"
    );
    assert!(
        lines[0].contains("Failed to create record."),
        "the callback receives the real error: {lines:?}"
    );
    assert!(
        !lines.contains(&"after-success".to_owned()),
        "a failed create must not fire the success slot"
    );

    // The failed insert left exactly the seeded row.
    assert_eq!(stored_count(&app, "SELECT COUNT(*) FROM spec_005").await, 1);
    // And a normal create on the same collection still works.
    let reply = post_json(
        &app,
        "/api/collections/spec_005/records",
        json!({"title": "other"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "unrelated create response: {}",
        reply.text()
    );
}
