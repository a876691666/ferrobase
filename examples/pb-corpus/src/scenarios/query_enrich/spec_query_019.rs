// id: spec-platform-search-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/search/provider.go#L200
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/search/provider.go:200-360 (`Provider.ParseAndExec`: filter,
//         sort and page are applied to one base query, counts use the
//         `CountCol` column, `perPage` defaults to 30 and clamps to
//         `MaxPerPage` = 1000, `skipTotal` skips the count statement).
//
// design intent (from the PocketBase source): the shared `search.Provider` is
// what composes a base `SELECT` with the client filter/sort/page in one place —
// records, collections and logs all route through it, which is why paging,
// counting and `skipTotal` behave identically on every list endpoint.
//
// Ferrobase mapping: there is no standalone `Provider` type; every list
// endpoint assembles the same pieces (`parse_paging` + `client_sort` +
// `compile_client_filter` + `read_list_page`). This scenario pins the composed
// observable: page 3 of a descending 30-row list with a filter is exactly the
// third ten-row window, `perPage` above `MaxPerPage` clamps to 1000, and
// `skipTotal` answers the `-1` sentinels.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, get};

use super::seed;

#[tokio::test]
async fn spec_query_019_provider_composes_filter_sort_and_paging() {
    let app = crate::boot().await;
    create_base(&app, "samples", vec![Field::text("title")]).await;
    for index in 0..30 {
        seed(&app, "samples", json!({"title": format!("row-{index:02}")})).await;
    }

    // The third ten-row page of the descending, filtered list.
    let reply = get(
        &app,
        "/api/collections/samples/records?page=3&perPage=10&filter=title~'row-'&sort=-title",
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "page 3: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["page"], json!(3));
    assert_eq!(body["perPage"], json!(10));
    assert_eq!(body["totalItems"], json!(30), "{body}");
    assert_eq!(body["totalPages"], json!(3));
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 10, "the third page holds ten rows: {body}");
    assert_eq!(
        items[0]["title"],
        json!("row-09"),
        "descending order must continue across pages: {body}"
    );
    assert_eq!(items[9]["title"], json!("row-00"));

    // `perPage` above `MaxPerPage` clamps instead of failing.
    let reply = get(&app, "/api/collections/samples/records?perPage=10000").await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["perPage"], json!(1000), "{body}");
    assert_eq!(body["totalPages"], json!(1));
    assert_eq!(body["items"].as_array().map(Vec::len), Some(30));

    // `skipTotal` skips the count statement and keeps the -1 sentinels.
    let reply = get(
        &app,
        "/api/collections/samples/records?perPage=5&skipTotal=true&sort=-title",
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["totalItems"], json!(-1), "{body}");
    assert_eq!(body["totalPages"], json!(-1));
    assert_eq!(body["items"].as_array().map(Vec::len), Some(5));
    assert_eq!(body["items"][0]["title"], json!("row-29"));

    // A page past the end is an empty page, not an error.
    let reply = get(&app, "/api/collections/samples/records?page=9&perPage=10").await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(body["totalItems"], json!(30));
    assert_eq!(body["page"], json!(9));
}
