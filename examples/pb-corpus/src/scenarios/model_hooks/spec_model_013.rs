// id: spec-model-013
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:144 (OnModelAfterDeleteError)
// design intent: `OnModelAfterDeleteError` fires when a delete fails, for
// example because the row is still referenced by a required relation. The
// extension gets the real error, the stored record stays, and the HTTP side
// answers PocketBase's 400 delete envelope.
//
// Ferrobase matches this contract: a required relation reference makes the
// delete fail, the model after-delete-error slot fires once with the error, and
// the target row is still readable.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelErrorEvent};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get, post_json};

use super::{Log, delete, push, seed, snapshot, stored_count};

/// `OnModelAfterDeleteError` fires when a delete fails (e.g. a required
/// relation still references the row).
struct AfterDeleteErrorHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_013",
    ModelAfterDeleteError,
    tags = ["spec_013_target"]
)]
impl Hook<ModelErrorEvent> for AfterDeleteErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        let event = ctx.event();
        push(
            &self.log,
            format!(
                "after-error:{}:{}:raw={:?}",
                event.model.model_id(),
                event.error,
                event.raw
            ),
        );
        Ok(())
    }
}

#[tokio::test]
async fn spec_model_013_after_delete_error_on_required_relation() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        after_delete_error_hook_with_instance_model_after_delete_error(
            app.hooks_mut(),
            AfterDeleteErrorHook { log: log.clone() },
        );
    })
    .await;

    let target = create_base(&app, "spec_013_target", vec![Field::text("name")]).await;
    create_base(
        &app,
        "spec_013_referrer",
        vec![Field::relation("target", target.id.clone(), 1).with_required(true)],
    )
    .await;
    let target_id = seed(&app, "spec_013_target", json!({"name": "referenced"})).await;
    let reply = post_json(
        &app,
        "/api/collections/spec_013_referrer/records",
        json!({"target": target_id}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "referrer create response: {}",
        reply.text()
    );
    seen.lock().expect("observation log").clear();

    let reply = delete(
        &app,
        &format!("/api/collections/spec_013_target/records/{target_id}"),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "blocked delete response: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(
        body["message"],
        json!(
            "Failed to delete record. Make sure that the record is not part of a required relation reference."
        )
    );
    assert!(
        body["data"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty),
        "the delete envelope carries the standard empty data: {body}"
    );

    let lines = snapshot(&seen);
    assert_eq!(lines.len(), 1, "exactly one after-error line: {lines:?}");
    assert!(
        lines[0].starts_with(&format!("after-error:{target_id}:Failed to delete record.")),
        "the callback receives the real delete failure and the model id: {lines:?}"
    );

    assert_eq!(
        get(
            &app,
            &format!("/api/collections/spec_013_target/records/{target_id}")
        )
        .await
        .status,
        http::StatusCode::OK,
        "the blocked target row remains readable"
    );
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM spec_013_target").await,
        1
    );
}
