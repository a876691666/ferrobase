// id: spec-query-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L208
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:192-218 (`recordView`: the `ViewRule` is AND-ed
//         into the point-read query and `OnRecordViewQuery` is triggered on
//         that live query inside `ruleFunc`, just before `FindRecordById`).
//
// design intent (from the PocketBase source): the single-record view hook runs
// after the view rule was compiled into the query and before the point read, so
// a handler can narrow an already rule-scoped read. The rule is part of the
// query: a record the rule hides is indistinguishable from a missing one (404),
// and the hook observes the rule-scoped statement rather than an unscoped row.
//
// Ferrobase mapping: `event.query()` is the real point-read `SelectQuery`
// (id predicate + rule + `LIMIT 1`), `event.query_mut()` edits it and
// `event.next()` runs the read. A query that matches no row follows the normal
// 404 path. A handler that returns without `next()` skips the read entirely
// (PocketBase's un-written `200 OK`).
//
// Documented stage note: the manifest summary expects the hook to fire zero
// times for a rule-blocked id. The Go source above shows the opposite — the
// trigger sits inside `ruleFunc`, i.e. before the read, so it fires for a
// blocked id too and the response is still the 404 that `recordFetchError`
// produces. Ferrobase matches that stage and this scenario asserts it.
//
// The narrowing is PocketBase's `e.AndWhere(expr)`: `event.and_where(RawExpr)`
// AND-s the condition into the point read the endpoint executes, so a handler
// that appends a false predicate makes the already rule-scoped read match no
// row and the operation follows its normal 404 path.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferrobase_core::Error;
use ferrobase_core::events::RecordQueryEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_dbx::RawExpr;
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, get};

use super::{create_collection, seed};

/// Narrows the rule-scoped point read, optionally to nothing.
///
/// Stateful: the counters and the observation log are the handler's fields.
struct ViewQueryNarrowHook {
    calls: Arc<AtomicUsize>,
    blocked: Arc<AtomicBool>,
    observed: Arc<std::sync::Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-query-002",
    RecordViewQuery,
    tags = ["docs"],
    priority = 0
)]
impl Hook<RecordQueryEvent> for ViewQueryNarrowHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordQueryEvent>) -> Result<(), Error> {
        {
            let event = ctx.event_mut();
            self.calls.fetch_add(1, Ordering::SeqCst);
            // The query the endpoint built: the id predicate, the compiled view
            // rule and `LIMIT 1`. Reading it through `to_sql()` proves the rule
            // is part of the statement the hook can see.
            let sql = event
                .query()
                .and_then(|query| query.to_sql().ok())
                .map(|rendered| rendered.sql)
                .unwrap_or_default();
            let block = self.blocked.load(Ordering::SeqCst);
            let limit = event.query().and_then(|query| query.limit_value());
            self.observed.lock().expect("view query log").push(format!(
                "len={} limit={limit:?} block={block} rule={}",
                sql.len(),
                sql.contains("published")
            ));
            if block {
                // PocketBase's `e.AndWhere(...)` with a constant-false
                // predicate: the already rule-scoped read matches no row, so
                // the endpoint answers its normal 404.
                event.and_where(RawExpr::new("1 = 0", Vec::new()));
            }
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_query_002_view_query_hook_narrows_the_point_read() {
    let calls = Arc::new(AtomicUsize::new(0));
    let blocked = Arc::new(AtomicBool::new(false));
    let observed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let hook_calls = Arc::clone(&calls);
    let hook_blocked = Arc::clone(&blocked);
    let hook_observed = Arc::clone(&observed);
    let app = boot_with_app(move |app| {
        view_query_narrow_hook_with_instance_record_view_query(
            app.hooks_mut(),
            ViewQueryNarrowHook {
                calls: hook_calls,
                blocked: hook_blocked,
                observed: hook_observed,
            },
        );
    })
    .await;

    create_collection(
        &app,
        "docs",
        vec![Field::text("title"), Field::bool("published")],
        |collection| collection.view_rule = Some("published = true".to_owned()),
    )
    .await;
    let draft = seed(&app, "docs", json!({"title": "draft", "published": false})).await;
    let live = seed(&app, "docs", json!({"title": "live", "published": true})).await;

    // Visible record: the hook runs once on a rule-scoped query and the default
    // read answers 200.
    let reply = get(&app, &format!("/api/collections/docs/records/{live}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "published view: {}",
        reply.text()
    );
    assert_eq!(reply.json()["title"], json!("live"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let first = observed.lock().expect("view query log")[0].clone();
    assert!(
        first.ends_with("rule=true"),
        "the view rule must already be part of the hook's query: {first}"
    );
    assert!(
        first.contains("limit=Some(1)"),
        "the built point read must be a LIMIT 1 statement: {first}"
    );

    // Rule-blocked record: still a 404, and the hook observed the rule-scoped
    // statement once (PocketBase's `ruleFunc` stage).
    let reply = get(&app, &format!("/api/collections/docs/records/{draft}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "an unpublished record looks missing: {}",
        reply.text()
    );
    assert_eq!(reply.json()["status"], json!(404));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the query hook fires before the read, so a blocked id still reaches it"
    );

    // Hook-narrowed read: the same published record now answers 404 while it
    // is still in the table.
    blocked.store(true, Ordering::SeqCst);
    let reply = get(&app, &format!("/api/collections/docs/records/{live}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "a hook-narrowed point read must follow the 404 path: {}",
        reply.text()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    // "Unbind" equivalent: with the gate off the hook leaves the query alone
    // and the same record is visible again, so the 404 above came from the
    // hook's narrowing rather than a missing row.
    blocked.store(false, Ordering::SeqCst);
    let reply = get(&app, &format!("/api/collections/docs/records/{live}")).await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["title"], json!("live"));
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}
