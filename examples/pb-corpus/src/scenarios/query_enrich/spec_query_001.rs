// id: spec-query-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L95
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:95 (`OnRecordsListQuery` fires after
//         `searchProvider.Parse`, before `searchProvider.Exec`), plus
//         `core/records_list_query_event.go` (`AndWhere`/`OrWhere`/`SetPerPage`).
//
// design intent (from the PocketBase source): the list hook runs on the real
// `SelectQuery` after the list rule is baked in and after the client
// filter/sort/page parameters were parsed, and before either statement runs.
// An extension can therefore append a constraint and change the page window
// without ever touching the query builder, and `totalItems` still reflects the
// filtered set rather than the whole table.
//
// Ferrobase mapping: the hook receives the page/count handle
// (`event.query()`, `event.query_mut()`), the owned field resolver and the raw
// provider view (`event.page()`/`per_page()`/`skip_total()`). It is a chain:
// the page+count read is the terminal element, so the handler must call
// `event.next()`. `event.and_where(RawExpr::new(..))` is PocketBase's
// `e.AndWhere(expr)`: the condition is AND-ed into the query the endpoint
// executes, so both the returned page and its `totalItems` follow it.
// `e.SetPerPage(1)` is `event.set_per_page(1)`, and the handler-set ordering is
// `event.set_sort("-title")` (the rebuild path, PocketBase's
// `e.Query.OrderBy`).

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordsListQueryEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_dbx::RawExpr;
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, get};

use super::{create_collection, seed};

/// Appends a condition, replaces the page window and reorders the list query.
///
/// Stateful: the observation log is the handler's own field.
struct ListQueryRecipeHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-query-001",
    RecordsListQuery,
    tags = ["articles"],
    priority = 0
)]
impl Hook<RecordsListQueryEvent> for ListQueryRecipeHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordsListQueryEvent>) -> Result<(), Error> {
        {
            let event = ctx.event_mut();
            // The provider view the endpoint parsed from `?page=`/`?perPage=`
            // and the real statement the endpoint built (the page window is
            // `LIMIT perPage`; the client filter is already part of it).
            let page = event.page();
            let per_page = event.per_page();
            let limit = event.query().and_then(|query| query.limit_value());
            let skip_total = event.skip_total();
            self.log
                .lock()
                .expect("list query observation log")
                .push(format!("{page}:{per_page}:{limit:?}:{skip_total}"));

            // PocketBase's `e.AndWhere(expr)`: drop the empty-title row. The
            // condition is AND-ed into the same query the page *and* the count
            // are rendered from.
            event.and_where(RawExpr::new("title != ?", vec![json!("")]));
            // PocketBase's `e.SetPerPage(1)`: replace the request's window.
            event.set_per_page(1);
            // PocketBase's `e.Query.OrderBy("-title")`: the handler decides the
            // ordering (the rebuild path re-renders the statement with the hook
            // condition included).
            event.set_sort("-title");
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_query_001_list_query_hook_appends_a_condition_and_page() {
    // One observation per list request: `page:perPage:limit:skipTotal`.
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        list_query_recipe_hook_with_instance_records_list_query(
            app.hooks_mut(),
            ListQueryRecipeHook { log },
        );
    })
    .await;

    create_collection(&app, "articles", vec![Field::text("title")], |_| {}).await;
    for title in ["alpha", "beta", ""] {
        seed(&app, "articles", json!({"title": title})).await;
    }

    let reply = get(
        &app,
        "/api/collections/articles/records?sort=title&perPage=3",
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "filtered list: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(
        body["totalItems"],
        json!(2),
        "the hook's AndWhere must narrow the count, not the 3-row table: {body}"
    );
    assert_eq!(
        body["perPage"],
        json!(1),
        "the hook's SetPerPage(1) must reach the response: {body}"
    );
    assert_eq!(body["page"], json!(1));
    assert_eq!(body["totalPages"], json!(2));
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(1),
        "one row per page after the hook: {body}"
    );
    assert_eq!(
        body["items"][0]["title"],
        json!("beta"),
        "the hook's `-title` ordering must decide the page row: {body}"
    );
    assert_eq!(
        seen.lock().expect("list query observation log").as_slice(),
        ["1:3:Some(3):false"],
        "the hook must observe the request's parsed provider view and built LIMIT"
    );

    // The table really has three rows: the missing one was excluded by the
    // hook condition, not by a missing insert.
    let total: i64 = app
        .app()
        .db()
        .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM articles", [], |row| row.get(0)))
        .await
        .expect("count every article row");
    assert_eq!(
        total, 3,
        "the condition narrowed the response, not the table"
    );
}
