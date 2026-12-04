// id: spec-platform-records-004
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/record_query_expand.go#L34
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: core/record_query_expand.go:20-60 (`expandRecord` / `normalizeExpands`:
//         duplicates are merged, self-containing paths collapsed) and
//         apis/record_helpers.go (`expandRecords` on list/view).
//
// design intent (from the PocketBase source): `?expand=a,b.c` fetches the
// related records through the relation resolver, re-applies the related
// collection's view rule to them and attaches the result under `expand`; a
// malformed or containing specification is normalized away instead of failing
// the request, and an expansion that cannot resolve is logged, never a `500`.
//
// Ferrobase mapping: `expand_record`/`expand_record_batch` in
// `crates/ferrobase-api/src/records.rs` implement the same expansion (resolve,
// view-rule check, attach under `expand`) and `normalize_expands` mirrors Go's
// duplicate/containment collapsing. The scenarios assert the attached objects
// on a view and on a list, the collapse of a duplicated spec, and that an
// unknown expand path leaves the response a plain `200`.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, get};

use super::seed;

#[tokio::test]
async fn spec_query_010_expand_attaches_relation_records() {
    let app = crate::boot().await;
    let authors = create_base(&app, "authors", vec![Field::text("name")]).await;
    create_base(
        &app,
        "posts",
        vec![
            Field::text("title"),
            Field::relation("author", authors.id.clone(), 1),
        ],
    )
    .await;
    let ann = seed(&app, "authors", json!({"name": "ann"})).await;
    let bob = seed(&app, "authors", json!({"name": "bob"})).await;
    let first = seed(
        &app,
        "posts",
        json!({"title": "first", "author": ann.as_str()}),
    )
    .await;
    let second = seed(
        &app,
        "posts",
        json!({"title": "second", "author": bob.as_str()}),
    )
    .await;

    // View: the relation target is attached under `expand.author`.
    let reply = get(
        &app,
        &format!("/api/collections/posts/records/{first}?expand=author"),
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["expand"]["author"]["id"],
        json!(ann),
        "the expanded record must be the relation target: {body}"
    );
    assert_eq!(body["expand"]["author"]["name"], json!("ann"));
    assert_eq!(
        body["author"],
        json!(ann),
        "the raw relation id must stay in place next to the expand"
    );

    // List: every item carries its own expansion.
    let reply = get(
        &app,
        "/api/collections/posts/records?expand=author&sort=title",
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["expand"]["author"]["id"], json!(ann));
    assert_eq!(items[0]["expand"]["author"]["name"], json!("ann"));
    assert_eq!(items[1]["expand"]["author"]["id"], json!(bob));
    assert_eq!(items[1]["expand"]["author"]["name"], json!("bob"));

    // Duplicated spec: `normalizeExpands` collapses it and the response stays
    // one object per relation (not an array, not an error).
    let reply = get(
        &app,
        &format!("/api/collections/posts/records/{second}?expand=author,author"),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "a duplicated expand must be normalized: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(
        body["expand"]["author"]["id"],
        json!(bob),
        "the collapsed expansion must still resolve: {body}"
    );

    // An expand path that cannot resolve is logged, never a 500.
    let reply = get(
        &app,
        &format!("/api/collections/posts/records/{first}?expand=nope"),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "an unknown expand path must not fail the request: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["id"], json!(first));
    assert!(
        body["expand"].get("nope").is_none(),
        "an unresolved expand path must not be attached: {body}"
    );
}
