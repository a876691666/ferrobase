// id: spec-platform-rules-004
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L470
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:440-500 (`recordUpdate`: the `UpdateRule` is
//         AND-ed into the refetch of the target row; a denial is the normal
//         `recordFetchError` 404, not a validation error).
//
// design intent (from the PocketBase source): the update rule guards which
// *existing* row the caller may address. It is compiled into the same
// `SELECT ... WHERE id = ?` as the target lookup, so a denied row looks missing
// (404) and the record is unchanged; a superuser bypasses the rule. The rule is
// evaluated on the stored row, not on the patched result — PocketBase lets an
// owner move a field out of their own scope in one update and leaves
// "hide the row again" to the next request.
//
// Ferrobase mapping: `on_record_update_query`'s pipeline
// (`update_record_with_rules`) AND-s the same rule into the point read and
// re-checks it with `record_satisfies_rule`, answering `recordFetchError`'s
// 404. The scenario asserts both the denial and the "owner may rewrite the
// owner column" behaviour the Go source produces.
//
// Note: the manifest summary expects patching `owner` to someone else to be a
// 404. The Go source above does not re-evaluate the rule on the merged payload,
// and Ferrobase matches it; the assertion documents the real contract.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{get, post_json};

use super::{
    api_error, create_auth_collection, create_collection, login_token, patch, seed, seed_auth_user,
    seed_superuser, superuser_token,
};

#[tokio::test]
async fn spec_query_014_update_rule_is_evaluated_per_row() {
    let app = crate::boot().await;
    create_auth_collection(&app, "members").await;
    seed_auth_user(&app, "members", "member_q014a", "q014a@corpus.local").await;
    seed_auth_user(&app, "members", "member_q014b", "q014b@corpus.local").await;
    let amy = login_token(&app, "members", "q014a@corpus.local").await;

    create_collection(
        &app,
        "items",
        vec![Field::text("title"), Field::text("owner")],
        |collection| collection.update_rule = Some("owner = @request.auth.id".to_owned()),
    )
    .await;
    let own = seed(
        &app,
        "items",
        json!({"title": "amy row", "owner": "member_q014a"}),
    )
    .await;
    let foreign = seed(
        &app,
        "items",
        json!({"title": "bob row", "owner": "member_q014b"}),
    )
    .await;

    // The owner may patch the addressed row.
    let reply = patch(
        &app,
        &format!("/api/collections/items/records/{own}"),
        json!({"title": "renamed"}),
        Some(amy.as_str()),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "owner patch: {}",
        reply.text()
    );
    assert_eq!(reply.json()["title"], json!("renamed"));

    // Another owner's row is reported as missing, and stays untouched.
    let reply = patch(
        &app,
        &format!("/api/collections/items/records/{foreign}"),
        json!({"title": "hijacked"}),
        Some(amy.as_str()),
    )
    .await;
    let message = api_error(&reply, http::StatusCode::NOT_FOUND);
    assert_eq!(message, "The requested resource wasn't found.");
    let reply = get(&app, &format!("/api/collections/items/records/{foreign}")).await;
    assert_eq!(reply.status, http::StatusCode::OK);
    assert_eq!(
        reply.json()["title"],
        json!("bob row"),
        "a denied update must not write"
    );

    // Guest: no auth identity satisfies the rule, so every target is 404.
    let reply = patch(
        &app,
        &format!("/api/collections/items/records/{own}"),
        json!({"title": "guest"}),
        None,
    )
    .await;
    api_error(&reply, http::StatusCode::NOT_FOUND);

    // PocketBase evaluates the rule on the stored row, so an owner may move the
    // `owner` column; the row then falls out of the owner's scope.
    let reply = patch(
        &app,
        &format!("/api/collections/items/records/{own}"),
        json!({"owner": "member_q014b"}),
        Some(amy.as_str()),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "the rule guards the addressed row, not the patched values: {}",
        reply.text()
    );
    assert_eq!(reply.json()["owner"], json!("member_q014b"));
    let reply = patch(
        &app,
        &format!("/api/collections/items/records/{own}"),
        json!({"title": "after move"}),
        Some(amy.as_str()),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "the row is now out of the owner's scope: {}",
        reply.text()
    );

    // A superuser bypasses the rule for any row.
    seed_superuser(&app, "root@corpus.local").await;
    let su = superuser_token(&app, "root@corpus.local").await;
    let reply = patch(
        &app,
        &format!("/api/collections/items/records/{foreign}"),
        json!({"title": "root rename"}),
        Some(su.as_str()),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "superuser patch: {}",
        reply.text()
    );
    assert_eq!(reply.json()["title"], json!("root rename"));

    // Post fixture sanity: the fixture's create rule is public.
    let reply = post_json(
        &app,
        "/api/collections/items/records",
        json!({"title": "guest row", "owner": "guest"}),
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
}
