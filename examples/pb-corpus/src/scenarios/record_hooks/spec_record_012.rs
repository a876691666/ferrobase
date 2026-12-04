// id: spec-record-012
// pb_ref: OnRecordAfterDeleteSuccess — core/record_model.go:260 (PocketBase v0.42.3)
// design intent: `OnRecordAfterDeleteSuccess` fires after the delete and its
// relation cascade committed, for cleanup of external references and
// notifications. The event still carries the removed record's id, the row is
// already gone, and the record proxy (priority `-99` on the model chain) runs
// before the user's `OnModelAfterDeleteSuccess` handler.
//
// Ferrobase matches the order: `trigger_success` (record) then
// `trigger_model_success` (model), both after the transaction. The scenario
// pins the order and proves the row is unreadable inside the record success
// handler.
//
// 场景摘要：绑 OnRecordAfterDeleteSuccess；DELETE 断言回调 1 次且
// `event.record.id` 是刚删的 id、库中已查不到；断言 record 的 after-success
// 先于 on_model_after_delete_success 触发。

use ferrobase_core::Error;
use ferrobase_core::events::ModelEvent;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Logs the removed record after the delete committed.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct DeleteSuccessRecordHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordDeleteSuccess,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for DeleteSuccessRecordHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let app = ctx.app()?;
        let (id, collection) = {
            let event = ctx.event();
            (
                event.record.id().to_owned(),
                event.record.collection_arc().clone(),
            )
        };
        // The delete already committed, so the row is unreadable.
        let gone = app
            .record_service()
            .find_by_id(&collection, &id)
            .await
            .ok()
            .flatten()
            .is_none();
        push(&self.log, format!("record-success:id={id}:gone={gone}"));
        Ok(())
    }
}

/// Logs that the model after-delete-success slot ran after the record layer.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct DeleteSuccessModelHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    ModelAfterDeleteSuccess,
    tags = ["posts"]
)]
impl Hook<ModelEvent> for DeleteSuccessModelHook {
    async fn call(&self, _ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        push(&self.log, "model-success".to_owned());
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_012_after_delete_success_is_the_record_layer_before_the_model() {
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        delete_success_record_hook_with_instance_record_delete_success(
            app.hooks_mut(),
            DeleteSuccessRecordHook {
                log: Arc::clone(&log),
            },
        );
        delete_success_model_hook_with_instance_model_after_delete_success(
            app.hooks_mut(),
            DeleteSuccessModelHook { log },
        );
    })
    .await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    let id = seed_record(&app, "posts", json!({"title": "gone"})).await;

    let reply = delete_as(&app, &format!("/api/collections/posts/records/{id}"), None).await;
    assert_eq!(reply.status, 204, "delete response: {}", reply.text());
    assert_eq!(
        take(&seen),
        vec![
            format!("record-success:id={id}:gone=true"),
            "model-success".to_owned(),
        ],
        "the record after-success proxy runs before the model slot"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        0,
        "the row is gone"
    );
}
