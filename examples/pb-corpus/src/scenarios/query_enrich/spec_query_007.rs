// id: spec-platform-records-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L36
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:36-140 (`recordsList`: `requireRule` gate, then
//         `search.Provider` builds `{page,perPage,totalItems,totalPages,items}`),
//         `crates/ferrobase-api/src/records.rs` (`list`).
//
// design intent (from the PocketBase source): the list endpoint always answers
// the five-key envelope; `page`/`perPage` are the normalized provider values,
// `totalItems`/`totalPages` come from the same rule-scoped query, and a `nil`
// list rule is not "allow nobody" but "superusers only" (`403`), while the
// empty-string rule is public. The rule is compiled into the SQL `WHERE`, so a
// smaller `perPage` never changes the total.
//
// Ferrobase mapping: `create_collection` keeps the rule slots explicit (the
// shared `create_base` helper makes every rule public); a `None` slot is
// PocketBase's `nil` rule and answers `Only superusers can perform this
// action.` to a guest. The superuser bypass is the `_superusers` auth context.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, get};

use super::{api_error, create_collection, get_authorized, seed, seed_superuser, superuser_token};

#[tokio::test]
async fn spec_query_007_list_envelope_and_nil_list_rule() {
    let app = crate::boot().await;
    create_collection(&app, "items", vec![Field::text("title")], |_| {}).await;
    for title in ["alpha", "beta", "gamma"] {
        seed(&app, "items", json!({"title": title})).await;
    }

    // Empty-string list rule: everyone may list, and the paging envelope is
    // derived from the rule-scoped count.
    let reply = get(
        &app,
        "/api/collections/items/records?sort=title&page=2&perPage=1",
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "public list: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["page"], json!(2));
    assert_eq!(body["perPage"], json!(1));
    assert_eq!(
        body["totalItems"],
        json!(3),
        "the total counts every rule-visible row, not the page: {body}"
    );
    assert_eq!(body["totalPages"], json!(3));
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["title"], json!("beta"));

    // `nil` list rule: the endpoint still exists, but a guest is refused with
    // PocketBase's superuser-only envelope.
    create_collection(&app, "private", vec![Field::text("title")], |collection| {
        collection.list_rule = None;
    })
    .await;
    seed(&app, "private", json!({"title": "hidden"})).await;
    let reply = get(&app, "/api/collections/private/records").await;
    let message = api_error(&reply, http::StatusCode::FORBIDDEN);
    assert_eq!(message, "Only superusers can perform this action.");

    // A superuser bypasses the nil rule and sees the row.
    seed_superuser(&app, "root@corpus.local").await;
    let token = superuser_token(&app, "root@corpus.local").await;
    let reply = get_authorized(&app, "/api/collections/private/records", &token).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "superuser list: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["totalItems"], json!(1));
    assert_eq!(body["items"][0]["title"], json!("hidden"));

    // The shared public helper keeps the all-public shape the other groups use.
    create_base(&app, "open", vec![Field::text("title")]).await;
    let reply = get(&app, "/api/collections/open/records").await;
    assert_eq!(reply.status, http::StatusCode::OK);
    assert_eq!(reply.json()["totalItems"], json!(0));
}
