// id: spec-record-014
// pb_ref: OnRecordDelete — core/record_model.go:224 (PocketBase v0.42.3)
// design intent: a failed delete fires two error layers: the record after-error
// proxy (bound at priority `-99` on the model chain) and the user's
// `OnModelAfterDeleteError`. PocketBase runs handlers by ascending priority, so
// the record layer is observed first even though the model is the inner layer;
// an extension can choose which layer compensates.
//
// Ferrobase hard-codes that order in the delete pipeline: record error, then
// model error. The scenario provokes the same required-reference failure as
// spec-record-013 and pins the combined order `[record, model]`.
//
// 场景摘要：同一次被引用的删除请求上同时绑 OnRecordAfterDeleteError 与
// OnModelAfterDeleteError 并各自 append 顺序标记；断言顺序为
// [record_error, model_error] 且 HTTP 400。

use ferrobase_core::Error;
use ferrobase_core::events::ModelErrorEvent;
use ferrobase_core::events::RecordErrorEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Logs the record after-delete-error layer.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
///
/// `RecordErrorEvent` is not a chain event, so `call` only returns `Ok(())`.
struct DeleteErrorRecordLayerHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "parents",
    RecordDeleteError,
    tags = ["parents"]
)]
impl Hook<RecordErrorEvent> for DeleteErrorRecordLayerHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordErrorEvent>) -> Result<(), Error> {
        let id = ctx.event().record.id().to_owned();
        push(&self.log, format!("record-error:id={id}"));
        Ok(())
    }
}

/// Logs the model after-delete-error layer (runs inside the record layer).
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
///
/// `ModelErrorEvent` is not a chain event, so `call` only returns `Ok(())`.
struct DeleteErrorModelLayerHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "parents",
    ModelAfterDeleteError,
    tags = ["parents"]
)]
impl Hook<ModelErrorEvent> for DeleteErrorModelLayerHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelErrorEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let id = event
            .model
            .as_record()
            .map(|record| record.id().to_owned())
            .unwrap_or_default();
        let error = event.error.clone();
        push(&self.log, format!("model-error:id={id}:error={error}"));
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_014_delete_error_runs_the_record_layer_before_the_model() {
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        delete_error_record_layer_hook_with_instance_record_delete_error(
            app.hooks_mut(),
            DeleteErrorRecordLayerHook {
                log: Arc::clone(&log),
            },
        );
        delete_error_model_layer_hook_with_instance_model_after_delete_error(
            app.hooks_mut(),
            DeleteErrorModelLayerHook { log },
        );
    })
    .await;
    let parents = create_base(&app, "parents", vec![Field::text("title")]).await;
    create_base(
        &app,
        "children",
        vec![
            Field::text("title"),
            Field::relation("parent", &parents.id, 1).with_required(true),
        ],
    )
    .await;
    let parent_id = seed_record(&app, "parents", json!({"title": "referenced"})).await;
    seed_record(
        &app,
        "children",
        json!({"title": "child", "parent": parent_id}),
    )
    .await;

    let reply = delete_as(
        &app,
        &format!("/api/collections/parents/records/{parent_id}"),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "referenced delete response: {}",
        reply.text()
    );
    let lines = take(&seen);
    assert_eq!(
        lines.len(),
        2,
        "both error layers fired exactly once: {lines:?}"
    );
    assert!(
        lines[0].starts_with(&format!("record-error:id={parent_id}")),
        "the record after-error proxy runs first: {lines:?}"
    );
    assert!(
        lines[1].starts_with(&format!("model-error:id={parent_id}")),
        "the model after-error slot runs inside the record layer: {lines:?}"
    );
    assert!(
        lines[1].contains("Failed to delete record."),
        "the model error carries the prepared delete message: {lines:?}"
    );
}
