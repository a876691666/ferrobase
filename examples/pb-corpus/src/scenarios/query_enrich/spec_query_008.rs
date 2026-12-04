// id: spec-platform-records-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L95
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:88-100 (`searchProvider.Parse` +
//         `OnRecordsListQuery`), tools/search/provider.go (`Parse`:
//         `strconv.Atoi` for page/perPage, `ParseBool` for skipTotal).
//
// design intent (from the PocketBase source): `search.Provider.Parse` reads
// `page`/`perPage`/`skipTotal`/`sort`/`filter`; a malformed number aborts the
// whole list with the generic `400` (never a silent fallback), `skipTotal`
// answers the `-1` sentinel instead of counting, and client sort supports
// `-field` (descending). `perPage=0` means "not specified" and falls back to
// the default 30; the cap is `MaxPerPage` (1000 in v0.42.3).
//
// Ferrobase mapping: the same provider parse lives in
// `crates/ferrobase-api/src/records.rs` (`parse_paging`, `go_parse_bool`,
// `provider_page`/`provider_per_page`, `client_sort`). This scenario pins the
// observable outcomes: filtered+sorted+skipTotal page, the `400` for
// `?page=x`, and the `perPage=0` default.
//
// Note: the manifest summary says `perPage=0` clamps to 500; that was the
// v0.22 default. Both PocketBase v0.42.3 (`tools/search/provider.go:304`) and
// Ferrobase answer the default 30 here, and cap at 1000.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, get};

use super::{api_error, seed};

#[tokio::test]
async fn spec_query_008_filter_sort_and_paging_parameters() {
    let app = crate::boot().await;
    create_base(
        &app,
        "things",
        vec![Field::text("title"), Field::number("n")],
    )
    .await;
    for (title, n) in [("alpha", 1), ("beta", 2), ("zzz", 3)] {
        seed(&app, "things", json!({"title": title, "n": n})).await;
    }

    // `title ~ 'a'` keeps alpha+beta; `sort=-n` shows beta first; `perPage=2`
    // fits both; `skipTotal` answers the -1 sentinel for the totals.
    let reply = get(
        &app,
        "/api/collections/things/records?filter=title~'a'&sort=-n&perPage=2&skipTotal=true",
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "filtered list: {}",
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
        [json!("beta"), json!("alpha")],
        "the filter and the descending sort must both apply: {body}"
    );
    assert_eq!(
        body["totalItems"],
        json!(-1),
        "skipTotal keeps the provider's -1 sentinel: {body}"
    );
    assert_eq!(body["totalPages"], json!(-1));
    assert_eq!(body["perPage"], json!(2));

    // A non-numeric page aborts the request with the generic 400 envelope.
    let reply = get(&app, "/api/collections/things/records?page=x").await;
    api_error(&reply, http::StatusCode::BAD_REQUEST);

    // `perPage=0` is "unset": the provider default 30 applies.
    let reply = get(
        &app,
        "/api/collections/things/records?perPage=0&skipTotal=true",
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK);
    let body = reply.json();
    assert_eq!(
        body["perPage"],
        json!(30),
        "perPage=0 must fall back to the default: {body}"
    );
    assert_eq!(body["page"], json!(1));

    // An unlimited page size is capped at MaxPerPage (1000).
    let reply = get(
        &app,
        "/api/collections/things/records?perPage=10000&skipTotal=true",
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK);
    assert_eq!(reply.json()["perPage"], json!(1000));

    // `skipTotal` is parsed like Go's `strconv.ParseBool`: anything else fails.
    let reply = get(&app, "/api/collections/things/records?skipTotal=maybe").await;
    api_error(&reply, http::StatusCode::BAD_REQUEST);
}
