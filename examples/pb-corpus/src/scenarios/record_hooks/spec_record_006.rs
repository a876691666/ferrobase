// id: spec-record-006
// pb_ref: OnRecordUpdate — core/record_model.go:152 (PocketBase v0.42.3)
// design intent: `OnRecordUpdate` is the update chain's before leg. PocketBase
// loads the stored row, applies the submitted patch (`form.Load`) and hands the
// hook the merged record whose `Original()` is the old row; a handler may
// rewrite fields and the shared record is what the UPDATE persists.
//
// Ferrobase matches the payload now (P4): `event.record` is the stored row with
// the submitted patch loaded on top, `event.record.original()` is the old row,
// and the before-slot delta is folded into the patch that validation and the
// UPDATE see (W15). The one difference: the record-before slot is observe-only,
// not a chain, so the `e.Next()`-then-inspect half is asserted on the
// after-success slot instead (the UPDATE runs after the handler returns).
//
// 场景摘要：绑 OnRecordUpdate 在 next 前把某个字段改成常量；PATCH 断言 200、
// 响应与库中都是该常量；断言 hook 看到「旧行 + patch」合并记录与旧行
// original()，且 next 之后的观测由 after-success 槽完成。

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Sees the merged before-record (old row + patch) and forces `title`.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct UpdateBeforeHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordUpdate,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for UpdateBeforeHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // PocketBase's `e.Record` after `form.Load(data)`: the stored
        // row with the patch on top, `Original()` the old row.
        let (submitted, original, untouched_note) = {
            let event = ctx.event();
            (
                event.record.get_str("title"),
                event
                    .record
                    .original()
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                event.record.get_str("note"),
            )
        };
        // The before-slot mutation is part of the UPDATE (W15).
        ctx.event_mut().record.set("title", "forced");
        push(
            &self.log,
            format!("before:submitted={submitted}:original={original}:note={untouched_note}"),
        );
        ctx.next().await
    }
}

/// Logs the committed update row.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct UpdateSuccessLogHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordUpdateSuccess,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for UpdateSuccessLogHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let title = ctx.event().record.get_str("title");
        push(&self.log, format!("success:title={title}"));
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_006_update_before_sees_the_merged_record() {
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        update_before_hook_with_instance_record_update(
            app.hooks_mut(),
            UpdateBeforeHook {
                log: Arc::clone(&log),
            },
        );
        update_success_log_hook_with_instance_record_update_success(
            app.hooks_mut(),
            UpdateSuccessLogHook { log },
        );
    })
    .await;
    create_base(
        &app,
        "posts",
        vec![Field::text("title"), Field::text("note")],
    )
    .await;
    let id = seed_record(&app, "posts", json!({"title": "old", "note": "keep"})).await;

    // A name-only patch still exposes the stored `note` on the event record.
    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "new"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(
        reply.json()["title"],
        json!("forced"),
        "the before-slot constant is what the UPDATE wrote"
    );
    assert_eq!(
        reply.json()["note"],
        json!("keep"),
        "unsubmitted fields keep their stored values"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `posts`").await,
        Some("forced".to_owned()),
        "the before-slot mutation reached SQLite"
    );

    let lines = take(&seen);
    assert_eq!(
        lines,
        vec![
            "before:submitted=new:original=old:note=keep".to_owned(),
            "success:title=forced".to_owned(),
        ],
        "the merged event sees patch + old row, and the success slot sees the write"
    );
}
