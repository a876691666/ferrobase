// id: spec-record-011
// pb_ref: OnRecordDeleteExecute — core/record_model.go:242 (PocketBase v0.42.3)
// design intent: `OnRecordDeleteExecute` is the delete chain's last gate before
// the DELETE and the relation cascade. A handler that returns without
// `e.Next()` skips the actual delete even though the HTTP request already
// answered success, and a handler error aborts the request; either way the row
// survives. A later, released attempt can still remove it.
//
// 场景摘要：绑 OnRecordDeleteExecute 在闸门关闭时直接返回（不调 next）；DELETE
// 断言 204 且记录仍存在；放开闸门后再次 DELETE 断言 204 且记录消失。

use std::sync::atomic::{AtomicBool, Ordering};

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Gates the physical delete: a closed gate returns without calling `next()`.
///
/// Stateful (it owns the observation log and the release flag), so it is bound
/// through the generated `*_with_instance` function instead of a `default`
/// install.
struct DeleteExecuteGateHook {
    log: Log<String>,
    /// Whether the chain may run the row DELETE and the cascade.
    released: Arc<AtomicBool>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordDeleteExecute,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for DeleteExecuteGateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let id = ctx.event().record.id().to_owned();
        let closed = !self.released.load(Ordering::SeqCst);
        push(&self.log, format!("execute:id={id}:blocked={closed}"));
        if closed {
            // No `ctx.next()`: the chain stops before the row
            // DELETE and the cascade, so the endpoint still answers
            // its normal 204 while the row survives.
            return Ok(());
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_record_011_delete_execute_can_gate_the_physical_delete() {
    let released = Arc::new(AtomicBool::new(false));
    let gate = Arc::clone(&released);
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        delete_execute_gate_hook_with_instance_record_delete_execute(
            app.hooks_mut(),
            DeleteExecuteGateHook {
                log,
                released: gate,
            },
        );
    })
    .await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    let id = seed_record(&app, "posts", json!({"title": "gated"})).await;

    let path = format!("/api/collections/posts/records/{id}");
    let reply = delete_as(&app, &path, None).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "gated delete response: {}",
        reply.text()
    );
    assert!(
        reply.text().is_empty(),
        "a skipped delete still answers no body"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        1,
        "a handler that returns without e.Next() keeps the row"
    );
    let reply = get_as(&app, &path, None).await;
    assert_eq!(reply.status, 200, "the gated row is still addressable");

    // Release the gate: the next attempt calls `next()` and removes the row.
    released.store(true, Ordering::SeqCst);
    let reply = delete_as(&app, &path, None).await;
    assert_eq!(reply.status, 204, "released delete: {}", reply.text());
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        0,
        "the released delete removed the row"
    );
    let reply = get_as(&app, &path, None).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "the released row is gone"
    );
    assert_eq!(
        take(&seen),
        vec![
            format!("execute:id={id}:blocked=true"),
            format!("execute:id={id}:blocked=false"),
        ],
        "the execute hook ran once per DELETE attempt"
    );
}
