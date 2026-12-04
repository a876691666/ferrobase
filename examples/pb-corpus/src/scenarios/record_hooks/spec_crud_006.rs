// id: spec-crud-006
// pb_ref: OnRecordCreateRequest — apis/record_crud.go:374 (PocketBase v0.42.3)
// design intent: PocketBase's request hooks invoke the default work through
// `e.Next()` and return its error, so a handler can inspect the result: the
// unique-conflict failure of the default `Submit` comes back as an `Err`, the
// HTTP response keeps the `400` envelope with `validation_not_unique`, and the
// row is not written.
//
// Ferrobase deviation (documented in `trigger_request_chain`): the default
// reports its result through the event's opaque response slot and returns
// `Ok(())`, so the handler's `next().await` is `Ok` even when the create
// failed — the handler cannot distinguish a failed default from a successful
// one, and the HTTP envelope is what carries the failure. The scenario pins
// both sides: the handler observes `Ok`, the client still receives the `400`
// with the unique-field error and no row is inserted.
//
// 场景摘要：绑 hook 在 next 之后检查返回值；让默认 Submit 触发唯一约束失败，
// 断言 HTTP 400 且 data 含 validation_not_unique、库中 0 新增行；成功路径断言
// hook 的 next 返回 Ok 且响应 200。

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Records whether the default's `next()` reported `Ok`.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct CreateNextResultHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordCreateRequest,
    tags = ["posts"]
)]
impl Hook<RecordRequestEvent> for CreateNextResultHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        // PocketBase: `e.Next()` returns the default's error.
        // Ferrobase: the default stores its response and returns Ok.
        let result = ctx.next().await;
        push(&self.log, format!("next_ok={}", result.is_ok()));
        result
    }
}

#[tokio::test]
async fn spec_crud_006_create_request_next_is_ok_while_the_envelope_carries_the_failure() {
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        create_next_result_hook_with_instance_record_create_request(
            app.hooks_mut(),
            CreateNextResultHook { log },
        );
    })
    .await;
    create_indexed_base(&app, "posts", "title", true).await;
    seed_record(&app, "posts", json!({"title": "same"})).await;
    // The seed create also went through the request hook; start the
    // observation from the requests under test.
    seen.lock().expect("create-request log").clear();

    // The default Submit hits the UNIQUE index.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "same"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "conflicting create response: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["message"], json!("Failed to create record."));
    assert_eq!(
        body["data"]["title"]["code"],
        json!("validation_not_unique"),
        "the HTTP envelope still carries the unique-field failure: {body}"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        1,
        "the conflicting create inserted no row"
    );
    assert_eq!(
        take(&seen),
        vec!["next_ok=true".to_owned()],
        "the handler sees Ok from next(), the failure is on the response slot"
    );

    // The success path: next() is Ok and the request answers 200.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "other"}),
    )
    .await;
    assert_eq!(reply.status, 200, "valid create response: {}", reply.text());
    assert_eq!(
        take(&seen),
        vec!["next_ok=true".to_owned(), "next_ok=true".to_owned()],
        "the handler saw Ok on both requests"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        2,
        "the valid create was inserted"
    );
}
