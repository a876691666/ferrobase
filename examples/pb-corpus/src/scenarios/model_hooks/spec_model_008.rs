// id: spec-model-008
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:441 (OnModelAfterUpdateSuccess)
// design intent: `OnModelAfterUpdateSuccess` fires after the update really
// persisted (deferred to transaction commit inside `run_in_transaction`), for
// cache invalidation and audit side effects. The handler reads the new value;
// a rolled-back transaction fires it zero times and the after-error slot once.
//
// deviation: Ferrobase fires the model after-update-success slot when the
// save's own transaction completes, not when an enclosing transaction commits
// (core ticket G3). The scenario asserts the supportable half: exactly one
// callback after the commit, with the pooled app and the new value visible, and
// a rolled-back update (write-stage failure) firing the error slot instead of
// the success slot.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{Error, ModelErrorEvent, ModelEvent, ModelValue};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base};

use super::patch_json;

use super::{Log, push, seed, snapshot, stored_text};

/// `OnModelAfterUpdateSuccess` runs once, after the commit, with the new value.
struct AfterUpdateSuccessHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_008",
    ModelAfterUpdateSuccess,
    tags = ["spec_008"]
)]
impl Hook<ModelEvent> for AfterUpdateSuccessHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let Some(record) = ctx.event().model.as_record().cloned() else {
            return Ok(());
        };
        let Ok(app) = ctx.app() else {
            return Ok(());
        };
        let title = record.get_str("title");
        let stored: Option<String> = app
            .db()
            .with_conn(|conn| {
                Ok(conn
                    .query_row("SELECT title FROM spec_008 LIMIT 1", [], |row| {
                        row.get::<_, String>(0)
                    })
                    .ok())
            })
            .await
            .ok()
            .flatten();
        push(
            &self.log,
            format!(
                "success:{title}:stored={stored:?}:transactional={}",
                app.is_transactional()
            ),
        );
        Ok(())
    }
}

/// The rollback half: a write-stage failure must not reach the success slot.
struct RollbackUpdateExecuteHook;

#[ferrobase_hook_derive::hook(
    module = "spec_model_008",
    ModelUpdateExecute,
    tags = ["spec_008_rollback"]
)]
impl Hook<ModelEvent> for RollbackUpdateExecuteHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if !matches!(&ctx.event().model, ModelValue::Record(_)) {
            return ctx.next().await;
        }
        Err(hook_error("update rejected"))
    }
}

/// The success slot must stay silent on a rolled-back update.
struct RollbackSuccessHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_008",
    ModelAfterUpdateSuccess,
    tags = ["spec_008_rollback"]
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
    module = "spec_model_008",
    ModelAfterUpdateError,
    tags = ["spec_008_rollback"]
)]
impl Hook<ModelErrorEvent> for RollbackErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        push(&self.log, format!("rollback-error:{}", ctx.event().error));
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_008_after_update_success_fires_after_persistence() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        after_update_success_hook_with_instance_model_after_update_success(
            app.hooks_mut(),
            AfterUpdateSuccessHook { log: log.clone() },
        );
        // The rollback half: a write-stage failure must not reach the success
        // slot and must fire the after-error slot.
        rollback_update_execute_hook_with_instance_model_update_execute(
            app.hooks_mut(),
            RollbackUpdateExecuteHook,
        );
        rollback_success_hook_with_instance_model_after_update_success(
            app.hooks_mut(),
            RollbackSuccessHook { log: log.clone() },
        );
        rollback_error_hook_with_instance_model_after_update_error(
            app.hooks_mut(),
            RollbackErrorHook { log: log.clone() },
        );
    })
    .await;

    create_base(&app, "spec_008", vec![Field::text("title")]).await;
    create_base(&app, "spec_008_rollback", vec![Field::text("title")]).await;
    let id = seed(&app, "spec_008", json!({"title": "old"})).await;
    let rollback_id = seed(&app, "spec_008_rollback", json!({"title": "old"})).await;
    seen.lock().expect("observation log").clear();

    let reply = patch_json(
        &app,
        &format!("/api/collections/spec_008/records/{id}"),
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
        snapshot(&seen),
        ["success:new:stored=Some(\"new\"):transactional=false"],
        "the success slot runs once after the commit with the new value"
    );

    // Rollback: the callback is silent and the value stays old.
    seen.lock().expect("observation log").clear();
    let reply = patch_json(
        &app,
        &format!("/api/collections/spec_008_rollback/records/{rollback_id}"),
        json!({"title": "new"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "rolled-back update response: {}",
        reply.text()
    );
    assert_eq!(
        stored_text(&app, "SELECT title FROM spec_008_rollback LIMIT 1")
            .await
            .as_deref(),
        Some("old"),
        "the rejected update must persist nothing"
    );
    assert_eq!(
        snapshot(&seen),
        ["rollback-error:update rejected"],
        "a rolled-back update fires the error slot, never the success slot"
    );
}
