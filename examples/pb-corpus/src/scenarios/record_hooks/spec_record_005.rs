// id: spec-record-005
// pb_ref: OnRecordAfterCreateError — core/record_model.go:134 (PocketBase v0.42.3)
// design intent: `OnRecordAfterCreateError` fires when a create failed, with the
// original error and the attempted record, so the extension can alert or
// compensate. It fires for every failure after the before slot — rule denial,
// validation, execute abort, database error — and never for a successful
// create.
//
// Ferrobase matches the trigger points and the payload: `event.error` carries
// the pipeline failure text (the same text the HTTP envelope uses),
// `event.record` is the attempted record (still a draft with a generated id),
// and a successful create fires the slot zero times.
//
// 场景摘要：绑 OnRecordAfterCreateError；用必填字段缺失触发 400，断言回调 1 次、
// `event.error` 非空、`event.record` 仍是提交的草稿；成功创建时断言 0 次。

use ferrobase_core::Error;
use ferrobase_core::events::RecordErrorEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Observes a failed create: the pipeline error plus the attempted draft.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
///
/// `RecordErrorEvent` is not a chain event, so `call` only returns `Ok(())`.
struct CreateErrorObserverHook {
    /// `(error, raw, title, id, action)`.
    log: Log<(String, Option<String>, String, String, String)>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordCreateError,
    tags = ["posts"]
)]
impl Hook<RecordErrorEvent> for CreateErrorObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordErrorEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let error = event.error.clone();
        let raw = event.raw.clone();
        let title = event.record.get_str("title");
        let id = event.record.id().to_owned();
        let action = format!("{:?}", event.action);
        self.log
            .lock()
            .expect("after-create-error log")
            .push((error, raw, title, id, action));
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_005_after_create_error_carries_the_draft_and_the_error() {
    // (error, raw, title, id, action)
    let seen: Log<(String, Option<String>, String, String, String)> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        create_error_observer_hook_with_instance_record_create_error(
            app.hooks_mut(),
            CreateErrorObserverHook { log },
        );
    })
    .await;
    create_base(
        &app,
        "posts",
        vec![Field::text("title").with_required(true)],
    )
    .await;

    // Missing required field: schema validation fails after the before slot.
    let reply = post_json(&app, "/api/collections/posts/records", json!({})).await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "invalid create response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Failed to create record."),
        "the HTTP side keeps PocketBase's create envelope"
    );

    let observed = take(&seen);
    assert_eq!(
        observed.len(),
        1,
        "the after-create-error hook fires exactly once for the failure"
    );
    let (error, raw, title, id, action) = &observed[0];
    assert_eq!(
        error, "Failed to create record.",
        "the event carries the prepared pipeline error"
    );
    assert_eq!(
        *raw, None,
        "a schema validation failure has no driver error to expose"
    );
    assert_eq!(title, "", "the attempted record is the submitted draft");
    assert!(!id.is_empty(), "the draft already carries its generated id");
    assert_eq!(action, "Create", "the event names the lifecycle action");

    // A successful create must not fire the error slot.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "ok"}),
    )
    .await;
    assert_eq!(reply.status, 200, "valid create response: {}", reply.text());
    assert_eq!(
        take(&seen).len(),
        1,
        "a successful create must not fire OnRecordAfterCreateError"
    );
}
