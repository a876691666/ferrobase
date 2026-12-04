// id: spec-platform-records-006
// pb_ref: POST /api/collections/{collection}/records — create — apis/record_crud.go:237 (PocketBase v0.42.3)
// design intent: create binds only the collection's writable fields, sets the
// autodate columns and returns `200` with the persisted record (not `201`); a
// validation failure returns the `400` envelope with field-scoped `data`; a
// `nil` createRule means "superusers only" and answers `403` for a guest.
//
// Ferrobase matches the status codes, the 15-character generated id, the
// autodates and the field-scoped validation envelope.
//
// 场景摘要：POST `{title:'a'}` → 200、id 长度 15、created/updated 已填、库中有行；
// POST 缺必填 → 400 `{status:400,message:'Failed to create record.',
// data:{title:{code:'validation_required'}}}`；createRule nil + 游客 → 403。

use super::*;

#[tokio::test]
async fn spec_platform_records_006_create_returns_200_with_the_persisted_record() {
    let app = boot().await;
    create_base(
        &app,
        "posts",
        vec![
            Field::text("title").with_required(true),
            Field::autodate_created("created"),
            Field::autodate_updated("updated"),
        ],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "a"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    let id = created["id"].as_str().expect("created record id");
    assert_eq!(id.len(), 15, "PocketBase's default id is 15 characters");
    assert!(
        created["created"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        "the `created` autodate is set: {created}"
    );
    assert!(
        created["updated"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        "the `updated` autodate is set: {created}"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `posts`").await,
        1,
        "the record reached the table"
    );

    // Missing required field: the envelope names the field.
    let reply = post_json(&app, "/api/collections/posts/records", json!({})).await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "invalid create response: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["status"], json!(400));
    assert_eq!(body["message"], json!("Failed to create record."));
    assert_eq!(
        body["data"]["title"]["code"],
        json!("validation_required"),
        "the envelope points at the missing field: {body}"
    );

    // A `nil` createRule is the superuser-only gate.
    create_base(&app, "locked", vec![Field::text("title")]).await;
    edit_collection(&app, "locked", |collection| {
        collection.create_rule = None;
    })
    .await;
    let reply = post_json(
        &app,
        "/api/collections/locked/records",
        json!({"title": "guest"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::FORBIDDEN,
        "locked create response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Only superusers can perform this action."),
        "a nil createRule keeps PocketBase's superuser-only wording"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `locked`").await,
        0,
        "the denied create wrote no row"
    );
}
