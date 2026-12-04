// id: spec-model-010
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:117 (OnModelDelete)
// design intent: `OnModelDelete` is the generic delete slot. Before `e.Next()`
// it runs earlier than the internal delete checks, after it runs later than the
// DELETE (possibly uncommitted). The event carries the targeted model, so an
// extension can record/replace the id; a handler error aborts the delete with
// PocketBase's 400 delete envelope and the row remains.
//
// Ferrobase matches the observable contract here: the slot fires once with the
// target id, a successful delete removes the row, and a handler error keeps it.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{Error, ModelErrorEvent, ModelEvent};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get, post_json};

use super::{Log, delete, push, seed, snapshot, stored_count};

/// `OnModelDelete` observes the target id before the DELETE runs.
struct ModelDeleteObserverHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_010",
    ModelDelete,
    tags = ["spec_010"]
)]
impl Hook<ModelEvent> for ModelDeleteObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let line = format!(
            "delete:{}:{}",
            ctx.event().model.table_name(),
            ctx.event().model.model_id()
        );
        push(&self.log, line);
        // PocketBase's delete body is the chain's terminal one-off handler
        // (`core/db.go:117-129`): a handler that observes the target must still
        // `e.Next()` for the `DELETE` to run (`tools/hook/hook.go:152-173`).
        ctx.next().await
    }
}

/// The abort half: a handler error stops the delete.
struct ModelDeleteAbortHook;

#[ferrobase_hook_derive::hook(
    module = "spec_model_010",
    ModelDelete,
    tags = ["spec_010_abort"]
)]
impl Hook<ModelEvent> for ModelDeleteAbortHook {
    async fn call(&self, _ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        Err(hook_error("delete blocked by hook"))
    }
}

/// Observes the aborted delete.
struct AfterDeleteErrorHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_010",
    ModelAfterDeleteError,
    tags = ["spec_010_abort"]
)]
impl Hook<ModelErrorEvent> for AfterDeleteErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        push(&self.log, format!("after-error:{}", ctx.event().error));
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_010_delete_observes_the_id_and_can_abort() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        model_delete_observer_hook_with_instance_model_delete(
            app.hooks_mut(),
            ModelDeleteObserverHook { log: log.clone() },
        );
        // The abort half: a handler error stops the delete.
        model_delete_abort_hook_with_instance_model_delete(app.hooks_mut(), ModelDeleteAbortHook);
        after_delete_error_hook_with_instance_model_after_delete_error(
            app.hooks_mut(),
            AfterDeleteErrorHook { log: log.clone() },
        );
    })
    .await;

    create_base(&app, "spec_010", vec![Field::text("title")]).await;
    create_base(&app, "spec_010_abort", vec![Field::text("title")]).await;
    let id = seed(&app, "spec_010", json!({"title": "row"})).await;
    let abort_id = seed(&app, "spec_010_abort", json!({"title": "kept"})).await;
    seen.lock().expect("observation log").clear();

    let reply = delete(&app, &format!("/api/collections/spec_010/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "delete response: {}",
        reply.text()
    );
    assert_eq!(
        snapshot(&seen),
        [format!("delete:spec_010:{id}")],
        "the model delete slot must observe the targeted id exactly once"
    );
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM spec_010").await,
        0,
        "a successful delete removes the row"
    );

    // Abort: 400 delete envelope, after-error fired, row still there.
    seen.lock().expect("observation log").clear();
    let reply = delete(
        &app,
        &format!("/api/collections/spec_010_abort/records/{abort_id}"),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "aborted delete response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!(
            "Failed to delete record. Make sure that the record is not part of a required relation reference."
        )
    );
    assert_eq!(
        snapshot(&seen),
        ["after-error:delete blocked by hook"],
        "the abort fires the model after-delete-error slot with the handler error"
    );
    assert_eq!(
        get(
            &app,
            &format!("/api/collections/spec_010_abort/records/{abort_id}")
        )
        .await
        .status,
        http::StatusCode::OK,
        "an aborted delete keeps the row"
    );

    // Sanity: a plain create still works on the aborted collection.
    let reply = post_json(
        &app,
        "/api/collections/spec_010_abort/records",
        json!({"title": "new"}),
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK);
}
