// id: spec-platform-records-007
// pb_ref: PATCH /api/collections/{collection}/records/{id} — partial update — apis/record_crud.go:420 (PocketBase v0.42.3)
// design intent: PATCH merges only the submitted keys, refreshes `updated` and
// returns the full record; unknown fields are ignored, and a hidden/system
// column such as an auth record's `tokenKey` is not writable from the HTTP
// form. A rule mismatch answers `403` without writing.
//
// Ferrobase matches the merge, the ignored unknown/system key and the rule
// gate; the auth half uses the built-in `users` collection and verifies the
// stored `tokenKey` is unchanged.
//
// 场景摘要：PATCH `{title:'b'}` → 200 且其他字段不动；PATCH `{missing:'x'}` →
// 200 不变；updateRule nil + 游客 → 403；PATCH 带 `tokenKey` 被忽略，库中
// tokenKey 不变。

use super::*;

#[tokio::test]
async fn spec_platform_records_007_partial_update_merges_only_submitted_keys() {
    let app = boot().await;
    create_base(
        &app,
        "articles",
        vec![Field::text("title"), Field::text("note")],
    )
    .await;
    let id = seed_record(&app, "articles", json!({"title": "a", "note": "kept"})).await;
    let path = format!("/api/collections/articles/records/{id}");

    let reply = patch_json(&app, &path, json!({"title": "b"}), None).await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["title"], json!("b"));
    assert_eq!(
        body["note"],
        json!("kept"),
        "an unsubmitted field keeps its stored value"
    );

    // An unknown key is ignored rather than inserted as a custom column.
    let reply = patch_json(&app, &path, json!({"missing": "x"}), None).await;
    assert_eq!(reply.status, 200, "unknown-key update: {}", reply.text());
    assert_eq!(reply.json()["title"], json!("b"));
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `articles`").await,
        Some("b".to_owned()),
        "the unknown key changed nothing"
    );

    // `nil` updateRule: superusers only.
    edit_collection(&app, "articles", |collection| {
        collection.update_rule = None;
    })
    .await;
    let reply = patch_json(&app, &path, json!({"title": "c"}), None).await;
    assert_eq!(
        reply.status,
        http::StatusCode::FORBIDDEN,
        "locked update response: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Only superusers can perform this action.")
    );
    assert_eq!(
        db_first_string(&app, "SELECT `title` FROM `articles`").await,
        Some("b".to_owned()),
        "the denied update wrote nothing"
    );

    // A hidden/system key on an auth record (`tokenKey`) is not writable from
    // the HTTP form; the stored value survives the PATCH.
    open_users_collection(&app, vec![]).await;
    let user_id = "userplat0007abc";
    let email = "platform007@corpus.local";
    seed_auth_user(&app, "users", user_id, email).await;
    let reply = patch_json(
        &app,
        &format!("/api/collections/users/records/{user_id}"),
        json!({"name": "Renamed", "tokenKey": "hacked-token-key-000000000000000000"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "user update response: {}", reply.text());
    assert_eq!(
        reply.json()["name"],
        json!("Renamed"),
        "a schema field still updates"
    );
    assert_eq!(
        db_string(
            &app,
            "SELECT `tokenKey` FROM `users` WHERE `id` = ?1",
            user_id
        )
        .await,
        Some(corpus_token_key(user_id)),
        "the hidden tokenKey column is ignored by the HTTP form"
    );
}
