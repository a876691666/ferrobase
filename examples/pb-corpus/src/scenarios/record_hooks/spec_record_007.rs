// id: spec-record-007
// pb_ref: OnRecordUpdateExecute — core/record_model.go:170 (PocketBase v0.42.3)
// design intent: `OnRecordUpdateExecute` is the last gate before the UPDATE. It
// runs after validation, its mutations are persisted (PocketBase's "force a
// field after validation" / optimistic-lock use case), and a handler error
// aborts before the SQL, leaving the stored row untouched.
//
// Ferrobase matches the stage, persistence and abort. One deliberate difference:
// the execute event is hydrated from the values about to be written
// (`submitted_record`), so it carries the merged current values but **no**
// `original()` snapshot; the old row is only on the before event (P4). The
// scenario therefore compares against the old value captured in the before
// hook, exactly the pair PocketBase's `e.Record`/`e.Record.Original()` exposes,
// and documents `original().is_empty()` on the execute event.
//
// 场景摘要：绑 OnRecordUpdateExecute 比较 original 与当前值；PATCH 后断言 hook
// 看到的是「提交值」而数据库最终是 hook 改写值，且 hook 返回 Err 时 400 且库未变。

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Logs the merged current value plus the old row (`Original()`).
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct UpdateBeforeLogHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordUpdate,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for UpdateBeforeLogHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let (current, original) = {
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
            )
        };
        push(
            &self.log,
            format!("before:current={current}:original={original}"),
        );
        ctx.next().await
    }
}

/// The execute gate: forces `title` and vetoes on an optimistic-lock mismatch.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct UpdateExecuteGateHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordUpdateExecute,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for UpdateExecuteGateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // The value the client submitted (the before slot did not
        // rewrite it) and the row the UPDATE would write.
        let (current, original_empty) = {
            let event = ctx.event();
            (
                event.record.get_str("title"),
                event.record.original().is_empty(),
            )
        };
        ctx.event_mut().record.set("title", "final");
        push(
            &self.log,
            format!("execute:current={current}:original_empty={original_empty}"),
        );
        if current == "reject" {
            return Err(Error::Hook("optimistic lock mismatch".to_owned()));
        }
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_007_update_execute_is_the_last_gate_before_update() {
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        update_before_log_hook_with_instance_record_update(
            app.hooks_mut(),
            UpdateBeforeLogHook {
                log: Arc::clone(&log),
            },
        );
        update_execute_gate_hook_with_instance_record_update_execute(
            app.hooks_mut(),
            UpdateExecuteGateHook { log },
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

    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "submitted"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(
        reply.json()["title"],
        json!("final"),
        "the execute-slot rewrite is the written value"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `posts`").await,
        Some("final".to_owned()),
        "the execute-slot rewrite reached SQLite"
    );
    assert_eq!(
        take(&seen),
        vec![
            "before:current=submitted:original=old".to_owned(),
            "execute:current=submitted:original_empty=true".to_owned(),
        ],
        "the execute slot sees the submitted value; the old row is on the before slot"
    );

    // A handler error aborts before the UPDATE: the stored value is unchanged.
    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "reject"}),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "execute-abort response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Failed to update record."),
        "a plain hook abort renders PocketBase's update envelope"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `posts`").await,
        Some("final".to_owned()),
        "the aborted update left the stored row untouched"
    );
    assert_eq!(take(&seen).len(), 4, "each request fired both slots");
}
