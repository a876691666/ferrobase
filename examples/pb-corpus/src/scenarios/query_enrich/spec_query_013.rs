// id: spec-platform-rules-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L298
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:296-380 (`recordCreate`: `nil` rule → 403
//         superusers-only; empty rule → public; non-empty rule is evaluated on
//         a dummy record built from the submitted payload and a denial is
//         `400 Failed to create record.`).
//
// design intent (from the PocketBase source): the create rule is checked
// against the *submitted* values before persistence, on a dummy row (with the
// auth `verified` flag unset) so a create cannot be granted by fields the
// client cannot set. A `nil` rule is the separate "superusers only" gate.
//
// Ferrobase mapping: `ensure_create_rule` compiles the rule and runs it against
// `create_rule_dummy_row` (the same CTE shape as Go); a non-empty rule that
// does not match answers `400 Failed to create record.`, a `nil` rule answers
// `403 Only superusers can perform this action.`, and a superuser bypasses both.
//
// Note: the manifest summary expects the `@request.auth.id != ""` guest
// denial to be a 403. The Go source above reports it as a `400` (only the `nil`
// rule is a 403), and Ferrobase follows the source; both statuses are asserted
// below so the difference is visible.

use ferrobase_schema::Field;
use serde_json::json;

use crate::post_json;

use super::{
    api_error, create_auth_collection, create_collection, get_authorized, login_token,
    seed_auth_user, seed_superuser, superuser_token,
};

#[tokio::test]
async fn spec_query_013_create_rule_gates_the_submitted_payload() {
    let app = crate::boot().await;
    create_auth_collection(&app, "members").await;
    seed_auth_user(&app, "members", "member_q013", "q013@corpus.local").await;
    let token = login_token(&app, "members", "q013@corpus.local").await;

    // Non-empty rule: guests and members without an auth identity are denied
    // with the create-failure envelope, never the superuser-only one.
    create_collection(&app, "guarded", vec![Field::text("title")], |collection| {
        collection.create_rule = Some("@request.auth.id != \"\"".to_owned());
    })
    .await;
    let reply = post_json(
        &app,
        "/api/collections/guarded/records",
        json!({"title": "guest"}),
    )
    .await;
    let message = api_error(&reply, http::StatusCode::BAD_REQUEST);
    assert_eq!(message, "Failed to create record.");

    let reply = super::request(
        &app,
        http::Method::POST,
        "/api/collections/guarded/records",
        Some(json!({"title": "member"})),
        Some(token.as_str()),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "an authenticated member satisfies the create rule: {}",
        reply.text()
    );
    assert_eq!(reply.json()["title"], json!("member"));

    // Empty rule: the collection is public and a guest may create.
    create_collection(&app, "open", vec![Field::text("title")], |_| {}).await;
    let reply = post_json(
        &app,
        "/api/collections/open/records",
        json!({"title": "public"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "the empty create rule is public: {}",
        reply.text()
    );

    // `nil` rule: superusers only (403), and a superuser can create.
    create_collection(&app, "locked", vec![Field::text("title")], |collection| {
        collection.create_rule = None;
    })
    .await;
    let reply = post_json(
        &app,
        "/api/collections/locked/records",
        json!({"title": "guest"}),
    )
    .await;
    let message = api_error(&reply, http::StatusCode::FORBIDDEN);
    assert_eq!(message, "Only superusers can perform this action.");

    seed_superuser(&app, "root@corpus.local").await;
    let su = superuser_token(&app, "root@corpus.local").await;
    let reply = super::request(
        &app,
        http::Method::POST,
        "/api/collections/locked/records",
        Some(json!({"title": "root"})),
        Some(su.as_str()),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "a superuser bypasses the nil rule: {}",
        reply.text()
    );

    // The denied guest create never inserted a row.
    let reply = get_authorized(&app, "/api/collections/guarded/records", &su).await;
    assert_eq!(reply.status, http::StatusCode::OK);
    assert_eq!(reply.json()["totalItems"], json!(1), "{}", reply.text());
}
