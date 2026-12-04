// id: spec-platform-rules-005
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L594
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:560-620 (`recordDelete`: the `DeleteRule` is
//         AND-ed into the target lookup, a `nil` rule is the superusers-only
//         gate, and a successful delete answers `204`).
//
// design intent (from the PocketBase source): the delete rule guards which
// existing row may be removed — a denied row answers 404 (not 403) and stays in
// the table; the `nil` rule is a separate `403 Only superusers` gate; an empty
// rule is public; a superuser bypasses all of them, and a successful delete is
// an empty `204 No Content`.
//
// Ferrobase mapping: `delete_record_with_rules` AND-s the compiled rule into
// the point read, answers `recordFetchError`'s 404 for a denied target and
// `204 No Content` on success; the `nil`-rule gate runs before the pipeline and
// answers the superuser-only 403.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{get, post_json};

use super::{
    api_error, create_auth_collection, create_collection, delete, login_token, seed,
    seed_auth_user, seed_superuser, superuser_token,
};

#[tokio::test]
async fn spec_query_015_delete_rule_and_superuser_fallback() {
    let app = crate::boot().await;
    create_auth_collection(&app, "members").await;
    seed_auth_user(&app, "members", "member_q015", "q015@corpus.local").await;
    let amy = login_token(&app, "members", "q015@corpus.local").await;

    create_collection(
        &app,
        "drafts",
        vec![Field::text("title"), Field::text("owner")],
        |collection| collection.delete_rule = Some("owner = @request.auth.id".to_owned()),
    )
    .await;
    let own = seed(
        &app,
        "drafts",
        json!({"title": "amy draft", "owner": "member_q015"}),
    )
    .await;
    let foreign = seed(
        &app,
        "drafts",
        json!({"title": "bob draft", "owner": "member_q015b"}),
    )
    .await;

    // The owner removes the addressed row: 204 with an empty body.
    let reply = delete(
        &app,
        &format!("/api/collections/drafts/records/{own}"),
        Some(amy.as_str()),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "owner delete: {}",
        reply.text()
    );
    assert!(reply.body.is_empty(), "204 must carry no body");
    let reply = get(&app, &format!("/api/collections/drafts/records/{own}")).await;
    assert_eq!(reply.status, http::StatusCode::NOT_FOUND);

    // Another owner's row is a 404 and survives.
    let reply = delete(
        &app,
        &format!("/api/collections/drafts/records/{foreign}"),
        Some(amy.as_str()),
    )
    .await;
    let message = api_error(&reply, http::StatusCode::NOT_FOUND);
    assert_eq!(message, "The requested resource wasn't found.");
    let reply = get(&app, &format!("/api/collections/drafts/records/{foreign}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "a denied delete must not remove the row: {}",
        reply.text()
    );

    // Guest: the rule has no auth identity to satisfy, so it is the same 404.
    let reply = delete(
        &app,
        &format!("/api/collections/drafts/records/{foreign}"),
        None,
    )
    .await;
    api_error(&reply, http::StatusCode::NOT_FOUND);

    // `nil` delete rule: superusers only, before any row logic.
    create_collection(&app, "sealed", vec![Field::text("title")], |collection| {
        collection.delete_rule = None;
    })
    .await;
    let sealed = seed(&app, "sealed", json!({"title": "sealed"})).await;
    let reply = delete(
        &app,
        &format!("/api/collections/sealed/records/{sealed}"),
        None,
    )
    .await;
    let message = api_error(&reply, http::StatusCode::FORBIDDEN);
    assert_eq!(message, "Only superusers can perform this action.");

    // A superuser removes it.
    seed_superuser(&app, "root@corpus.local").await;
    let su = superuser_token(&app, "root@corpus.local").await;
    let reply = delete(
        &app,
        &format!("/api/collections/sealed/records/{sealed}"),
        Some(su.as_str()),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "superuser delete: {}",
        reply.text()
    );
    let reply = get(&app, &format!("/api/collections/sealed/records/{sealed}")).await;
    assert_eq!(reply.status, http::StatusCode::NOT_FOUND);

    // Fixture sanity: the drafts create rule is public.
    let reply = post_json(
        &app,
        "/api/collections/drafts/records",
        json!({"title": "guest draft", "owner": "guest"}),
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
}
