// id: spec-platform-records-005
// pb_ref: GET /api/collections/{collection}/records/{id} — view — apis/record_crud.go:170 (PocketBase v0.42.3)
// design intent: the view endpoint needs the collection's `viewRule` to pass. A
// rule miss must be indistinguishable from a missing row (`404`, not `403`) so
// record ids cannot be enumerated; a `nil` rule still means "superusers only"
// and answers `403` for a guest. An unknown id always answers `404`.
//
// Ferrobase matches all four branches; the assertions pin the envelope status
// and message, and prove a matching rule returns the stored record.
//
// 场景摘要：已有记录 + 不匹配 viewRule → 404
// "The requested resource wasn't found."；匹配规则 → 200 + 记录 JSON；nil
// viewRule + 游客 → 403；未知 id → 404。

use super::*;

#[tokio::test]
async fn spec_platform_records_005_view_enforces_the_view_rule_with_404_for_misses() {
    let app = boot().await;
    create_base(&app, "articles", vec![Field::text("title")]).await;
    let id = seed_record(&app, "articles", json!({"title": "visible"})).await;
    let path = format!("/api/collections/articles/records/{id}");

    // The public (empty) rule passes: the stored record is returned.
    let reply = get(&app, &path).await;
    assert_eq!(reply.status, 200, "open view response: {}", reply.text());
    assert_eq!(reply.json()["title"], json!("visible"));

    // A non-matching rule is a 404, not a 403: the record must stay
    // indistinguishable from a missing one.
    edit_collection(&app, "articles", |collection| {
        collection.view_rule = Some("@request.auth.id != ''".to_owned());
    })
    .await;
    let reply = get(&app, &path).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "rule miss response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("The requested resource wasn't found."),
        "a view-rule miss uses the generic not-found envelope"
    );

    // An unknown id follows the same envelope while the rule is open.
    edit_collection(&app, "articles", |collection| {
        collection.view_rule = Some(String::new());
    })
    .await;
    let reply = get(&app, "/api/collections/articles/records/unknownid000001").await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "unknown id response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("The requested resource wasn't found.")
    );

    // A `nil` viewRule keeps the superuser-only gate for a guest.
    edit_collection(&app, "articles", |collection| {
        collection.view_rule = None;
    })
    .await;
    let reply = get(&app, &path).await;
    assert_eq!(
        reply.status,
        http::StatusCode::FORBIDDEN,
        "nil-rule view response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Only superusers can perform this action."),
        "a nil viewRule is PocketBase's superuser-only gate"
    );
}
