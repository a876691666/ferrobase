// id: spec-platform-filter-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/search/filter.go#L40
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/search/filter.go:1-120 (the filter grammar: comparison
//         operators, `&&`/`||`, parentheses, macros such as `@now`, and
//         relation-aware field resolution), tools/search/simple_field_resolver.go.
//
// design intent (from the PocketBase source): `?filter=` is a parsed expression,
// not a SQL string. It supports the comparison operators (`=`, `!=`, `>`,
// `>=`, `<`, `<=`, `~`, `!~`, `?=`, `?!=`), `&&`/`||`, parentheses, the
// `@now`/`@todayStart`/`@monthStart` date macros, and dotted relation paths
// that make the resolver emit the needed `LEFT JOIN`. The expression is
// compiled into the same query as the list rule, so the result set, the
// `totalItems` count and any sort joining the same table stay consistent.
//
// Ferrobase mapping: `ferrobase_filter` (parsed through
// `compile_client_filter` in `crates/ferrobase-api/src/records.rs`) provides
// the same grammar and relation joins; `record_query_expand`/the field resolver
// produce the join aliases. The scenario asserts the intersection semantics of
// `&&`, the "future" macro comparison returning nothing, the relation traversal
// and the date macro lower bound.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, get};

use super::{create_collection, seed};

#[tokio::test]
async fn spec_query_016_filter_grammar_comparisons_macros_and_relations() {
    let app = crate::boot().await;
    let authors = create_base(&app, "authors", vec![Field::text("name")]).await;
    create_collection(
        &app,
        "articles",
        vec![
            Field::text("title"),
            Field::number("n"),
            Field::relation("author", authors.id.clone(), 1),
        ],
        |collection| collection.ensure_timestamps(),
    )
    .await;
    let x = seed(&app, "authors", json!({"name": "x"})).await;
    let y = seed(&app, "authors", json!({"name": "y"})).await;
    for (title, n, author) in [
        ("foo bar", 1, x.as_str()),
        ("foo", 2, x.as_str()),
        ("baz", 3, y.as_str()),
    ] {
        seed(
            &app,
            "articles",
            json!({"title": title, "n": n, "author": author}),
        )
        .await;
    }

    // `&&` is an intersection: only the row matching both terms.
    let reply = get(
        &app,
        "/api/collections/articles/records?filter=title~'foo'%20%26%26%20n%3E=2",
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "intersection filter: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["totalItems"], json!(1), "{body}");
    assert_eq!(body["items"][0]["title"], json!("foo"));
    assert_eq!(body["items"][0]["n"], json!(2));

    // A date macro comparison against the future matches nothing.
    let reply = get(
        &app,
        "/api/collections/articles/records?filter=created%3E@now",
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "future filter: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(
        body["totalItems"],
        json!(0),
        "nothing can be created after @now: {body}"
    );

    // A relation path joins the related table and compares the related field.
    let reply = get(
        &app,
        "/api/collections/articles/records?filter=author.name='x'&sort=title",
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "relation filter: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["totalItems"], json!(2), "{body}");
    let titles: Vec<_> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].clone())
        .collect();
    assert_eq!(titles, [json!("foo"), json!("foo bar")]);

    // The lower-bound macro keeps every row created today.
    let reply = get(
        &app,
        "/api/collections/articles/records?filter=created%3E=@todayStart",
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["totalItems"], json!(3));

    // `||` widens the same field back to the union.
    let reply = get(
        &app,
        "/api/collections/articles/records?filter=title='baz'%20%7C%7C%20n=1",
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["totalItems"], json!(2));
}
