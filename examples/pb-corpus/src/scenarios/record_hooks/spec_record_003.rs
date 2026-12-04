// id: spec-record-003
// pb_ref: OnRecordCreateExecute — core/record_model.go:98 (PocketBase v0.42.3)
// design intent: `OnRecordCreateExecute` is the last gate before the INSERT: it
// runs after the schema validation passed, so illegal data cannot reach it, and
// its mutations are what the INSERT persists (PocketBase's documented "force a
// field after validation" use case). A handler error aborts before the write
// and nothing is inserted. The primary key is the one refused mutation: the
// create pipeline staged the uploads and the post-write row lookup under the
// generated id, so a handler that changes `id` answers PocketBase's
// `validation_pk_change` `400` and no row is written.
//
// 场景摘要：绑 OnRecordCreateExecute 断言此时校验已过（非法数据到不了这里）；
// 改写 title 断言 200 且落库为改写值；改写 id 断言 400 validation_pk_change
// 且不落库；hook 返回 Err 断言 0 行落库。

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// The id the hook tries to force; it must never reach the table.
const FORCED_ID: &str = "forcedid0000001";

/// The execute gate: rewrites `title`, refuses a forced pk, or vetoes the write.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct CreateExecuteGateHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordCreateExecute,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for CreateExecuteGateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let submitted_title = ctx.event().record.get_str("title");
        {
            let event = ctx.event_mut();
            // A mutation of a normal field is persisted; forcing the
            // primary key is refused by the pipeline (see the header).
            event.record.set("title", "EXECUTE");
            if submitted_title == "force-id" {
                event.record.set("id", FORCED_ID);
            }
        }
        let id = ctx.event().record.id().to_owned();
        push(
            &self.log,
            format!("execute:submitted={submitted_title}:id={id}"),
        );
        if submitted_title == "reject" {
            return Err(Error::Hook("execute veto".to_owned()));
        }
        Ok(())
    }
}

#[tokio::test]
async fn spec_record_003_create_execute_is_the_last_gate_before_insert() {
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        create_execute_gate_hook_with_instance_record_create_execute(
            app.hooks_mut(),
            CreateExecuteGateHook { log },
        );
    })
    .await;
    create_base(
        &app,
        "posts",
        vec![Field::text("title").with_required(true)],
    )
    .await;

    // Schema validation runs before the execute slot: a missing required field
    // never reaches it.
    let reply = post_json(&app, "/api/collections/posts/records", json!({})).await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "invalid create response: {}",
        reply.text()
    );
    assert!(
        take(&seen).is_empty(),
        "invalid data must be rejected before OnRecordCreateExecute"
    );

    // A valid create reaches the gate; its normal-field rewrite is persisted.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "first"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    let id = created["id"]
        .as_str()
        .expect("created record id")
        .to_owned();
    assert_eq!(
        created["title"],
        json!("EXECUTE"),
        "the execute-slot rewrite is the written value"
    );
    assert_ne!(id, FORCED_ID, "the pipeline generated the row key");
    assert_eq!(
        db_count(
            &app,
            &format!("SELECT COUNT(*) FROM `posts` WHERE `id` = '{FORCED_ID}'")
        )
        .await,
        0,
        "the generated id is the only key that reached the table"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `posts`").await,
        Some("EXECUTE".to_owned()),
        "the execute-slot field rewrite reached SQLite"
    );
    assert_eq!(
        take(&seen).len(),
        1,
        "the execute hook fired once for the valid create"
    );

    // A handler that changes the primary key is refused: PocketBase's
    // `validation_pk_change` 400 and no INSERT.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "force-id"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "forced-id create response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Failed to create record."),
        "the forced key renders PocketBase's record-create envelope"
    );
    assert_eq!(
        reply.json()["data"]["id"]["code"],
        json!("validation_pk_change")
    );
    assert_eq!(
        reply.json()["data"]["id"]["message"],
        json!("The record primary key cannot be changed.")
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        1,
        "the refused create left no row"
    );
    let lines = take(&seen);
    assert_eq!(lines.len(), 2, "the execute hook ran once: {lines:?}");
    assert!(
        lines[1].ends_with(&format!(":id={FORCED_ID}")),
        "the handler did change the event record's id: {lines:?}"
    );

    // A handler error aborts the INSERT and fires the create error slots.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "reject"}),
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
        json!("Failed to create record."),
        "a plain hook abort renders PocketBase's record-create envelope"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        1,
        "the aborted create left no row"
    );
    assert_eq!(
        take(&seen).len(),
        3,
        "the execute hook observed the rejected create"
    );
}
