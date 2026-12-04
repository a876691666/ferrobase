// id: spec-model-012
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:166 (OnModelAfterDeleteSuccess)
// design intent: `OnModelAfterDeleteSuccess` fires only after the delete really
// persisted, deferred to transaction commit inside `run_in_transaction`, so a
// rolled-back delete fires it zero times and the after-error slot instead. It
// is where an extension clears related caches or external indexes.
//
// deviation: Ferrobase fires the model after-delete-success slot when the
// delete's own transaction completes, not when an enclosing transaction commits
// (core ticket G3). The scenario asserts the supportable half: exactly one
// callback after the commit, where the pooled app can no longer find the row,
// and a rolled-back delete (execute-stage failure) firing the error slot
// instead of the success slot while the row remains.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{Error, ModelErrorEvent, ModelEvent, ModelValue};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get};

use super::{Log, delete, push, seed, snapshot};

/// `OnModelAfterDeleteSuccess` runs once after the commit, when the pooled app
/// can no longer find the row.
struct AfterDeleteSuccessHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_012",
    ModelAfterDeleteSuccess,
    tags = ["spec_012"]
)]
impl Hook<ModelEvent> for AfterDeleteSuccessHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let Some(record) = ctx.event().model.as_record().cloned() else {
            return Ok(());
        };
        let Ok(app) = ctx.app() else {
            return Ok(());
        };
        let title = record.get_str("title");
        let remaining = app
            .db()
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM spec_012", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .await
            .unwrap_or(-1);
        push(
            &self.log,
            format!(
                "success:{title}:remaining={remaining}:transactional={}",
                app.is_transactional()
            ),
        );
        Ok(())
    }
}

/// The rollback half: a failed delete keeps the row and fires the error slot.
struct RollbackDeleteExecuteHook;

#[ferrobase_hook_derive::hook(
    module = "spec_model_012",
    ModelDeleteExecute,
    tags = ["spec_012_rollback"]
)]
impl Hook<ModelEvent> for RollbackDeleteExecuteHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if !matches!(&ctx.event().model, ModelValue::Record(_)) {
            return ctx.next().await;
        }
        Err(hook_error("delete rejected"))
    }
}

/// The success slot must stay silent on a rolled-back delete.
struct RollbackSuccessHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_012",
    ModelAfterDeleteSuccess,
    tags = ["spec_012_rollback"]
)]
impl Hook<ModelEvent> for RollbackSuccessHook {
    async fn call(&self, _ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        push(&self.log, "rollback-success");
        Ok(())
    }
}

/// The after-error slot that fires instead.
struct RollbackErrorHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_012",
    ModelAfterDeleteError,
    tags = ["spec_012_rollback"]
)]
impl Hook<ModelErrorEvent> for RollbackErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        push(&self.log, format!("rollback-error:{}", ctx.event().error));
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_012_after_delete_success_fires_after_persistence() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        after_delete_success_hook_with_instance_model_after_delete_success(
            app.hooks_mut(),
            AfterDeleteSuccessHook { log: log.clone() },
        );
        // The rollback half: a failed delete keeps the row and fires the error
        // slot, never the success slot.
        rollback_delete_execute_hook_with_instance_model_delete_execute(
            app.hooks_mut(),
            RollbackDeleteExecuteHook,
        );
        rollback_success_hook_with_instance_model_after_delete_success(
            app.hooks_mut(),
            RollbackSuccessHook { log: log.clone() },
        );
        rollback_error_hook_with_instance_model_after_delete_error(
            app.hooks_mut(),
            RollbackErrorHook { log: log.clone() },
        );
    })
    .await;

    create_base(&app, "spec_012", vec![Field::text("title")]).await;
    create_base(&app, "spec_012_rollback", vec![Field::text("title")]).await;
    let id = seed(&app, "spec_012", json!({"title": "row"})).await;
    let rollback_id = seed(&app, "spec_012_rollback", json!({"title": "kept"})).await;
    seen.lock().expect("observation log").clear();

    let reply = delete(&app, &format!("/api/collections/spec_012/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "delete response: {}",
        reply.text()
    );
    assert_eq!(
        snapshot(&seen),
        ["success:row:remaining=0:transactional=false"],
        "the success slot runs once after the commit, with the row gone"
    );

    // Rollback: success silent, error fired, row still present.
    seen.lock().expect("observation log").clear();
    let reply = delete(
        &app,
        &format!("/api/collections/spec_012_rollback/records/{rollback_id}"),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "rolled-back delete response: {}",
        reply.text()
    );
    assert_eq!(
        snapshot(&seen),
        ["rollback-error:delete rejected"],
        "a rolled-back delete fires the error slot, never the success slot"
    );
    assert_eq!(
        get(
            &app,
            &format!("/api/collections/spec_012_rollback/records/{rollback_id}")
        )
        .await
        .status,
        http::StatusCode::OK,
        "the rejected delete keeps the row"
    );
}
