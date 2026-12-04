// id: spec-crud-005
// pb_ref: OnRecordDeleteRequest — apis/record_crud.go:624 (PocketBase v0.42.3)
// design intent: `OnRecordDeleteRequest` wraps the delete handler after the
// collection/auth resolution: a handler may reject the request or take it over
// before the default loads the row and runs the delete rule.
//
// Ferrobase matches the chain and the veto envelope. Payload difference: the
// delete request event carries the target id only (the row is loaded by the
// default), so "the record is loaded/enriched in the hook" is not true here;
// the id is still non-nil and names the path record.
//
// 场景摘要：绑 OnRecordDeleteRequest 返回 Err；DELETE 断言 400 且记录仍在；放开
// 后 DELETE 断言 204；断言 hook 里 event.record 非 nil 且 id 是路径参数。

use std::sync::atomic::{AtomicBool, Ordering};

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Vetoes the delete until the gate is released.
///
/// Stateful (it owns the observation log and the allow flag), so it is bound
/// through the generated `*_with_instance` function instead of a `default`
/// install.
struct DeleteVetoHook {
    log: Log<String>,
    /// Whether the request may reach the default delete.
    allow: Arc<AtomicBool>,
}

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordDeleteRequest,
    tags = ["posts"]
)]
impl Hook<RecordRequestEvent> for DeleteVetoHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        let id = ctx
            .event()
            .record
            .as_ref()
            .map(|record| record.id().to_owned())
            .unwrap_or_default();
        push(&self.log, format!("delete-request:id={id}"));
        if !self.allow.load(Ordering::SeqCst) {
            return Err(Error::Hook("vetoed".to_owned()));
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_crud_005_delete_request_can_veto_before_the_row_load() {
    let allow = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&allow);
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        delete_veto_hook_with_instance_record_delete_request(
            app.hooks_mut(),
            DeleteVetoHook { log, allow: flag },
        );
    })
    .await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    let id = seed_record(&app, "posts", json!({"title": "kept"})).await;
    let path = format!("/api/collections/posts/records/{id}");

    let reply = delete_as(&app, &path, None).await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "vetoed delete response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Something went wrong while processing your request."),
        "a delete request-hook abort renders the generic request 400"
    );
    let reply = get_as(&app, &path, None).await;
    assert_eq!(reply.status, 200, "the vetoed delete kept the record");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        1,
        "the vetoed delete removed nothing"
    );

    // Release the gate: the default delete runs and answers 204.
    allow.store(true, Ordering::SeqCst);
    let reply = delete_as(&app, &path, None).await;
    assert_eq!(reply.status, 204, "allowed delete: {}", reply.text());
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        0,
        "the released delete removed the row"
    );
    assert_eq!(
        take(&seen),
        vec![
            format!("delete-request:id={id}"),
            format!("delete-request:id={id}"),
        ],
        "the request hook saw the non-nil target id on both requests"
    );
}
