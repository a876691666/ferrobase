// id: spec-query-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L480
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:452-490 (`recordUpdate`: the `UpdateRule` is
//         AND-ed into the row lookup and `OnRecordUpdateQuery` is triggered on
//         that query before `FindRecordById`).
//
// design intent (from the PocketBase source): the update hook runs on the
// target-record lookup, after the update rule was compiled in and before the
// row is loaded or the patch applied. A handler can therefore put a target out
// of reach; the update then follows the normal "record not found" branch and
// nothing is written.
//
// Ferrobase mapping: `on_record_update_query` fires inside the shared update
// pipeline (`crates/ferrobase-api/src/records.rs`), i.e. for the HTTP `PATCH`
// *and* `RecordService::save`. The handler receives the real point-read query
// (`event.query_mut()`); a query that matches no row answers the normal 404 and
// leaves the table untouched. The event carries the request snapshot, so a
// per-target gate can read the addressed id.
//
// The gate is PocketBase's `e.AndWhere(expr)`: `event.and_where(RawExpr)` AND-s
// `status != 'locked'` into the target lookup, so the `locked` row is out of
// reach exactly like the Go handler's field predicate — the pipeline answers the
// normal `sql.ErrNoRows` 404 and writes nothing.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordQueryEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_dbx::RawExpr;
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, get};

use super::{create_collection, patch, seed};

/// Keeps `locked` rows out of the update target lookup.
///
/// Stateful: the call counter and the observed-id log are the handler's fields.
struct UpdateQueryGateHook {
    calls: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-query-003",
    RecordUpdateQuery,
    tags = ["tasks"],
    priority = 0
)]
impl Hook<RecordQueryEvent> for UpdateQueryGateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordQueryEvent>) -> Result<(), Error> {
        {
            let event = ctx.event_mut();
            self.calls.fetch_add(1, Ordering::SeqCst);
            // The request snapshot names the target id the pipeline is about to
            // look up (no row is loaded at this stage).
            let id = event
                .request()
                .and_then(|request| request.path().rsplit('/').next())
                .unwrap_or_default()
                .to_owned();
            self.seen.lock().expect("update query log").push(id);
            // PocketBase's `e.AndWhere(expr)`: a `locked` target is not part of
            // the addressable set, so the point read finds no row and the
            // pipeline answers its normal 404 before any write.
            event.and_where(RawExpr::new("status != ?", vec![json!("locked")]));
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_query_003_update_query_hook_can_hide_the_target_row() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hook_calls = Arc::clone(&calls);
    let hook_seen = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        update_query_gate_hook_with_instance_record_update_query(
            app.hooks_mut(),
            UpdateQueryGateHook {
                calls: hook_calls,
                seen: hook_seen,
            },
        );
    })
    .await;

    create_collection(
        &app,
        "tasks",
        vec![Field::text("title"), Field::text("status")],
        |_| {},
    )
    .await;
    let locked = seed(
        &app,
        "tasks",
        json!({"title": "locked", "status": "locked"}),
    )
    .await;
    let open = seed(&app, "tasks", json!({"title": "open", "status": "open"})).await;

    // Locked target: the hook condition excludes it from the lookup.
    let reply = patch(
        &app,
        &format!("/api/collections/tasks/records/{locked}"),
        json!({"status": "done"}),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "a hook-blocked update target must answer 404: {}",
        reply.text()
    );
    assert_eq!(reply.json()["status"], json!(404));

    // Nothing was written: the row still carries its old state.
    let reply = get(&app, &format!("/api/collections/tasks/records/{locked}")).await;
    assert_eq!(reply.status, http::StatusCode::OK);
    assert_eq!(
        reply.json()["status"],
        json!("locked"),
        "the blocked update must not persist a patch"
    );

    // Open target: the same condition matches, the read runs, the patch applies.
    let reply = patch(
        &app,
        &format!("/api/collections/tasks/records/{open}"),
        json!({"status": "done"}),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "an ungated update must succeed: {}",
        reply.text()
    );
    assert_eq!(reply.json()["status"], json!("done"));
    let reply = get(&app, &format!("/api/collections/tasks/records/{open}")).await;
    assert_eq!(reply.status, http::StatusCode::OK);
    assert_eq!(reply.json()["status"], json!("done"));

    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "one query hook per update request"
    );
    let lines = seen.lock().expect("update query log").clone();
    assert_eq!(
        lines,
        [locked, open],
        "the hook must observe the addressed target before the read"
    );
}
