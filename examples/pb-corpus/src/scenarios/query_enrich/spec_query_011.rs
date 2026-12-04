// id: spec-platform-rules-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_crud.go#L66
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_crud.go:60-95 (`recordList` compiles the `ListRule` into
//         the same query as the client filter), `core/record_field_resolver.go`
//         (`@request.auth.*` macros).
//
// design intent (from the PocketBase source): the list rule is not a
// post-filter — it is a `WHERE` expression compiled into the page/count query,
// so pagination totals, `skipTotal` and the client filter all stay consistent.
// It may reference `@request.auth.*`, which is why a guest can list a
// rule-scoped collection and correctly see zero rows instead of a 403.
//
// Ferrobase mapping: `list_rule` is compiled with the request's auth into the
// same `RawExpr` clause list as the client filter
// (`crates/ferrobase-api/src/records.rs`), and a rule that fails to compile
// answers the generic `400` (never a `500` or an unfiltered page).

use ferrobase_schema::Field;
use serde_json::json;

use crate::{get, post_json};

use super::{
    api_error, create_auth_collection, create_collection, get_authorized, login_token, seed,
    seed_auth_user, seed_superuser, superuser_token,
};

#[tokio::test]
async fn spec_query_011_list_rule_is_a_sql_where_expression() {
    let app = crate::boot().await;
    create_auth_collection(&app, "members").await;
    seed_auth_user(&app, "members", "member_q011", "q011@corpus.local").await;
    let token = login_token(&app, "members", "q011@corpus.local").await;

    create_collection(
        &app,
        "notes",
        vec![Field::text("title"), Field::text("owner")],
        |collection| collection.list_rule = Some("owner = @request.auth.id".to_owned()),
    )
    .await;
    for (title, owner) in [
        ("mine one", "member_q011"),
        ("mine two", "member_q011"),
        ("theirs", "someone_else"),
    ] {
        seed(&app, "notes", json!({"title": title, "owner": owner})).await;
    }

    // Guest: the rule-scoped query matches `owner = ""`, i.e. nothing. The
    // endpoint still answers 200 with consistent totals.
    let reply = get(&app, "/api/collections/notes/records").await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "guest list: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(body["totalItems"], json!(0));
    assert_eq!(body["totalPages"], json!(0));

    // The owner's token sees only the rows the rule allows, and the total
    // follows the same `WHERE`.
    let reply = get_authorized(&app, "/api/collections/notes/records?sort=title", &token).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "member list: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["totalItems"], json!(2));
    for item in body["items"].as_array().expect("items") {
        assert_eq!(item["owner"], json!("member_q011"), "{body}");
    }

    // A superuser bypasses the rule and sees the whole table.
    seed_superuser(&app, "root@corpus.local").await;
    let su = superuser_token(&app, "root@corpus.local").await;
    let reply = get_authorized(&app, "/api/collections/notes/records", &su).await;
    assert_eq!(reply.status, http::StatusCode::OK);
    assert_eq!(reply.json()["totalItems"], json!(3));

    // A rule that does not compile is a 400, not a silently unfiltered page.
    create_collection(&app, "broken", vec![Field::text("title")], |collection| {
        collection.list_rule = Some("title ~~ 1".to_owned());
    })
    .await;
    let reply = get(&app, "/api/collections/broken/records").await;
    api_error(&reply, http::StatusCode::BAD_REQUEST);

    // The empty create rule of the fixture is what allowed the seeding above;
    // re-check the guest create on `notes` to keep that premise asserted.
    let reply = post_json(
        &app,
        "/api/collections/notes/records",
        json!({"title": "guest row", "owner": "guest"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "the fixture create rule is public: {}",
        reply.text()
    );
}
