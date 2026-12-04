// id: spec-platform-rules-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L198
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:192-230 (`recordView`: the `ViewRule` is AND-ed
//         into the id lookup), apis/record_crud.go:95 (`checkForSuperuserOnlyRuleFields`).
//
// design intent (from the PocketBase source): the view rule is part of the
// `SELECT ... WHERE id = ?` statement, so a record the rule rejects is
// indistinguishable from one that does not exist — the endpoint answers the
// same 404 — and a superuser bypasses it. Client `?filter=`/`?sort=` cannot use
// the superuser-only request macros as a guest, which is a separate `403`.
//
// Ferrobase mapping: `view_rule` is compiled into the point-read query
// (`rule_clause` + `record_select_statement_with_condition`); a row the rule
// excludes produces `Ok(None)` and the handler answers `not_found`. The
// superuser-only macro gate in the list handler is
// `checkForSuperuserOnlyRuleFields`'s equivalent and answers
// `Only superusers can filter by @collection.`.

use ferrobase_schema::Field;
use serde_json::json;

use crate::get;

use super::{api_error, create_collection, get_authorized, seed, seed_superuser, superuser_token};

#[tokio::test]
async fn spec_query_012_view_rule_hides_records_as_not_found() {
    let app = crate::boot().await;
    create_collection(
        &app,
        "posts",
        vec![Field::text("title"), Field::bool("published")],
        |collection| collection.view_rule = Some("published = true".to_owned()),
    )
    .await;
    let draft = seed(&app, "posts", json!({"title": "draft", "published": false})).await;
    let live = seed(&app, "posts", json!({"title": "live", "published": true})).await;

    // A rule-rejected record looks exactly like a missing one.
    let reply = get(&app, &format!("/api/collections/posts/records/{draft}")).await;
    let message = api_error(&reply, http::StatusCode::NOT_FOUND);
    assert_eq!(message, "The requested resource wasn't found.");
    let reply = get(&app, "/api/collections/posts/records/does-not-exist").await;
    let missing = api_error(&reply, http::StatusCode::NOT_FOUND);
    assert_eq!(
        message, missing,
        "a blocked record and a missing one must be indistinguishable"
    );

    // The visible record answers 200 with the stored fields.
    let reply = get(&app, &format!("/api/collections/posts/records/{live}")).await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["title"], json!("live"));

    // Guest client filter/sort may not use the superuser-only request macros.
    let reply = get(
        &app,
        "/api/collections/posts/records?filter=@collection.secret",
    )
    .await;
    let message = api_error(&reply, http::StatusCode::FORBIDDEN);
    assert!(
        message.starts_with("Only superusers can filter by @collection."),
        "unexpected message: {message}"
    );

    // The list rule of the same fixture is public, so a guest list still works
    // and shows both rows (the view rule only gates the point read).
    let reply = get(&app, "/api/collections/posts/records").await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["totalItems"], json!(2));

    // A superuser bypasses the view rule and reads the draft.
    seed_superuser(&app, "root@corpus.local").await;
    let su = superuser_token(&app, "root@corpus.local").await;
    let reply = get_authorized(
        &app,
        &format!("/api/collections/posts/records/{draft}"),
        &su,
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["title"], json!("draft"));

    // `nil` view rule: only superusers may view at all (403, not 404).
    create_collection(&app, "closed", vec![Field::text("title")], |collection| {
        collection.view_rule = None;
    })
    .await;
    let closed = seed(&app, "closed", json!({"title": "sealed"})).await;
    let reply = get(&app, &format!("/api/collections/closed/records/{closed}")).await;
    let message = api_error(&reply, http::StatusCode::FORBIDDEN);
    assert_eq!(message, "Only superusers can perform this action.");
}
