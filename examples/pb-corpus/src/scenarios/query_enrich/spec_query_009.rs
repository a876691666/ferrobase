// id: spec-platform-records-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/router/event.go#L191
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/router/event.go:187-215 (`Event.JSON` applies the generic
//         `?fields=` picker to every 2xx response), tools/picker/picker.go.
//
// design intent (from the PocketBase source): projection is a *response writer*
// concern, so list/view/create/update all honour `?fields=a,b` without any
// per-handler code, dotted paths project nested objects (`expand.rel.name`) and
// a picker failure is an error response rather than a silently unpicked body
// (only `ErrInvalidModifierData` is ignored, because a modifier argument cannot
// apply to that value type).
//
// Ferrobase mapping: `pick_fields` in `crates/ferrobase-api/src/pick_fields.rs`
// implements the same grammar (tokens, `*`, dotted paths, the `excerpt`
// modifier). The list/view handlers apply it after the expand and before the
// enrich. `crates/ferrobase-api/src/records.rs` maps a picker error to the
// generic `400`, which matches Go's `Event.JSON` returning the picker error.
//
// Note: the manifest summary says "invalid selectors are ignored"; the Go
// source only ignores `ErrInvalidModifierData`, so a malformed projection is a
// `400` on both sides (asserted below).

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, get};

use super::{api_error, seed};

#[tokio::test]
async fn spec_query_009_fields_projection_on_every_response() {
    let app = crate::boot().await;
    let authors = create_base(&app, "authors", vec![Field::text("name")]).await;
    create_base(
        &app,
        "posts",
        vec![
            Field::text("title"),
            Field::text("body"),
            Field::relation("author", authors.id.clone(), 1),
        ],
    )
    .await;
    let author = seed(&app, "authors", json!({"name": "ann"})).await;
    let post = seed(
        &app,
        "posts",
        json!({"title": "hello", "body": "long text", "author": author.as_str()}),
    )
    .await;

    // Unprojected view: every stored field is present.
    let reply = get(&app, &format!("/api/collections/posts/records/{post}")).await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["body"], json!("long text"));
    assert_eq!(body["author"], json!(author));

    // `?fields=id,title` keeps exactly those keys.
    let reply = get(
        &app,
        &format!("/api/collections/posts/records/{post}?fields=id,title"),
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    let mut keys: Vec<&str> = body
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["id", "title"],
        "the projection must drop every other key: {body}"
    );
    assert_eq!(body["title"], json!("hello"));

    // A dotted path projects into the expanded relation.
    let reply = get(
        &app,
        &format!(
            "/api/collections/posts/records/{post}?expand=author&fields=id,expand.author.name"
        ),
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["id"], json!(post));
    assert_eq!(
        body["expand"]["author"]["name"],
        json!("ann"),
        "the nested projection must keep the expanded name: {body}"
    );
    assert!(
        body["expand"]["author"].get("id").is_none(),
        "`expand.author.name` must drop the nested id: {body}"
    );
    assert!(
        body.get("title").is_none(),
        "the top-level projection drops `title` too: {body}"
    );

    // The list endpoint applies the same writer-level picker.
    let reply = get(&app, "/api/collections/posts/records?fields=title").await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    let item = &body["items"][0];
    assert_eq!(item["title"], json!("hello"));
    assert!(item.get("body").is_none(), "{body}");
    assert!(
        item.get("id").is_none(),
        "the list projection is not special-cased for id: {body}"
    );

    // A malformed projection is a picker error, not a silently full body.
    let reply = get(
        &app,
        &format!("/api/collections/posts/records/{post}?fields=id,title:excerpt(0)"),
    )
    .await;
    api_error(&reply, http::StatusCode::BAD_REQUEST);
}
