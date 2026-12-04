// id: spec-model-004
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:359 (OnModelAfterCreateSuccess)
// design intent: `OnModelAfterCreateSuccess` fires only after the create was
// really persisted. PocketBase defers it to transaction completion
// (`txInfo.OnComplete`), so inside `run_in_transaction` the handler runs after
// the closure returned, sees the committed row from a pooled connection, and
// fires zero times when the transaction rolls back (the deferred error slot
// fires instead). Extension code uses it for notifications and audit writes.
//
// deviation: Ferrobase fires the model after-create-success slot after the
// *save's own* `transaction_scoped` returns, not after an enclosing
// transaction commits; a create nested in an outer `transaction_scoped` fires
// the callback before the outer closure returns and cannot be un-fired by the
// outer rollback (core ticket G3). The scenario therefore asserts the
// supportable half of the contract directly: the callback runs after the
// write committed (a pooled `e.App.db()` read sees the row, no transaction is
// bound), and a create rolled back by a write-stage failure fires the error
// slot instead and never the success slot.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{Error, ModelErrorEvent, ModelEvent, ModelValue};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, post_json};

use super::{Log, push, snapshot, stored_count};

/// `OnModelAfterCreateSuccess` runs after the write committed, with a pooled
/// app (no transaction bound).
struct AfterCreateSuccessHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_004",
    ModelAfterCreateSuccess,
    tags = ["spec_004"]
)]
impl Hook<ModelEvent> for AfterCreateSuccessHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let Some(record) = ctx.event().model.as_record().cloned() else {
            return Ok(());
        };
        let app = ctx.app()?;
        let title = record.get_str("title");
        // The event app is the pooled app: a read through it is an ordinary
        // autocommit read of the committed row.
        let stored: Option<String> = app
            .db()
            .with_conn(|conn| {
                Ok(conn
                    .query_row("SELECT title FROM spec_004 LIMIT 1", [], |row| {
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

/// A write-stage failure rolls the create back.
struct RollbackExecuteHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_004",
    ModelCreateExecute,
    tags = ["spec_004_rollback"]
)]
impl Hook<ModelEvent> for RollbackExecuteHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if !matches!(&ctx.event().model, ModelValue::Record(_)) {
            return ctx.next().await;
        }
        push(&self.log, "rollback-execute");
        Err(hook_error("write rejected"))
    }
}

/// The success slot must stay silent on a rolled-back create.
struct RollbackSuccessHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_004",
    ModelAfterCreateSuccess,
    tags = ["spec_004_rollback"]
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
    module = "spec_model_004",
    ModelAfterCreateError,
    tags = ["spec_004_rollback"]
)]
impl Hook<ModelErrorEvent> for RollbackErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        push(&self.log, format!("rollback-error:{}", ctx.event().error));
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_004_after_create_success_fires_only_after_persistence() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        after_create_success_hook_with_instance_model_after_create_success(
            app.hooks_mut(),
            AfterCreateSuccessHook { log: log.clone() },
        );
        // A write-stage failure rolls the create back: the success slot must
        // stay silent and the after-error slot must fire.
        rollback_execute_hook_with_instance_model_create_execute(
            app.hooks_mut(),
            RollbackExecuteHook { log: log.clone() },
        );
        rollback_success_hook_with_instance_model_after_create_success(
            app.hooks_mut(),
            RollbackSuccessHook { log: log.clone() },
        );
        rollback_error_hook_with_instance_model_after_create_error(
            app.hooks_mut(),
            RollbackErrorHook { log: log.clone() },
        );
    })
    .await;

    create_base(
        &app,
        "spec_004",
        vec![Field::text("title"), Field::bool("hook_flag")],
    )
    .await;
    create_base(&app, "spec_004_rollback", vec![Field::text("title")]).await;
    seen.lock().expect("observation log").clear();

    let reply = post_json(
        &app,
        "/api/collections/spec_004/records",
        json!({"title": "hello"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "create response: {}",
        reply.text()
    );
    assert_eq!(
        snapshot(&seen),
        ["success:hello:stored=Some(\"hello\"):transactional=false"],
        "the success slot runs once, after the commit, with the pooled app"
    );

    // Rollback path: nothing persisted, success silent, error fired.
    seen.lock().expect("observation log").clear();
    let reply = post_json(
        &app,
        "/api/collections/spec_004_rollback/records",
        json!({"title": "never"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "rolled-back create response: {}",
        reply.text()
    );
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM spec_004_rollback").await,
        0,
        "the rolled-back create must persist nothing"
    );
    assert_eq!(
        snapshot(&seen),
        ["rollback-execute", "rollback-error:write rejected"],
        "a rolled-back create fires the error slot, never the success slot"
    );
}
