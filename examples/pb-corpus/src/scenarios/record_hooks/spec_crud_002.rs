// id: spec-crud-002
// pb_ref: OnRecordViewRequest — apis/record_crud.go:226 (PocketBase v0.42.3)
// design intent: PocketBase fires `OnRecordViewRequest` around the single-record
// lookup: a handler can replace the fetched record (return a synthetic one) or
// write the response itself.
//
// Deviation (documented in `ferrobase-api::record_hooks`): Ferrobase's view
// **request** hook fires after collection/auth resolution and before the point
// read, so `event.record` carries only the path id — a field mutation on it is
// not what the response serializes. The two halves of the Go contract are
// pinned through their Ferrobase equivalents:
// * the response slot (`e.Written()`) serves the "replace the record" half: the
//   handler answers with a synthetic record body;
// * the plain `event.record` mutation is asserted **not** to leak into the
//   default response, which documents the pre-load timing.
//
// 场景摘要：绑 OnRecordViewRequest 记录路径 id；先断言 hook 里 event.record.id
// 等于路径参数、且对 id-only 记录的改写不进入默认响应；再断言通过响应槽可以返回
// 合成记录（替换响应）。

use std::sync::atomic::{AtomicBool, Ordering};

use ferrobase_api::HookResponseExt;
use http::StatusCode;

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Either answers the view with a synthetic record or lets the default read run.
///
/// Stateful (it owns the observation log and the override flag), so it is bound
/// through the generated `*_with_instance` function instead of a `default`
/// install.
struct SyntheticViewHook {
    log: Log<String>,
    /// Whether the handler answers the request itself.
    override_response: Arc<AtomicBool>,
}

#[ferrobase_hook_derive::hook(
    module = "articles",
    RecordViewRequest,
    tags = ["articles"]
)]
impl Hook<RecordRequestEvent> for SyntheticViewHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        // The target id is known before the row load.
        let id = ctx
            .event()
            .record
            .as_ref()
            .map(|record| record.id().to_owned())
            .unwrap_or_default();
        if self.override_response.load(Ordering::SeqCst) {
            let id_from_path = id.clone();
            ctx.event_mut()
                .set_json(
                    StatusCode::OK,
                    json!({
                        "id": id_from_path,
                        "collectionName": "articles",
                        "title": "synthetic",
                    }),
                )
                .expect("serialize the synthetic view response");
            push(&self.log, format!("view-request:id={id}:mode=override"));
            return Ok(());
        }
        // A pre-load mutation of the id-only record: no later code
        // reads this handle, so the default response ignores it.
        if let Some(record) = ctx.event_mut().record.as_mut() {
            record.set("title", "synthetic");
        }
        push(&self.log, format!("view-request:id={id}:mode=default"));
        // The list/view request hooks are observe-only, but a
        // handler must still reach `next()` so the endpoint's
        // default logic does not get skipped.
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_crud_002_view_request_answers_with_a_synthetic_record() {
    let override_response = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&override_response);
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        synthetic_view_hook_with_instance_record_view_request(
            app.hooks_mut(),
            SyntheticViewHook {
                log,
                override_response: flag,
            },
        );
    })
    .await;
    create_base(&app, "articles", vec![Field::text("title")]).await;
    let id = seed_record(&app, "articles", json!({"title": "stored"})).await;
    let path = format!("/api/collections/articles/records/{id}");

    // Default path: the event record is id-only, so the mutation does not
    // rewrite the response the stored row produces.
    let reply = get(&app, &path).await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(
        reply.json()["id"],
        json!(id),
        "the hook observed the path id"
    );
    assert_eq!(
        reply.json()["title"],
        json!("stored"),
        "the pre-load event-record mutation must not rewrite a fetched row"
    );

    // Response-slot path: the handler returns a synthetic record body.
    override_response.store(true, Ordering::SeqCst);
    let reply = get(&app, &path).await;
    assert_eq!(
        reply.status,
        200,
        "synthetic view response: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["id"], json!(id), "the synthetic body names the record");
    assert_eq!(body["title"], json!("synthetic"));
    assert_eq!(
        take(&seen),
        vec![
            format!("view-request:id={id}:mode=default"),
            format!("view-request:id={id}:mode=override"),
        ],
        "the hook saw the path id on both requests"
    );
}
