// id: spec-platform-files-003
// pb_ref: Protected files require ?token or a passing view rule — apis/file.go:133
// design intent: a `protected` file field is downloadable only when the record's
// `viewRule` passes for the file-token auth (RequestInfo context
// `protectedFile`). A null rule is superusers-only, an empty rule is public, and
// an unauthorized request is hidden as a generic 404 instead of a 403 so the
// endpoint does not leak the file's existence. Superuser file tokens are reset
// when the request IP is outside `settings.superuserIPs`.
//
// 场景摘要：viewRule = `public = true || @request.auth.id != ""`；公开记录的
// 文件无 token → 200，私有记录无 token → 404，普通用户的 file token → 200，
// 非白名单 IP 的 superuser file token → 404。

use serde_json::json;

use super::{
    PASSWORD, PNG_8X8, assert_envelope, create_protected_collection, login_token,
    post_json_authorized, register_user, restrict_superuser_ips, seed_superuser, start_server,
    upload_record,
};

/// The rule combines the public-record branch with the file-token branch, so the
/// scenario can exercise both halves PocketBase documents for `viewRule`.
const VIEW_RULE: &str = "public = true || @request.auth.id != \"\"";

// id: spec-platform-files-003
#[tokio::test]
async fn spec_files_008_protected_files_need_a_token_or_a_passing_view_rule() {
    let app = crate::boot().await;
    register_user(&app, "protected-viewer@corpus.local").await;
    let auth_token = login_token(&app, "protected-viewer@corpus.local").await;
    seed_superuser(&app, "root-protected@corpus.local").await;
    let reply = crate::post_json(
        &app,
        "/api/collections/_superusers/auth-with-password",
        json!({ "identity": "root-protected@corpus.local", "password": PASSWORD }),
    )
    .await;
    assert_eq!(reply.status, 200, "superuser login: {}", reply.text());
    let superuser_token = reply.json()["token"]
        .as_str()
        .expect("superuser token")
        .to_owned();

    // Mint the superuser file token while its IP is still allowed; the token is
    // then re-used from a restricted IP below.
    let reply = post_json_authorized(&app, "/api/files/token", json!({}), &superuser_token).await;
    assert_eq!(
        reply.status,
        200,
        "superuser token request: {}",
        reply.text()
    );
    let superuser_file_token = reply.json()["token"]
        .as_str()
        .expect("superuser file token")
        .to_owned();
    restrict_superuser_ips(&app, &["10.0.0.0/8"]).await;

    create_protected_collection(&app, "vault", VIEW_RULE).await;
    let server = start_server(&app).await;

    let reply = upload_record(
        &server,
        "vault",
        &[("title", "public file"), ("public", "true")],
        "doc",
        "public.png",
        PNG_8X8,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let public_record = reply.json();
    let public_id = public_record["id"].as_str().expect("record id");
    let public_name = public_record["doc"].as_str().expect("stored filename");
    let public_path = format!("/api/files/vault/{public_id}/{public_name}");

    let reply = upload_record(
        &server,
        "vault",
        &[("title", "private file"), ("public", "false")],
        "doc",
        "private.png",
        PNG_8X8,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let private_record = reply.json();
    let private_id = private_record["id"].as_str().expect("record id");
    let private_name = private_record["doc"].as_str().expect("stored filename");
    let private_path = format!("/api/files/vault/{private_id}/{private_name}");

    // 1. `public = true` passes the rule for a guest.
    let reply = server
        .request(
            http::Method::GET,
            &public_path,
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "public download: {}", reply.text());
    assert_eq!(reply.body, PNG_8X8);

    // 2. The private record is hidden without a token.
    let reply = server
        .request(
            http::Method::GET,
            &private_path,
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");

    // An invalid token is hidden the same way.
    let reply = server
        .request(
            http::Method::GET,
            &format!("{private_path}?token=not-a-file-token"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");

    // 3. A regular user's file token makes `@request.auth` non-empty and the
    //    private rule passes.
    let reply = post_json_authorized(&app, "/api/files/token", json!({}), &auth_token).await;
    assert_eq!(reply.status, 200, "file token: {}", reply.text());
    let user_file_token = reply.json()["token"]
        .as_str()
        .expect("user file token")
        .to_owned();
    let reply = server
        .request(
            http::Method::GET,
            &format!("{private_path}?token={user_file_token}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "authorized download: {}", reply.text());
    assert_eq!(reply.body, PNG_8X8);

    // 4. A superuser file token from a non-allowlisted IP is reset to an
    //    anonymous viewer, so the private rule fails -> 404.
    let reply = server
        .request(
            http::Method::GET,
            &format!("{private_path}?token={superuser_file_token}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");

    // The same superuser token still opens the public record (the rule is
    // record-based), proving the reset only removed the auth context.
    let reply = server
        .request(
            http::Method::GET,
            &format!("{public_path}?token={superuser_file_token}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "public download: {}", reply.text());

    server.shutdown().await;
}
