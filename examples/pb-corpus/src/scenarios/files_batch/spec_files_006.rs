// id: spec-platform-files-001
// pb_ref: POST /api/files/token — apis/file.go:62 (PocketBase v0.42.3)
// design intent: any authenticated record can mint a short-lived `file` JWT
// bound to its id and collection. The token is only valid for protected-file
// and backup downloads; it authenticates the *viewer* (`@request.auth` inside
// the record's view rule), never the target record itself.
//
// 场景摘要：Authed POST /api/files/token → 200 `{token}`; guest → 401; decode
// token → `type:'file'`, `id` = auth id; use it as `?token=` on a protected
// file → 200, on a different record's file whose rule the viewer fails → 404.

use serde_json::json;

use super::{
    PNG_8X8, assert_envelope, create_protected_collection, jwt_payload, login_token,
    post_json_authorized, register_user, start_server, upload_record,
};

// id: spec-platform-files-001
#[tokio::test]
async fn spec_files_006_file_token_is_a_short_lived_viewer_identity() {
    let app = crate::boot().await;
    let user_id = register_user(&app, "file-token@corpus.local").await;
    let auth_token = login_token(&app, "file-token@corpus.local").await;
    let users_collection_id = app
        .app()
        .collection("users")
        .expect("built-in users collection")
        .id
        .clone();

    // 1. An authenticated record mints the token; its claims name the record.
    let reply = post_json_authorized(&app, "/api/files/token", json!({}), &auth_token).await;
    assert_eq!(reply.status, 200, "token response: {}", reply.text());
    assert_eq!(
        reply.json().as_object().map(|object| object.len()),
        Some(1),
        "the response is exactly `{{\"token\": ...}}`"
    );
    let file_token = reply.json()["token"]
        .as_str()
        .expect("the response carries the token")
        .to_owned();
    let claims = jwt_payload(&file_token);
    assert_eq!(claims["type"], json!("file"));
    assert_eq!(claims["id"], json!(user_id));
    assert_eq!(claims["collectionId"], json!(users_collection_id));
    assert!(
        claims["exp"].as_i64().is_some_and(|exp| exp > 0),
        "the token is short-lived: {claims}"
    );

    // 2. A guest never reaches the token endpoint.
    let reply = crate::post_json(&app, "/api/files/token", json!({})).await;
    assert_envelope(
        &reply,
        401,
        "The request requires valid record authorization token.",
    );

    // 3. The token authenticates the viewer when the protected file's record
    //    view rule needs `@request.auth`.
    create_protected_collection(&app, "vault", "@request.auth.id != \"\"").await;
    create_protected_collection(&app, "vault_denied", "@request.auth.id = \"someone-else\"").await;
    let server = start_server(&app).await;

    let reply = upload_record(
        &server,
        "vault",
        &[("title", "secret"), ("public", "false")],
        "doc",
        "secret.png",
        PNG_8X8,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    let filename = created["doc"]
        .as_str()
        .expect("the record stored the uploaded file");
    let path = format!("/api/files/vault/{record_id}/{filename}");

    let reply = server
        .request(http::Method::GET, &path, None, http::HeaderMap::new())
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");
    let reply = server
        .request(
            http::Method::GET,
            &format!("{path}?token={file_token}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "authorized download: {}", reply.text());
    assert_eq!(reply.body, PNG_8X8);

    // 4. The same token does not grant a record whose rule the viewer fails:
    //    the token names the viewer, not the target file.
    let reply = upload_record(
        &server,
        "vault_denied",
        &[("title", "other"), ("public", "false")],
        "doc",
        "other.png",
        PNG_8X8,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let denied_record = created["id"].as_str().expect("record id");
    let denied_name = created["doc"].as_str().expect("stored filename");
    let reply = server
        .request(
            http::Method::GET,
            &format!("/api/files/vault_denied/{denied_record}/{denied_name}?token={file_token}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");

    server.shutdown().await;
}
