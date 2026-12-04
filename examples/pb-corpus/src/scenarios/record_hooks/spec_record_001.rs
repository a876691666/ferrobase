// id: spec-record-001
// pb_ref: OnRecordValidate — core/record_model.go:62 (PocketBase v0.42.3)
// design intent: `OnRecordValidate` is the record-level proxy of
// `OnModelValidate`: it fires before the schema field validators, so an
// extension can attach business validation without type-asserting the generic
// model. It is a tagged hook (`[collection.Name, collection.Id]`), so a handler
// bound to `posts` never sees another collection's writes.
//
// Ferrobase matches the stage and the tag scope: `on_record_validate` runs
// after `on_model_validate` and before the field validation pass, and its
// handler error renders PocketBase's `400` envelope verbatim. A typed
// `Error::api` keeps the field-scoped `data` object (`e.Record.AddFieldError` +
// `e.BadRequestError` in Go).
//
// 场景摘要：绑 `on_record_validate("posts")`，title 含 "spam" 时返回 Err；
// POST 该 title 断言 400、错误体指向 title 且库中 0 行；创建 users 记录断言
// 该 tag 化 hook 不触发。

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Rejects a `title` containing "spam" with a field-scoped envelope.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct SpamTitleValidateHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordValidate,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for SpamTitleValidateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let (collection, title) = {
            let event = ctx.event();
            (
                event.record.collection().name.clone(),
                event.record.get_str("title"),
            )
        };
        self.log
            .lock()
            .expect("validate observation log")
            .push(format!("{collection}:{title}"));
        if title.contains("spam") {
            // Go: `e.Record.AddFieldError("title", ...)` then
            // `e.BadRequestError(...)`; the envelope keeps the
            // field-scoped data object.
            return Err(Error::api(
                400,
                "Failed to create record.",
                json!({
                    "title": {
                        "code": "validation_invalid_value",
                        "message": "spam is not allowed.",
                    },
                }),
            ));
        }
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_001_validate_hook_rejects_business_rule_by_tag() {
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        spam_title_validate_hook_with_instance_record_validate(
            app.hooks_mut(),
            SpamTitleValidateHook { log },
        );
    })
    .await;
    create_base(
        &app,
        "posts",
        vec![Field::text("title").with_required(true)],
    )
    .await;

    // The business rule rejects before the INSERT: the 400 envelope points at
    // `title` and nothing reaches the table.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "fresh spam"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "rejected create response: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["status"], json!(400));
    assert_eq!(
        body["message"],
        json!("Failed to create record."),
        "the envelope keeps PocketBase's record-create message: {body}"
    );
    assert_eq!(
        body["data"]["title"]["code"],
        json!("validation_invalid_value"),
        "the envelope must point at the offending field: {body}"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        0,
        "a validate-hook abort must leave no row behind"
    );
    assert_eq!(
        take(&seen),
        vec!["posts:fresh spam".to_owned()],
        "the hook observed the submitted value exactly once"
    );

    // A valid value passes the same hook and is written normally.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "clean"}),
    )
    .await;
    assert_eq!(reply.status, 200, "valid create response: {}", reply.text());
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        1,
        "the clean create is persisted"
    );

    // The tag is the collection, not the whole record domain: a `users`
    // record write must not reach the `posts` handler.
    open_users_collection(&app, vec![]).await;
    let reply = post_json(
        &app,
        "/api/collections/users/records",
        json!({
            "email": "validate@corpus.local",
            "password": "corpus-pass-1",
            "passwordConfirm": "corpus-pass-1",
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "users create: {}", reply.text());
    let lines = take(&seen);
    assert_eq!(
        lines.len(),
        2,
        "the posts-tagged validate hook must not fire for users: {lines:?}"
    );
    assert!(
        lines.iter().all(|line| line.starts_with("posts:")),
        "only posts writes are observed by the posts tag: {lines:?}"
    );
}
