//! rt-016 — a folder API group with per-method auth (pocketblocks, AGPL).
//!
//! source: pedrozadotdev/pocketblocks
//!         https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/apis/folder.go#L14-L21
//!         (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
//!         api_generation: v0.22- (echo group)
//! go (behaviour summary only, AGPL): the `folder` controller registers a
//!     `/folders` echo group. `GET ""` lists folders behind
//!     `RequireAdminOrRecordAuth("users")`; `POST ""` creates a folder behind
//!     `RequireAdminAuth()` plus a log middleware.
//!
//! Forward mapping to the v0.42.3 API: echo group middleware maps to per-route
//! auth bindings; this scenario expresses them as `RouteTable::group("/folders")`
//! handlers (Ferrobase `RouteAuth` is per path, so the mixed GET/POST policy is
//! checked in the handler) and records the POST in a log vector, standing in for
//! the log middleware.

use std::sync::Mutex;

use super::*;

// id: rt-016
#[tokio::test]
async fn rt_016_folder_group_with_per_method_auth() {
    let mut test = RouteTest::boot().await;
    seed_auth_user(test.test_app(), "users", "usr_rt016", "rt016@corpus.local").await;
    seed_superuser(test.test_app()).await;

    let access_log: Arc<Mutex<Vec<String>>> = Arc::default();
    let list = |context: RouteContext| async move {
        // `RequireAdminOrRecordAuth("users")`: a superuser or a `users` record.
        context.require_auth()?;
        Ok::<_, ApiError>(Response::json(json!({ "items": [] })))
    };
    let create = {
        let access_log = Arc::clone(&access_log);
        move |mut context: RouteContext| {
            let access_log = Arc::clone(&access_log);
            async move {
                // `RequireAdminAuth()`: superuser only.
                context.require_superuser()?;
                let body: Value = context.json().await?;
                access_log
                    .lock()
                    .expect("folder access log")
                    .push("POST /folders".to_owned());
                Ok::<_, ApiError>(Response::json_status(
                    StatusCode::CREATED,
                    json!({
                        "id": "folder_1",
                        "name": body.get("name").and_then(Value::as_str).unwrap_or_default(),
                    }),
                ))
            }
        }
    };

    test.start(|table| {
        let mut folders = table.group("/folders");
        // `RequireAdminOrRecordAuth("users")`: any record token.
        folders.get("", list).with_auth(RouteAuth::Optional);
        folders.post("", create).with_auth(RouteAuth::Optional);
    })
    .await;

    // List requires an auth record (admin or user).
    let reply = test.get("/folders").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        "The request requires valid record authorization token."
    );

    let token = test
        .login("users", "rt016@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test.get_as("/folders", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "items": [] }));

    // Create requires a superuser: a record user is forbidden.
    let reply = test
        .post_json_as("/folders", json!({ "name": "inbox" }), &token)
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.json()["message"],
        "The authorized record is not allowed to perform this action."
    );
    assert!(access_log.lock().expect("folder access log").is_empty());

    let superuser = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/folders", json!({ "name": "inbox" }), &superuser)
        .await;
    assert_eq!(reply.status, StatusCode::CREATED, "body: {}", reply.text());
    assert_eq!(reply.json()["name"], "inbox");
    assert_eq!(
        access_log.lock().expect("folder access log").as_slice(),
        ["POST /folders"]
    );

    test.shutdown().await;
}
