// id: spec-record-013
// pb_ref: OnRecordAfterDeleteError — core/record_model.go:278 (PocketBase v0.42.3)
// design intent: `OnRecordAfterDeleteError` fires when a delete failed, so an
// extension can alert or compensate. The canonical failure is a relation
// integrity check: deleting a record still referenced by a required,
// non-cascade relation aborts the whole delete with PocketBase's `400`
// envelope, and the record stays.
//
// Ferrobase matches the contract: the cascade error is reported through the
// delete envelope, the row survives, and the after-error slot receives the
// prepared message plus the driver-layer detail on `event.raw` (here the
// cascade's required-reference text). A successful delete fires the slot zero
// times.
//
// 场景摘要：绑 OnRecordAfterDeleteError；对仍被 required relation 引用的记录
// DELETE 断言回调 1 次、HTTP 400、记录仍在、raw 指出 required reference；成功
// 删除断言 0 次。

use ferrobase_core::Error;
use ferrobase_core::events::RecordErrorEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Observes a failed delete: the prepared message, the raw text and the id.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
///
/// `RecordErrorEvent` is not a chain event, so `call` only returns `Ok(())`.
struct DeleteErrorObserverHook {
    /// `(error, raw, record id)`.
    log: Log<(String, Option<String>, String)>,
}

#[ferrobase_hook_derive::hook(
    module = "parents",
    RecordDeleteError,
    tags = ["parents"]
)]
impl Hook<RecordErrorEvent> for DeleteErrorObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordErrorEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let error = event.error.clone();
        let raw = event.raw.clone();
        let id = event.record.id().to_owned();
        self.log
            .lock()
            .expect("after-delete-error log")
            .push((error, raw, id));
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_013_after_delete_error_reports_the_required_reference() {
    // (error, raw, record id)
    let seen: Log<(String, Option<String>, String)> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        delete_error_observer_hook_with_instance_record_delete_error(
            app.hooks_mut(),
            DeleteErrorObserverHook { log },
        );
    })
    .await;
    let parents = create_base(&app, "parents", vec![Field::text("title")]).await;
    create_base(
        &app,
        "children",
        vec![
            Field::text("title"),
            // Required and not cascade-delete: PocketBase's required-reference
            // integrity check blocks deleting the parent.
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
    assert_eq!(
        reply.json()["message"],
        json!(
            "Failed to delete record. Make sure that the record is not part of a required relation reference."
        ),
        "a required-reference failure renders PocketBase's delete envelope"
    );

    let observed = take(&seen);
    assert_eq!(
        observed.len(),
        1,
        "the after-delete-error hook fires exactly once"
    );
    assert_eq!(
        observed[0].0,
        "Failed to delete record. Make sure that the record is not part of a required relation reference.",
        "the event carries the prepared pipeline message"
    );
    let raw = observed[0].1.as_deref().unwrap_or_default();
    assert!(
        raw.contains("part of a required reference"),
        "the raw payload names the blocking reference: {raw:?}"
    );
    assert_eq!(
        observed[0].2, parent_id,
        "the event carries the record the delete attempted"
    );
    let reply = get_as(
        &app,
        &format!("/api/collections/parents/records/{parent_id}"),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "the referenced parent still exists");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `children`").await,
        1,
        "the blocked delete removed nothing"
    );

    // A record with no reference deletes normally and fires no error slot.
    let free_id = seed_record(&app, "parents", json!({"title": "free"})).await;
    let reply = delete_as(
        &app,
        &format!("/api/collections/parents/records/{free_id}"),
        None,
    )
    .await;
    assert_eq!(reply.status, 204, "free delete: {}", reply.text());
    assert_eq!(
        take(&seen).len(),
        1,
        "a successful delete must not fire OnRecordAfterDeleteError"
    );
}
