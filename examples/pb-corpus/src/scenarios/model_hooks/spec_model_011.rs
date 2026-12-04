// id: spec-model-011
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:124 (OnModelDeleteExecute)
// design intent: `OnModelDeleteExecute` runs after the delete checks passed and
// the stored row is loaded, immediately before the DELETE statement. Because it
// is a chain, a handler that returns without calling `e.Next()` short-circuits
// the real delete and the endpoint still answers 204 — the slot can stop a
// deletion while the row stays in place.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelEvent, ModelValue};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get};

use super::{Log, delete, push, seed, snapshot, stored_count};

/// `OnModelDeleteExecute` deliberately returns without `e.Next()`, so the chain
/// stops before the row DELETE and the delete is a silent no-op.
struct DeleteExecuteShortCircuitHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_011",
    ModelDeleteExecute,
    tags = ["spec_011"]
)]
impl Hook<ModelEvent> for DeleteExecuteShortCircuitHook {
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
        let Ok(app) = ctx.app() else {
            return Ok(());
        };
        // The row is already loaded and still present: the delete rule and the
        // internal checks have completed.
        let exists = app
            .db()
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM spec_011", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .await
            .unwrap_or(-1);
        push(&self.log, format!("execute:{title}:exists={exists}"));
        // Deliberately no `event.next()`: the chain stops before the row
        // DELETE, so the delete is a silent no-op.
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_011_delete_execute_can_short_circuit_the_delete() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        delete_execute_short_circuit_hook_with_instance_model_delete_execute(
            app.hooks_mut(),
            DeleteExecuteShortCircuitHook { log: log.clone() },
        );
    })
    .await;

    create_base(&app, "spec_011", vec![Field::text("title")]).await;
    let id = seed(&app, "spec_011", json!({"title": "row"})).await;
    seen.lock().expect("observation log").clear();

    let reply = delete(&app, &format!("/api/collections/spec_011/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "delete response: {}",
        reply.text()
    );
    assert_eq!(
        snapshot(&seen),
        ["execute:row:exists=1"],
        "the execute slot sees the stored row before the DELETE"
    );
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM spec_011").await,
        1,
        "a handler that returns without e.Next() stops the chain and keeps the row"
    );
    let reply = get(&app, &format!("/api/collections/spec_011/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "the skipped row is still addressable"
    );
    assert_eq!(reply.json()["title"], json!("row"));
}
