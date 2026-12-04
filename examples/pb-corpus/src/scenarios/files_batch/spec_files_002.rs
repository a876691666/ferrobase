// id: spec-file-002
// pb_ref: OnFileTokenRequest — apis/file.go:78 (PocketBase v0.42.3)
// design intent: `POST /api/files/token` fires `OnFileTokenRequest` after the
// record's short-lived file JWT was signed and before the `{"token": ...}`
// response. The event carries the auth record and the signed token, so an
// extension can add a second-factor check (return an error to reject) or
// replace the token that is returned.
//
// 场景摘要：已登录用户 POST /api/files/token 断言 200 `{"token": <jwt>}`，hook
// 里 `event.token`/`event.record` 非空；未登录 POST 断言 401 且 hook 0 次
// （RequireAuth 在 hook 之前）。hook 保留签发值，因此响应 token 就是 hook 看到
// 的那一个。

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{assert_envelope, login_token, register_user};

/// One hook observation: the signed token plus the auth record/collection.
#[derive(Debug, Clone)]
struct Seen {
    token: Option<String>,
    record_id: Option<String>,
    collection: String,
    field: String,
    filename: String,
}

// id: spec-file-002
#[tokio::test]
async fn spec_files_002_file_token_hook_sees_the_signed_token_and_the_auth_record() {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_file_token.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("file token log").push(Seen {
                    token: event.token.clone(),
                    record_id: event.record.as_ref().map(|record| record.id().to_owned()),
                    collection: event.file.collection_name.clone(),
                    field: event.file.field.clone(),
                    filename: event.file.filename.clone(),
                });
                // PocketBase's `event.Token` is mutable; this scenario keeps the
                // signed value and asserts it is what the endpoint returns.
                event.next().await
            })
        });
    })
    .await;

    let user_id = register_user(&app, "files-token-hook@corpus.local").await;
    let auth_token = login_token(&app, "files-token-hook@corpus.local").await;
    let collection_id = app
        .app()
        .collection("users")
        .expect("built-in users collection")
        .id
        .clone();

    let reply = super::post_json_authorized(&app, "/api/files/token", json!({}), &auth_token).await;
    assert_eq!(reply.status, 200, "token response: {}", reply.text());
    let token = reply.json()["token"]
        .as_str()
        .expect("the response carries the signed token")
        .to_owned();
    assert_eq!(
        token.split('.').count(),
        3,
        "the file token is a signed JWT: {token:?}"
    );

    let claims = super::jwt_payload(&token);
    assert_eq!(claims["type"], json!("file"));
    assert_eq!(claims["id"], json!(user_id));
    assert_eq!(claims["collectionId"], json!(collection_id));
    assert!(
        claims["exp"].as_i64().is_some_and(|exp| exp > 0),
        "the token carries an expiry: {claims}"
    );

    let events = seen.lock().expect("file token log").clone();
    assert_eq!(events.len(), 1, "one trigger per token request");
    assert_eq!(
        events[0].token.as_deref(),
        Some(token.as_str()),
        "the hook observes the exact signed token"
    );
    assert_eq!(events[0].record_id.as_deref(), Some(user_id.as_str()));
    assert_eq!(events[0].collection, "users");
    assert_eq!(
        events[0].field, "",
        "a token event has no file field or filename"
    );
    assert_eq!(events[0].filename, "");

    // No auth: RequireAuth answers before the hook, so it never fires.
    let reply = crate::post_json(&app, "/api/files/token", json!({})).await;
    assert_envelope(
        &reply,
        401,
        "The request requires valid record authorization token.",
    );
    assert_eq!(
        seen.lock().expect("file token log").len(),
        1,
        "an anonymous request never reaches the hook"
    );
}
