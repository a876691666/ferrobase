// id: spec-record-004
// pb_ref: OnRecordAfterCreateSuccess — core/record_model.go:116 (PocketBase v0.42.3)
// design intent: `OnRecordAfterCreateSuccess` fires after the create committed,
// for the extension's post-write side effects (welcome mail, external index).
// The record can no longer be rolled back, and mutating `e.Record` there does
// not change what the client already received: PocketBase serializes the
// response from the saved record before the after-success hook's mutation is
// visible on the wire.
//
// Ferrobase matches that contract: the success handler receives a stored-record
// clone (id and autodates filled) and its mutation reaches neither the response
// nor SQLite.
//
// 场景摘要：绑 OnRecordAfterCreateSuccess；API 创建一条断言回调 1 次、
// `event.record.id` 非空、autodate `created` 已填；在 hook 里改字段断言 API
// 响应仍是原值（该槽不影响已写响应）。

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Observes the committed create row and records what it saw.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct CreateSuccessObserverHook {
    /// `(id, id is non-empty, created autodate is filled)`.
    log: Log<(String, bool, bool)>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordCreateSuccess,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for CreateSuccessObserverHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let id = event.record.id().to_owned();
        let created_filled = !event.record.get_str("created").is_empty();
        let id_filled = !id.is_empty();
        // A post-commit mutation: no later write uses this record, so
        // it must not reach the response or SQLite.
        event.record.set("title", "hooked");
        self.log
            .lock()
            .expect("after-create-success log")
            .push((id, id_filled, created_filled));
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_004_after_create_success_observes_the_committed_row() {
    let seen: Log<(String, bool, bool)> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        create_success_observer_hook_with_instance_record_create_success(
            app.hooks_mut(),
            CreateSuccessObserverHook { log },
        );
    })
    .await;
    create_base(
        &app,
        "posts",
        vec![
            Field::text("title"),
            Field::autodate_created("created"),
            Field::autodate_updated("updated"),
        ],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "original"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    let id = created["id"]
        .as_str()
        .expect("created record id")
        .to_owned();

    let observed = take(&seen);
    assert_eq!(
        observed.len(),
        1,
        "the after-success hook fired exactly once"
    );
    assert_eq!(observed[0].0, id, "the callback sees the committed record");
    assert!(observed[0].1, "the event record id is non-empty");
    assert!(
        observed[0].2,
        "the autodate `created` column is filled on the success event"
    );

    // The hook's mutation is not the response, and not the row.
    assert_eq!(
        created["title"],
        json!("original"),
        "the after-success mutation must not rewrite the response"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `posts`").await,
        Some("original".to_owned()),
        "the after-success mutation must not rewrite the stored row"
    );
}
