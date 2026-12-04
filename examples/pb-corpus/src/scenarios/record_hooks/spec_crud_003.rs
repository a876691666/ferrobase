// id: spec-crud-003
// pb_ref: OnRecordCreateRequest — apis/record_crud.go:374 (PocketBase v0.42.3)
// design intent: `OnRecordCreateRequest` wraps the whole create handler
// (`Trigger(event, default)`): a handler runs after the collection/auth are
// resolved and before the default parses the body, so it may write server-side
// fields onto the record (`form.SetRecord(e.Record)`) before `e.Next()`, or
// answer the request itself (`e.JSON(...)` + `return nil`) and skip the write.
//
// Ferrobase matches both halves: the request slot is a chain, a mutation of
// `event.record` before `next()` is merged into the submitted values, and a
// stored response + no `next()` short-circuits the default pipeline (zero rows).
//
// 场景摘要：绑 OnRecordCreateRequest 往 event.record 塞 owner=当前 auth；POST
// 断言 200 且响应/库中该字段存在；再在 hook 里直接写 201 响应并 return，断言
// 默认创建未发生（库中仍只有 1 行）。

use std::sync::atomic::{AtomicBool, Ordering};

use ferrobase_api::HookResponseExt;
use http::StatusCode;

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// The id the short-circuiting handler returns; it must never reach the table.
const SYNTHETIC_ID: &str = "synthetic000001";

/// Injects the server-owned `owner` field, or answers the request itself.
///
/// Stateful (it owns the observation log and the takeover flag), so it is bound
/// through the generated `*_with_instance` function instead of a `default`
/// install.
struct CreateRequestHook {
    log: Log<String>,
    /// Whether the handler answers the request itself.
    short_circuit: Arc<AtomicBool>,
}

#[ferrobase_hook_derive::hook(
    module = "members",
    RecordCreateRequest,
    tags = ["members"]
)]
impl Hook<RecordRequestEvent> for CreateRequestHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        let actor = ctx
            .event()
            .actor
            .as_ref()
            .map(|actor| actor.id.clone())
            .unwrap_or_default();
        if self.short_circuit.load(Ordering::SeqCst) {
            // `e.JSON(201, ...)` + `return nil`: the handler answers
            // itself and the default create never runs.
            ctx.event_mut()
                .set_json(
                    StatusCode::CREATED,
                    json!({
                        "id": SYNTHETIC_ID,
                        "collectionName": "members",
                        "title": "taken-over",
                    }),
                )
                .expect("serialize the takeover response");
            return Ok(());
        }
        // `form.SetRecord(e.Record)`: the server-owned field is part of
        // the values the default validates and writes.
        if let Some(record) = ctx.event_mut().record.as_mut() {
            record.set("owner", actor.clone());
        }
        push(&self.log, format!("create-request:owner={actor}"));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_crud_003_create_request_injects_a_field_or_takes_over_the_write() {
    let short_circuit = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&short_circuit);
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        create_request_hook_with_instance_record_create_request(
            app.hooks_mut(),
            CreateRequestHook {
                log,
                short_circuit: flag,
            },
        );
    })
    .await;
    create_auth_collection(
        &app,
        "members",
        vec![Field::text("owner"), Field::text("title")],
    )
    .await;
    let member_id = "membercrud003xy";
    seed_auth_user(&app, "members", member_id, "crud003@corpus.local").await;
    let token = login(&app, "members", "crud003@corpus.local").await;

    let reply = send(
        &app,
        Method::POST,
        "/api/collections/members/records",
        Some(json!({
            "email": "crud003-created@corpus.local",
            "password": "corpus-pass-1",
            "passwordConfirm": "corpus-pass-1",
            "title": "hello",
        })),
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    assert_eq!(
        created["owner"],
        json!(member_id),
        "the handler-injected owner is part of the created record"
    );
    let id = created["id"].as_str().expect("created record id");
    assert_eq!(
        db_first_string(
            &app,
            &format!("SELECT `owner` FROM `members` WHERE `id` = '{id}'")
        )
        .await,
        Some(member_id.to_owned()),
        "the handler-injected field reached SQLite"
    );

    // The takeover branch: a stored 201 response and no `next()` means the
    // default pipeline (parse, validate, insert) never runs.
    short_circuit.store(true, Ordering::SeqCst);
    let reply = send(
        &app,
        Method::POST,
        "/api/collections/members/records",
        Some(json!({
            "email": "crud003-second@corpus.local",
            "password": "corpus-pass-1",
            "passwordConfirm": "corpus-pass-1",
            "title": "second",
        })),
        Some(&token),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::CREATED,
        "takeover response: {}",
        reply.text()
    );
    assert_eq!(reply.json()["id"], json!(SYNTHETIC_ID));
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `members`").await,
        2,
        "the table holds the seeded auth row plus the one real create"
    );
    assert_eq!(
        db_count(
            &app,
            "SELECT COUNT(*) FROM `members` WHERE `title` = 'second'"
        )
        .await,
        0,
        "the takeover create wrote no row"
    );
    assert_eq!(
        take(&seen),
        vec![format!("create-request:owner={member_id}")],
        "only the passing request reached the chain/default"
    );
}
