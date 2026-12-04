// id: spec-platform-filter-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/search/sort.go#L53
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/search/sort.go:40-80 (`SortField.BuildExpr`: a `-` prefix is
//         descending, `@random`/`@rowid` are the special keys), and
//         apis/record_crud.go:95 (`checkForSuperuserOnlyRuleFields`).
//
// design intent (from the PocketBase source): `?sort=-n,title` is a
// comma-separated list where `-` selects descending; `@random` randomizes the
// page; identifiers are resolved against the same field set as filters, and the
// request macros (`@request.*`, `@collection.*`) are superuser-only in the
// client sort too.
//
// Ferrobase mapping: `client_sort` in `crates/ferrobase-api/src/records.rs`
// splits the expression, maps `-`/`+`, resolves each key through the same
// filter resolver (`@random` becomes `RANDOM()`), and the superuser-only macro
// gate runs before it. The scenario asserts the two-key descending order, the
// randomized page, and the guest `403` for a macro sort.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, get};

use super::{api_error, seed};

#[tokio::test]
async fn spec_query_018_sort_grammar_direction_and_random() {
    let app = crate::boot().await;
    create_base(&app, "rows", vec![Field::text("title"), Field::number("n")]).await;
    for (title, n) in [("charlie", 3), ("alpha", 1), ("bravo", 2)] {
        seed(&app, "rows", json!({"title": title, "n": n})).await;
    }

    // `-n` then `title`: descending by the number, ties broken by title.
    let reply = get(&app, "/api/collections/rows/records?sort=-n,title").await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "sorted list: {}",
        reply.text()
    );
    let body = reply.json();
    let titles: Vec<_> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].clone())
        .collect();
    assert_eq!(
        titles,
        [json!("charlie"), json!("bravo"), json!("alpha")],
        "`-n` must sort descending: {body}"
    );

    // A plain (ascending) key is the same list reversed.
    let reply = get(&app, "/api/collections/rows/records?sort=title").await;
    assert_eq!(reply.status, http::StatusCode::OK);
    let titles: Vec<_> = reply.json()["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].clone())
        .collect();
    assert_eq!(titles, [json!("alpha"), json!("bravo"), json!("charlie")]);

    // `@random` keeps every row and answers 200; the order is not asserted.
    let reply = get(&app, "/api/collections/rows/records?sort=@random").await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "@random: {}",
        reply.text()
    );
    let body = reply.json();
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 3);
    let mut ids: Vec<_> = items.iter().map(|item| item["id"].clone()).collect();
    ids.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    ids.dedup();
    assert_eq!(ids.len(), 3, "@random must return every row exactly once");
    assert_eq!(body["totalItems"], json!(3));

    // The request macros are superuser-only in the client sort as well.
    let reply = get(
        &app,
        "/api/collections/rows/records?sort=@request.auth.email",
    )
    .await;
    let message = api_error(&reply, http::StatusCode::FORBIDDEN);
    assert_eq!(message, "Only superusers can filter by @request.");
    // The gate only targets the macros: a normal multi-key sort still works for
    // a guest.
    let reply = get(&app, "/api/collections/rows/records?sort=title,-n").await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let titles: Vec<_> = reply.json()["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].clone())
        .collect();
    assert_eq!(titles, [json!("alpha"), json!("bravo"), json!("charlie")]);
}
