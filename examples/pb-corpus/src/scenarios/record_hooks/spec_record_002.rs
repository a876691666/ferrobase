// id: spec-record-002
// pb_ref: OnRecordCreate — core/record_model.go:80 (PocketBase v0.42.3)
// design intent: PocketBase's `OnRecordCreate` is a chain around the model save:
// a handler may rewrite the submitted data before `e.Next()` (the save persists
// it) and observes the inserted record after it. The record proxy sits at
// priority `-99` on the model chain, so with default priorities the record
// handler runs before the user's `OnModelCreate` handler.
//
// Ferrobase differences (documented in the group header):
// * the record-before slot is observe-only, not a chain: `event.next()` is a
//   no-op and the INSERT happens after the handler returns. The generated id is
//   already on the event (it is assigned before the slot), so "the id is
//   non-empty after `next()`" proves the prepared record, not the INSERT; the
//   after-success slot proves the write.
// * a before-slot mutation is persisted (PocketBase's shared-`*core.Record`
//   contract, W15), which the `slug` field below pins.
// * `on_record_create` runs before `on_model_create` (the outer record layer),
//   matching the `-99` proxy ordering.
//
// 场景摘要：绑 OnRecordCreate 在 next 前设 slug、在 next 后读 `event.record.id`；
// POST 断言 200、响应 slug 与库一致，且 next 之后能读到非空 id；断言默认优先级下
// on_record_create 先于 on_model_create。

use ferrobase_core::Error;
use ferrobase_core::events::ModelEvent;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// `OnRecordCreate("posts")`: rewrites `slug` before the save, then observes.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct RecordBeforeHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordCreate,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for RecordBeforeHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // Before `e.Next()`: rewrite the submitted data. PocketBase's
        // save persists the shared record, and Ferrobase applies the
        // before-slot delta to the INSERT values.
        let (id_before, slug_before) = {
            let event = ctx.event_mut();
            event.record.set("slug", "from-before");
            (event.record.id().to_owned(), event.record.get_str("slug"))
        };
        push(
            &self.log,
            format!("record-before:id={id_before}:slug={slug_before}"),
        );
        // After `e.Next()`: in Go this runs after the INSERT. In
        // Ferrobase the slot is observe-only, so this proves the
        // prepared id is still there; the success slot below proves
        // the row exists.
        ctx.next().await?;
        let (id_after, slug_after) = {
            let event = ctx.event();
            (event.record.id().to_owned(), event.record.get_str("slug"))
        };
        assert!(!id_after.is_empty(), "the prepared record carries its id");
        push(
            &self.log,
            format!("record-before-after-next:id={id_after}:slug={slug_after}"),
        );
        Ok(())
    }
}

/// `OnModelCreate("posts")`: logs that the model layer ran for the record.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct ModelBeforeHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    ModelCreate,
    tags = ["posts"]
)]
impl Hook<ModelEvent> for ModelBeforeHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        // The tag is also the collection's physical table name, and a
        // collection save runs the model-create chain. Only the record
        // payload is this scenario's concern; `next()` must always run
        // so the collection save is not short-circuited.
        let is_record = matches!(ctx.event().model, ferrobase_core::ModelValue::Record(_));
        if is_record {
            push(&self.log, "model-before".to_owned());
        }
        ctx.next().await
    }
}

/// `OnRecordAfterCreateSuccess("posts")`: logs the committed row.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct RecordSuccessHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordCreateSuccess,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for RecordSuccessHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let id = event.record.id().to_owned();
        let slug = event.record.get_str("slug");
        push(&self.log, format!("record-success:id={id}:slug={slug}"));
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_002_create_before_is_the_record_layer_of_the_model_save() {
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        record_before_hook_with_instance_record_create(
            app.hooks_mut(),
            RecordBeforeHook {
                log: Arc::clone(&log),
            },
        );
        model_before_hook_with_instance_model_create(
            app.hooks_mut(),
            ModelBeforeHook {
                log: Arc::clone(&log),
            },
        );
        record_success_hook_with_instance_record_create_success(
            app.hooks_mut(),
            RecordSuccessHook { log },
        );
    })
    .await;
    create_base(
        &app,
        "posts",
        vec![Field::text("title"), Field::text("slug")],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "hello"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    let id = created["id"]
        .as_str()
        .expect("created record id")
        .to_owned();
    assert_eq!(
        created["slug"],
        json!("from-before"),
        "the before-slot rewrite must be part of the response"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `slug` FROM `posts`").await,
        Some("from-before".to_owned()),
        "the before-slot rewrite must reach SQLite, not just the response"
    );

    let lines = take(&seen);
    assert_eq!(
        lines.len(),
        4,
        "one record-before, one after-next, one model-before and one success: {lines:?}"
    );
    assert!(
        lines[0].starts_with(&format!("record-before:id={id}:slug=from-before")),
        "the before slot sees the prepared id and the rewritten slug: {lines:?}"
    );
    assert!(
        lines[1].starts_with(&format!(
            "record-before-after-next:id={id}:slug=from-before"
        )),
        "the id is still present after the (observe-only) next(): {lines:?}"
    );
    assert_eq!(
        lines[2], "model-before",
        "the record proxy runs before the model slot (PocketBase's -99 proxy)"
    );
    assert!(
        lines[3].starts_with(&format!("record-success:id={id}:slug=from-before")),
        "the after-success slot observes the committed row: {lines:?}"
    );
}
