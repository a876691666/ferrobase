// id: spec-record-008
// pb_ref: OnRecordAfterUpdateSuccess — core/record_model.go:188 (PocketBase v0.42.3)
// design intent: `OnRecordAfterUpdateSuccess` fires after the UPDATE committed,
// for cache invalidation and change broadcast (PocketBase's realtime broadcast
// hangs off this layer). The event carries the new stored values; mutating that
// record no longer reaches the response or the row, and a handler error is only
// logged because the update is already committed.
//
// Ferrobase matches the payload and the error semantics: the success handler
// gets the stored record, its mutation does not rewrite the response, and
// returning an error keeps the HTTP answer at `200`.
//
// 场景摘要：绑 OnRecordAfterUpdateSuccess；PATCH 一条断言回调 1 次且读到新值；
// 若同一请求内 hook 抛错断言 API 仍返回 200（after 槽不回滚已提交的更新）。

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Observes the committed update row and errors on `v3`.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct UpdateSuccessErrorHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordUpdateSuccess,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for UpdateSuccessErrorHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let title = ctx.event().record.get_str("title");
        push(&self.log, format!("success:title={title}"));
        if title == "v3" {
            // After-commit handler error: logged, never surfaced
            // and never rolls the committed UPDATE back.
            return Err(Error::Hook("after-success boom".to_owned()));
        }
        ctx.event_mut().record.set("title", "hooked");
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_008_after_update_success_errors_do_not_roll_the_write_back() {
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        update_success_error_hook_with_instance_record_update_success(
            app.hooks_mut(),
            UpdateSuccessErrorHook { log },
        );
    })
    .await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    let id = seed_record(&app, "posts", json!({"title": "v1"})).await;

    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "v2"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(
        reply.json()["title"],
        json!("v2"),
        "the success-hook mutation must not rewrite the response"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `posts`").await,
        Some("v2".to_owned()),
        "the success-hook mutation must not rewrite the row"
    );

    // The hook returns an error on this update; the committed write survives
    // and the API still answers 200.
    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "v3"}),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "a success-hook error must not turn a committed update into a failure: {}",
        reply.text()
    );
    assert_eq!(reply.json()["title"], json!("v3"));
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `posts`").await,
        Some("v3".to_owned()),
        "the committed update is not rolled back by the after-success error"
    );
    assert_eq!(
        take(&seen),
        vec!["success:title=v2".to_owned(), "success:title=v3".to_owned(),],
        "the success slot fired once per committed update"
    );
}
