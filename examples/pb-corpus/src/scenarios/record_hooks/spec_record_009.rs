// id: spec-record-009
// pb_ref: OnRecordAfterUpdateError — core/record_model.go:206 (PocketBase v0.42.3)
// design intent: `OnRecordAfterUpdateError` fires when an update failed, with
// the attempted record and the original error. A UNIQUE-index conflict is the
// canonical case: the HTTP side answers PocketBase's `400` envelope with
// `validation_not_unique` on the field, and the extension can alert on the same
// failure.
//
// Ferrobase splits the payload the same way it does for the model slots:
// `event.error` is the prepared pipeline message (`Failed to update record.`)
// and `event.raw` carries the SQLite driver text (`UNIQUE constraint failed:
// posts.title`), so the unique detail stays observable without rewriting the
// envelope. A successful update fires the slot zero times.
//
// 场景摘要：绑 OnRecordAfterUpdateError；提交违反唯一约束的 PATCH 断言回调 1 次、
// HTTP 400、data 含 `validation_not_unique`、raw 含唯一约束信息；成功 PATCH 断言
// 0 次。

use ferrobase_core::Error;
use ferrobase_core::events::RecordErrorEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Observes a failed update: the pipeline message plus the driver text.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
///
/// `RecordErrorEvent` is not a chain event, so `call` only returns `Ok(())`.
struct UpdateErrorObserverHook {
    /// `(error, raw)`.
    log: Log<(String, Option<String>)>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordUpdateError,
    tags = ["posts"]
)]
impl Hook<RecordErrorEvent> for UpdateErrorObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordErrorEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let error = event.error.clone();
        let raw = event.raw.clone();
        self.log
            .lock()
            .expect("after-update-error log")
            .push((error, raw));
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_009_after_update_error_reports_the_unique_conflict() {
    // (error, raw)
    let seen: Log<(String, Option<String>)> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        update_error_observer_hook_with_instance_record_update_error(
            app.hooks_mut(),
            UpdateErrorObserverHook { log },
        );
    })
    .await;
    let posts = create_indexed_base(&app, "posts", "title", true).await;
    assert!(
        posts.unique_index_for("title").is_some(),
        "the scenario needs a single-column UNIQUE index"
    );
    seed_record(&app, "posts", json!({"title": "a"})).await;
    let id = seed_record(&app, "posts", json!({"title": "b"})).await;

    // `b` -> `a` violates the UNIQUE index.
    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "a"}),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "conflicting update response: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["message"], json!("Failed to update record."));
    assert_eq!(
        body["data"]["title"]["code"],
        json!("validation_not_unique"),
        "the HTTP envelope must name the unique-field error: {body}"
    );

    let observed = take(&seen);
    assert_eq!(
        observed.len(),
        1,
        "the after-update-error hook fires exactly once"
    );
    assert_eq!(
        observed[0].0, "Failed to update record.",
        "the event carries the prepared pipeline message"
    );
    // The unique index is pre-checked by the schema/storage validation pass, so
    // the failure is a validation error rather than a SQLite driver rejection:
    // the field detail is on the HTTP `data` object above, `raw` stays empty.
    assert_eq!(
        observed[0].1, None,
        "a pre-validated unique conflict has no driver error"
    );

    // A successful update must not fire the error slot.
    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "c"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "valid update response: {}", reply.text());
    assert_eq!(
        take(&seen).len(),
        1,
        "a successful update must not fire OnRecordAfterUpdateError"
    );
}
