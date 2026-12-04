// id: spec-crud-001
// pb_ref: OnRecordsListRequest — apis/record_crud.go:111 (PocketBase v0.42.3)
// design intent: PocketBase fires `OnRecordsListRequest` after the page was
// fetched and before the response is written, so a handler can reshape the
// `records`/`Result` it was handed (truncate the page, rewrite the pagination
// fields) or answer the request itself.
//
// Deviation (documented in `ferrobase-api::record_hooks`): Ferrobase's list
// **request** hook fires at request start — the envelope notes it is the
// observe-only sibling of the query hook, before the query parameters are
// parsed and before any row is loaded — so the event has no `records`/`result`
// to truncate. The equivalent of PocketBase's "the page is already fetched"
// layer is the response slot (`e.Written()`): the handler answers with a
// synthetic one-item page, which is what the assertions below pin. Truncating
// the real SQL page is the job of `on_records_list_query` (see
// `spec-query-001`).
//
// 场景摘要：绑 OnRecordsListRequest；GET 列表断言 200、items 长度为 1（而不是表
// 里的 3 行），hook 里确认 collection 已解析且尚无 record。

use ferrobase_api::HookResponseExt;
use http::StatusCode;

use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// The id the synthetic page answers with.
const SYNTHETIC_LIST_ID: &str = "syntheticlist01";

/// Answers the list request with a synthetic one-item page.
///
/// `RecordsListRequest` carries a `RecordRequestEvent` (the list request is the
/// record-request event, not a separate `RecordsList*` type).
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct SyntheticListHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "articles",
    RecordsListRequest,
    tags = ["articles"]
)]
impl Hook<RecordRequestEvent> for SyntheticListHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        let id = SYNTHETIC_LIST_ID;
        let (collection, no_record) = {
            let event = ctx.event();
            (event.collection.name.clone(), event.record.is_none())
        };
        // Ferrobase fires this hook before the query, so the page is
        // not on the event (see the header). Answering with the response
        // slot is the documented equivalent of PocketBase's already
        // fetched `Result`.
        ctx.event_mut()
            .set_json(
                StatusCode::OK,
                json!({
                    "page": 1,
                    "perPage": 1,
                    "totalItems": 1,
                    "totalPages": 1,
                    "items": [{
                        "id": id,
                        "collectionName": "articles",
                        "title": "synthetic",
                    }],
                }),
            )
            .expect("serialize the synthetic list response");
        push(
            &self.log,
            format!("list-request:collection={collection}:record_none={no_record}"),
        );
        // The handler answers the request itself, so it never drives the
        // default query — the same "return without `e.Next()`" shape as Go.
        Ok(())
    }
}

#[tokio::test]
async fn spec_crud_001_list_request_can_rewrite_the_page_it_is_handed() {
    let id = SYNTHETIC_LIST_ID;
    let seen: Log<String> = Arc::default();
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        synthetic_list_hook_with_instance_records_list_request(
            app.hooks_mut(),
            SyntheticListHook { log },
        );
    })
    .await;
    create_base(&app, "articles", vec![Field::text("title")]).await;
    for title in ["one", "two", "three"] {
        seed_record(&app, "articles", json!({ "title": title })).await;
    }

    let reply = get(&app, "/api/collections/articles/records").await;
    assert_eq!(reply.status, 200, "list response: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["totalItems"],
        json!(1),
        "the handler's page replaces the default one: {body}"
    );
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(1),
        "the items array comes from the handler, not from the 3-row table: {body}"
    );
    assert_eq!(body["items"][0]["id"], json!(id));
    assert_eq!(body["items"][0]["title"], json!("synthetic"));

    // The table still has three rows: the handler replaced the response, not
    // the data.
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `articles`").await,
        3,
        "the list request hook never touched the table"
    );
    assert_eq!(
        take(&seen),
        vec!["list-request:collection=articles:record_none=true".to_owned()],
        "the hook saw the resolved collection and no record"
    );
}
