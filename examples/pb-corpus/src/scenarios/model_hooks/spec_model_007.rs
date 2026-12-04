// id: spec-model-007
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:385 (OnModelUpdateExecute)
// design intent: `OnModelUpdateExecute` runs after validation succeeded and
// immediately before the UPDATE. The handler observes the validated values
// while the stored row is still the old one (the rename has not happened yet),
// and a primary-key change made there is refused with PocketBase's
// `validation_pk_change` `400`, leaving the stored id and row intact.
// Validation failures never reach the execute slot and fire the error slot
// instead.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelErrorEvent, ModelEvent, ModelValue};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get};

use super::patch_json;

use super::{Log, push, seed, snapshot, stored_text};

/// `OnModelUpdateExecute` observes the validated values while the stored row is
/// still the old one, and can attempt the forbidden primary-key change.
struct ModelUpdateExecuteHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_007",
    ModelUpdateExecute,
    tags = ["spec_007"]
)]
impl Hook<ModelEvent> for ModelUpdateExecuteHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        if !matches!(&ctx.event().model, ModelValue::Record(_)) {
            return ctx.next().await;
        }
        let Some(record) = ctx.event().model.as_record().cloned() else {
            return Ok(());
        };
        let Ok(app) = ctx.app() else {
            return Ok(());
        };
        let title = record.get_str("title");
        // PocketBase's forbidden primary-key change: the handler moves the id
        // and the pipeline answers `validation_pk_change`.
        if title == "id"
            && let ModelValue::Record(record) = &mut ctx.event_mut().model
        {
            record.set("id", "changed_id");
        }
        let stored: Option<String> = app
            .db()
            .with_conn(|conn| {
                Ok(conn
                    .query_row("SELECT title FROM spec_007 LIMIT 1", [], |row| {
                        row.get::<_, String>(0)
                    })
                    .ok())
            })
            .await
            .ok()
            .flatten();
        push(&self.log, format!("execute:{title}:stored={stored:?}"));
        ctx.next().await
    }
}

/// Observes the failed update.
struct AfterUpdateErrorHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_007",
    ModelAfterUpdateError,
    tags = ["spec_007"]
)]
impl Hook<ModelErrorEvent> for AfterUpdateErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        push(&self.log, format!("after-error:{}", ctx.event().error));
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_007_update_execute_sees_validated_values_before_update() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        model_update_execute_hook_with_instance_model_update_execute(
            app.hooks_mut(),
            ModelUpdateExecuteHook { log: log.clone() },
        );
        after_update_error_hook_with_instance_model_after_update_error(
            app.hooks_mut(),
            AfterUpdateErrorHook { log: log.clone() },
        );
    })
    .await;

    create_base(
        &app,
        "spec_007",
        vec![Field::text("title").with_option("max", json!(3))],
    )
    .await;
    let id = seed(&app, "spec_007", json!({"title": "old"})).await;
    seen.lock().expect("observation log").clear();

    // The execute slot observes the validated new value while the row is still
    // the old one.
    let reply = patch_json(
        &app,
        &format!("/api/collections/spec_007/records/{id}"),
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
        ["execute:new:stored=Some(\"old\")"],
        "the execute slot must see the validated value before the UPDATE"
    );
    assert_eq!(
        stored_text(&app, "SELECT title FROM spec_007 LIMIT 1")
            .await
            .as_deref(),
        Some("new")
    );

    // A validation failure never reaches the execute slot and fires the error
    // slot instead.
    seen.lock().expect("observation log").clear();
    let reply = patch_json(
        &app,
        &format!("/api/collections/spec_007/records/{id}"),
        json!({"title": "toolong"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "invalid update response: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!("Failed to update record."));
    let lines = snapshot(&seen);
    assert_eq!(lines.len(), 1, "one error line: {lines:?}");
    assert!(
        lines[0].starts_with("after-error:Failed to update record."),
        "validation aborts through the after-error slot: {lines:?}"
    );
    assert_eq!(
        stored_text(&app, "SELECT title FROM spec_007 LIMIT 1")
            .await
            .as_deref(),
        Some("new"),
        "the invalid update must not persist"
    );

    // Attempted primary-key change: refused with PocketBase's
    // `validation_pk_change` 400; the stored row and its id stay intact.
    seen.lock().expect("observation log").clear();
    let reply = patch_json(
        &app,
        &format!("/api/collections/spec_007/records/{id}"),
        json!({"title": "id"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "id-change attempt response: {}",
        reply.text()
    );
    assert_eq!(reply.json()["message"], json!("Failed to update record."));
    assert_eq!(
        reply.json()["data"]["id"]["code"],
        json!("validation_pk_change")
    );
    assert_eq!(
        reply.json()["data"]["id"]["message"],
        json!("The record primary key cannot be changed.")
    );
    assert_eq!(
        snapshot(&seen),
        [
            "execute:id:stored=Some(\"new\")",
            "after-error:Failed to update record."
        ],
        "the refused key change aborts through the after-error slot"
    );
    assert_eq!(
        stored_text(&app, "SELECT id FROM spec_007 LIMIT 1")
            .await
            .as_deref(),
        Some(id.as_str()),
        "the stored primary key is unchanged"
    );
    assert_eq!(
        stored_text(&app, "SELECT title FROM spec_007 LIMIT 1")
            .await
            .as_deref(),
        Some("new"),
        "the refused update wrote nothing"
    );
    let reply = get(&app, &format!("/api/collections/spec_007/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "the record is still addressable under its original id"
    );
    assert_eq!(reply.json()["title"], json!("new"));
}
