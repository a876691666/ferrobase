// id: spec-model-003
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:290 (OnModelCreateExecute)
// design intent: `OnModelCreateExecute` is the last gate after validation
// succeeded and immediately before the INSERT. Invalid data never reaches it,
// and a handler may force field values without them being validated again ("max"
// is not re-checked for "FORCED"). A handler error aborts before the row is
// written, surfacing PocketBase's record-create envelope and the after-error
// slot. The primary key is the one mutation the write pipeline refuses: it
// staged the uploads and the post-write row lookup under the generated id, so a
// handler that changes `id` answers PocketBase's `validation_pk_change` `400`
// and no row is written.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{Error, ModelErrorEvent, ModelEvent, ModelValue, RecordEvent};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, post_json};

use super::{Log, push, snapshot, stored_count, stored_text};

/// OnModelCreateExecute: validation already succeeded; be the last observer
/// before the INSERT and force a field (and, for the `pk` case, the key).
struct ModelCreateExecuteHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_003",
    ModelCreateExecute,
    tags = ["spec_003"]
)]
impl Hook<ModelEvent> for ModelCreateExecuteHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        // The slot also sees collection models; a record is the only shape this
        // scenario inspects.
        if let ModelValue::Record(record) = &mut ctx.event_mut().model {
            let title = record.get_str("title");
            if title == "pk" {
                record.set("id", "rewritten_id");
            }
            push(&self.log, format!("model-execute:{title}"));
        }
        ctx.next().await
    }
}

/// The documented write-back execute slot: a value forced after the schema pass
/// is not validated again.
struct RecordCreateExecuteHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_003",
    RecordCreateExecute,
    tags = ["spec_003"]
)]
impl Hook<RecordEvent> for RecordCreateExecuteHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let validated = ctx.event().record.get_str("title");
        ctx.event_mut().record.set("title", "FORCED");
        push(&self.log, format!("record-execute:{validated}"));
        Ok(())
    }
}

/// A primary-key rewrite at the model execute stage is rejected before the
/// record execute slot: this slot observes it.
struct PkChangeErrorHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_003",
    ModelAfterCreateError,
    tags = ["spec_003"]
)]
impl Hook<ModelErrorEvent> for PkChangeErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        push(&self.log, format!("after-error:{}", ctx.event().error));
        Ok(())
    }
}

/// The abort half: an execute hook error stops the INSERT.
struct ModelCreateExecuteAbortHook;

#[ferrobase_hook_derive::hook(
    module = "spec_model_003",
    ModelCreateExecute,
    tags = ["spec_003_abort"]
)]
impl Hook<ModelEvent> for ModelCreateExecuteAbortHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if matches!(&ctx.event().model, ModelValue::Record(_)) {
            return Err(hook_error("execute aborted"));
        }
        ctx.next().await
    }
}

/// Observes the execute abort.
struct ExecuteAbortErrorHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_003",
    ModelAfterCreateError,
    tags = ["spec_003_abort"]
)]
impl Hook<ModelErrorEvent> for ExecuteAbortErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        push(&self.log, format!("after-error:{}", ctx.event().error));
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_003_execute_runs_after_validation_and_before_insert() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        model_create_execute_hook_with_instance_model_create_execute(
            app.hooks_mut(),
            ModelCreateExecuteHook { log: log.clone() },
        );
        record_create_execute_hook_with_instance_record_create_execute(
            app.hooks_mut(),
            RecordCreateExecuteHook { log: log.clone() },
        );
        pk_change_error_hook_with_instance_model_after_create_error(
            app.hooks_mut(),
            PkChangeErrorHook { log: log.clone() },
        );
        // The abort half: an execute hook error stops the INSERT.
        model_create_execute_abort_hook_with_instance_model_create_execute(
            app.hooks_mut(),
            ModelCreateExecuteAbortHook,
        );
        execute_abort_error_hook_with_instance_model_after_create_error(
            app.hooks_mut(),
            ExecuteAbortErrorHook { log: log.clone() },
        );
    })
    .await;

    create_base(
        &app,
        "spec_003",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;
    create_base(
        &app,
        "spec_003_abort",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;
    seen.lock().expect("observation log").clear();

    // Invalid data is rejected during validation, so neither execute slot runs.
    let reply = post_json(
        &app,
        "/api/collections/spec_003/records",
        json!({"title": "toolong"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "invalid create response: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!("Failed to create record."));
    assert_eq!(
        snapshot(&seen),
        ["after-error:Failed to create record."],
        "invalid data is stopped before the execute slots and only the error slot fires"
    );
    assert_eq!(stored_count(&app, "SELECT COUNT(*) FROM spec_003").await, 0);

    // A valid create reaches both execute slots; the record execute write-back
    // persists (the forced value is longer than the validated `max` and is not
    // re-checked).
    seen.lock().expect("observation log").clear();
    let reply = post_json(
        &app,
        "/api/collections/spec_003/records",
        json!({"title": "ok"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "valid create response: {}",
        reply.text()
    );
    let body = reply.json();
    let stored_id = stored_text(&app, "SELECT id FROM spec_003 LIMIT 1")
        .await
        .expect("the row was inserted");
    assert_eq!(
        body["id"],
        json!(stored_id),
        "the stored primary key is the pipeline id"
    );
    assert_eq!(
        body["title"],
        json!("FORCED"),
        "the post-validation execute write-back must be persisted"
    );
    assert_eq!(
        stored_text(&app, "SELECT title FROM spec_003 LIMIT 1")
            .await
            .as_deref(),
        Some("FORCED")
    );
    assert_eq!(
        snapshot(&seen),
        ["model-execute:ok", "record-execute:ok"],
        "OnModelCreateExecute runs after validation and before the record execute slot"
    );

    // A handler that changes the primary key is rejected: PocketBase's
    // `validation_pk_change` 400, no INSERT, and the after-error slot fires.
    seen.lock().expect("observation log").clear();
    let reply = post_json(
        &app,
        "/api/collections/spec_003/records",
        json!({"title": "pk"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "primary-key rewrite response: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!("Failed to create record."));
    assert_eq!(
        reply.json()["data"]["id"]["code"],
        json!("validation_pk_change")
    );
    assert_eq!(
        reply.json()["data"]["id"]["message"],
        json!("The record primary key cannot be changed.")
    );
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM spec_003").await,
        1,
        "the rejected primary-key rewrite must not insert a row"
    );
    assert_eq!(
        stored_text(&app, "SELECT id FROM spec_003 LIMIT 1")
            .await
            .as_deref(),
        Some(stored_id.as_str()),
        "the stored rows keep their generated id"
    );
    assert_eq!(
        snapshot(&seen),
        ["model-execute:pk", "after-error:Failed to create record."],
        "the rejected rewrite never reaches the record execute slot"
    );

    // An execute hook error aborts before the INSERT and fires after-error.
    seen.lock().expect("observation log").clear();
    let reply = post_json(
        &app,
        "/api/collections/spec_003_abort/records",
        json!({"title": "ok"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "aborted execute response: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!("Failed to create record."));
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM spec_003_abort").await,
        0,
        "nothing is inserted after an execute-hook abort"
    );
    assert_eq!(
        snapshot(&seen),
        ["after-error:execute aborted"],
        "the after-error slot carries the handler's error"
    );
}
