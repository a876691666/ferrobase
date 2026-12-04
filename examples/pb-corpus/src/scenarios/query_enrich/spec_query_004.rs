// id: spec-query-004
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L604
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:576-620 (`recordDelete`: the `DeleteRule` is
//         AND-ed into the row lookup and `OnRecordDeleteQuery` is triggered on
//         that query before `FindRecordById`).
//
// design intent (from the PocketBase source): the delete hook runs on the
// target-record lookup, after the delete rule is compiled in and before the row
// is loaded or removed. A handler can put a target out of reach; the delete
// then follows the normal "record not found" branch and the row survives.
//
// Ferrobase mapping: `on_record_delete_query` fires inside the shared delete
// pipeline (HTTP `DELETE` and `RecordService::delete`). The handler receives the
// real point-read query and `event.request()`, and a query that matches no row
// answers the normal 404 with the row untouched; a successful delete answers
// `204 No Content` with an empty body.
//
// The gate is PocketBase's `e.AndWhere(expr)`: `event.and_where(RawExpr)` AND-s
// `owner != 'system'` into the target lookup, so the system-owned row is out of
// reach — the pipeline answers the normal 404, the row survives, and an allowed
// row still deletes with the empty 204.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_core::Error;
use ferrobase_core::events::RecordQueryEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_dbx::RawExpr;
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, get};

use super::{create_collection, delete, seed};

/// Keeps `system`-owned rows out of the delete target lookup.
///
/// Stateful: the call counter is the handler's own field.
struct DeleteQueryGateHook {
    calls: Arc<AtomicUsize>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-query-004",
    RecordDeleteQuery,
    tags = ["drafts"],
    priority = 0
)]
impl Hook<RecordQueryEvent> for DeleteQueryGateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordQueryEvent>) -> Result<(), Error> {
        {
            let event = ctx.event_mut();
            self.calls.fetch_add(1, Ordering::SeqCst);
            // PocketBase's `e.AndWhere(expr)`: the `system`-owned row is not
            // part of the addressable set, so the point read finds no row and
            // the DELETE never runs.
            event.and_where(RawExpr::new("owner != ?", vec![json!("system")]));
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_query_004_delete_query_hook_can_hide_the_target_row() {
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_calls = Arc::clone(&calls);
    let app = boot_with_app(move |app| {
        delete_query_gate_hook_with_instance_record_delete_query(
            app.hooks_mut(),
            DeleteQueryGateHook { calls: hook_calls },
        );
    })
    .await;

    create_collection(
        &app,
        "drafts",
        vec![Field::text("title"), Field::text("owner")],
        |_| {},
    )
    .await;
    let system = seed(
        &app,
        "drafts",
        json!({"title": "system", "owner": "system"}),
    )
    .await;
    let normal = seed(&app, "drafts", json!({"title": "normal", "owner": "amy"})).await;

    // System-owned target: excluded by the hook condition, 404, row survives.
    let reply = delete(
        &app,
        &format!("/api/collections/drafts/records/{system}"),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "a hook-blocked delete target must answer 404: {}",
        reply.text()
    );
    assert_eq!(reply.json()["status"], json!(404));
    assert!(
        reply.body.is_empty() || reply.json()["id"].is_null(),
        "the 404 envelope must not leak the row"
    );
    let reply = get(&app, &format!("/api/collections/drafts/records/{system}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "the blocked row must still exist: {}",
        reply.text()
    );

    // Allowed target: the read runs and the delete answers the empty 204.
    let reply = delete(
        &app,
        &format!("/api/collections/drafts/records/{normal}"),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "an allowed delete must answer 204: {}",
        reply.text()
    );
    assert!(reply.body.is_empty(), "204 must have an empty body");
    let reply = get(&app, &format!("/api/collections/drafts/records/{normal}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "the deleted row must be gone: {}",
        reply.text()
    );

    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "one query hook per delete request"
    );
}
