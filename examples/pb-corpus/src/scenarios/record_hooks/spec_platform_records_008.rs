// id: spec-platform-records-008
// pb_ref: DELETE /api/collections/{collection}/records/{id} — delete + cascade — apis/record_crud.go:561 (PocketBase v0.42.3)
// design intent: DELETE evaluates the delete rule, removes the row inside a
// transaction, cascades to records whose relation field sets `cascadeDelete`,
// and answers `204` with no body. Deleting again answers `404`; a rule mismatch
// answers `403`; a record still referenced by a required, non-cascade relation
// answers `400` and stays.
//
// Ferrobase matches the four branches. The assertions pin the empty `204`
// body, the vanished cascade child, the 404/403 envelopes and the
// required-reference `400`.
//
// 场景摘要：DELETE existing → 204 空 body、row 与 cascade 子行都消失；再 DELETE →
// 404；deleteRule nil + 游客 → 403；删除被 required 非级联 relation 引用的记录 →
// 400 且记录仍在。

use super::*;

#[tokio::test]
async fn spec_platform_records_008_delete_cascades_and_keeps_required_references() {
    let app = boot().await;
    let parents = create_base(&app, "parents", vec![Field::text("title")]).await;
    create_base(
        &app,
        "children",
        vec![
            Field::text("title"),
            // `cascadeDelete`: removing the parent removes the child.
            Field::relation("parent", &parents.id, 1)
                .with_option("cascadeDelete", json!(true))
                .with_required(true),
        ],
    )
    .await;
    let parent_id = seed_record(&app, "parents", json!({"title": "cascade"})).await;
    seed_record(
        &app,
        "children",
        json!({"title": "child", "parent": parent_id}),
    )
    .await;

    let path = format!("/api/collections/parents/records/{parent_id}");
    let reply = delete_as(&app, &path, None).await;
    assert_eq!(reply.status, 204, "delete response: {}", reply.text());
    assert!(reply.text().is_empty(), "a delete answers no body");
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `parents`").await,
        0,
        "the parent row is gone"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `children`").await,
        0,
        "the cascade-delete child is gone"
    );

    // Deleting the same id again is a plain 404.
    let reply = delete_as(&app, &path, None).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "second delete response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("The requested resource wasn't found.")
    );

    // `nil` deleteRule: superusers only.
    edit_collection(&app, "parents", |collection| {
        collection.delete_rule = None;
    })
    .await;
    let locked_id = seed_record(&app, "parents", json!({"title": "locked"})).await;
    let reply = delete_as(
        &app,
        &format!("/api/collections/parents/records/{locked_id}"),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::FORBIDDEN,
        "locked delete response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Only superusers can perform this action.")
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `parents`").await,
        1,
        "the denied delete kept the row"
    );

    // A required, non-cascade reference blocks the delete.
    let owners = create_base(&app, "owners", vec![Field::text("title")]).await;
    create_base(
        &app,
        "items",
        vec![
            Field::text("title"),
            Field::relation("owner", &owners.id, 1).with_required(true),
        ],
    )
    .await;
    let owner_id = seed_record(&app, "owners", json!({"title": "referenced"})).await;
    seed_record(&app, "items", json!({"title": "item", "owner": owner_id})).await;
    let reply = delete_as(
        &app,
        &format!("/api/collections/owners/records/{owner_id}"),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::BAD_REQUEST,
        "required-reference delete response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!(
            "Failed to delete record. Make sure that the record is not part of a required relation reference."
        ),
        "a required reference keeps PocketBase's delete envelope"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `owners`").await,
        1,
        "the referenced owner stays"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `items`").await,
        1,
        "the referencing item stays"
    );
}
