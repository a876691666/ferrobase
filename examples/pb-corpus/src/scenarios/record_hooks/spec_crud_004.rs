// id: spec-crud-004
// pb_ref: OnRecordUpdateRequest — apis/record_crud.go:515 (PocketBase v0.42.3)
// design intent: `OnRecordUpdateRequest` wraps the update handler after the form
// was loaded: a handler may overwrite a submitted field before `e.Next()` (the
// submitted value then no longer wins) or reject the request. `form.SetRecord`
// makes the event record's fields part of the patch the default submits.
//
// Ferrobase matches the chain: `event.record` carries the target id, a field
// set before `next()` is laid over the submitted patch, and a handler error
// aborts with PocketBase's generic request `400`, leaving the row untouched.
//
// 场景摘要：绑 OnRecordUpdateRequest 覆盖一个被提交的字段；PATCH 断言 200 且
// 响应是覆盖后的值（提交值不生效）；hook 返回 Err 断言 400 且库未变。

use std::sync::atomic::{AtomicBool, Ordering};

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Overrides the submitted `title`, or rejects the request.
///
/// Stateful (it owns the observation log and the reject flag), so it is bound
/// through the generated `*_with_instance` function instead of a `default`
/// install.
struct UpdateOverrideHook {
    log: Log<String>,
    /// Whether the handler rejects the request instead of overriding.
    reject: Arc<AtomicBool>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordUpdateRequest,
    tags = ["posts"]
)]
impl Hook<RecordRequestEvent> for UpdateOverrideHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        let id = ctx
            .event()
            .record
            .as_ref()
            .map(|record| record.id().to_owned())
            .unwrap_or_default();
        push(&self.log, format!("update-request:id={id}"));
        if self.reject.load(Ordering::SeqCst) {
            return Err(Error::Hook("rejected".to_owned()));
        }
        // The handler-chosen value replaces the submitted `title`
        // before the default loads the patch.
        if let Some(record) = ctx.event_mut().record.as_mut() {
            record.set("title", "server-override");
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_crud_004_update_request_overrides_the_submitted_field() {
    let reject = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&reject);
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        update_override_hook_with_instance_record_update_request(
            app.hooks_mut(),
            UpdateOverrideHook { log, reject: flag },
        );
    })
    .await;
    create_base(
        &app,
        "posts",
        vec![Field::text("title"), Field::text("note")],
    )
    .await;
    let id = seed_record(&app, "posts", json!({"title": "keep", "note": "n"})).await;
    let path = format!("/api/collections/posts/records/{id}");

    let reply = patch_json(&app, &path, json!({"title": "submitted"}), None).await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(
        reply.json()["title"],
        json!("server-override"),
        "the request hook's override is what the response reports"
    );
    assert_eq!(
        reply.json()["note"],
        json!("n"),
        "untouched fields keep their stored values"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `posts`").await,
        Some("server-override".to_owned()),
        "the submitted value did not win over the request hook"
    );

    // Rejection: the default never runs, the row is unchanged.
    reject.store(true, Ordering::SeqCst);
    let reply = patch_json(&app, &path, json!({"title": "again"}), None).await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "rejected update response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Something went wrong while processing your request."),
        "a request-hook abort renders PocketBase's generic request 400"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `posts`").await,
        Some("server-override".to_owned()),
        "the rejected request left the row untouched"
    );
    assert_eq!(
        take(&seen),
        vec![
            format!("update-request:id={id}"),
            format!("update-request:id={id}"),
        ],
        "the request hook saw the target id on both requests"
    );
}
