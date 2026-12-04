// id: spec-record-010
// pb_ref: OnRecordDelete — core/record_model.go:224 (PocketBase v0.42.3)
// design intent: `OnRecordDelete` is the delete chain's before leg. A handler
// error blocks the delete (an extra gate on top of the delete rule) and leaves
// the record in place; otherwise the delete proceeds and later delete slots see
// the loaded record.
//
// Ferrobase matches the veto and the status: a before-slot error renders
// PocketBase's `400 Failed to delete record. ...` envelope and nothing is
// removed. Payload difference (documented in the group header): Ferrobase fires
// the before slot after the rule gate but before the row load, so the before
// event carries only the target id; the stored row is hydrated for the
// `on_record_delete_execute`/success slots. The scenario pins the id-only
// before payload and the fully loaded execute payload; the execute slot is a
// chain, so its handler calls `e.Next()` to let the row DELETE and the relation
// cascade run.
//
// 场景摘要：绑 OnRecordDelete 对特定 id 返回 Err；DELETE 该记录断言 400 且记录
// 仍在；换一个 id 断言 204 且 execute 回调里 `event.record` 已加载完整。

use std::sync::Mutex;

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Vetoes the delete when the target id matches the blocked cell.
///
/// Stateful (it owns the observation log and the veto cell), so it is bound
/// through the generated `*_with_instance` function instead of a `default`
/// install.
struct DeleteVetoPolicyHook {
    log: Log<String>,
    /// The id the policy blocks (empty means "block nothing").
    blocked: Arc<Mutex<Option<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordDelete,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for DeleteVetoPolicyHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // The before event is fired before the row load in Ferrobase,
        // so only the id is known here (PocketBase loads it first).
        let (id, title) = {
            let event = ctx.event();
            (event.record.id().to_owned(), event.record.get_str("title"))
        };
        let blocked_id = self.blocked.lock().expect("veto cell").clone();
        push(&self.log, format!("before:id={id}:title={title}"));
        if blocked_id.as_deref() == Some(id.as_str()) {
            return Err(Error::Hook("delete is blocked by policy".to_owned()));
        }
        Ok(())
    }
}

/// The loaded execute gate: calls `next()` so the DELETE and cascade run.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct DeleteExecuteLogHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordDeleteExecute,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for DeleteExecuteLogHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let (id, title) = {
            let event = ctx.event();
            (event.record.id().to_owned(), event.record.get_str("title"))
        };
        push(&self.log, format!("execute:id={id}:title={title}"));
        // `on_record_delete_execute` gets the loaded stored row and is a chain:
        // `next()` runs the row DELETE plus the relation cascade, while a
        // handler that returns without it would keep the row.
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_record_010_delete_before_is_an_extra_veto_gate() {
    let seen: Log<String> = Arc::default();
    let blocked: Arc<Mutex<Option<String>>> = Arc::default();
    let log = Arc::clone(&seen);
    let veto = Arc::clone(&blocked);
    let app = boot_with_app(move |app| {
        delete_veto_policy_hook_with_instance_record_delete(
            app.hooks_mut(),
            DeleteVetoPolicyHook {
                log: Arc::clone(&log),
                blocked: veto,
            },
        );
        delete_execute_log_hook_with_instance_record_delete_execute(
            app.hooks_mut(),
            DeleteExecuteLogHook { log },
        );
    })
    .await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    let blocked_id = seed_record(&app, "posts", json!({"title": "blocked"})).await;
    *blocked.lock().expect("veto cell") = Some(blocked_id.clone());
    let allowed_id = seed_record(&app, "posts", json!({"title": "allowed"})).await;

    // The vetoed delete answers the delete envelope and the row stays.
    let reply = delete_as(
        &app,
        &format!("/api/collections/posts/records/{blocked_id}"),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "vetoed delete response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!(
            "Failed to delete record. Make sure that the record is not part of a required relation reference."
        ),
        "a before-slot veto renders PocketBase's delete envelope"
    );
    let reply = get_as(
        &app,
        &format!("/api/collections/posts/records/{blocked_id}"),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "the vetoed record still exists");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        2,
        "the vetoed delete removed nothing"
    );
    assert_eq!(
        take(&seen),
        vec![format!("before:id={blocked_id}:title=")],
        "only the id-only before payload fired; no execute/success ran"
    );

    // A different id passes the gate: 204 with no body, and the execute slot
    // sees the full stored row.
    let reply = delete_as(
        &app,
        &format!("/api/collections/posts/records/{allowed_id}"),
        None,
    )
    .await;
    assert_eq!(reply.status, 204, "allowed delete: {}", reply.text());
    assert!(reply.text().is_empty(), "a delete answers no body");
    assert_eq!(
        take(&seen),
        vec![
            format!("before:id={blocked_id}:title="),
            format!("before:id={allowed_id}:title="),
            format!("execute:id={allowed_id}:title=allowed"),
        ],
        "the execute slot receives the fully loaded record"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        1,
        "only the allowed row was removed"
    );
}
