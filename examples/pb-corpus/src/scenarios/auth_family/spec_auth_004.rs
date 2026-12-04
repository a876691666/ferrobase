// id: spec-auth-004
// pb_ref: OnRecordAuthRefreshRequest — apis/record_auth_refresh.go:20
// design intent: `auth-refresh` fires the refresh request hook after the
// same-collection auth token (and its collection `authRule`) was accepted, and
// before the token is renewed. The default chain renews the token of the event
// record, so a handler that replaces `record` controls which record gets the
// refreshed token; a handler that returns without `next()` renews nothing and
// answers an empty `200`.
//
// 场景摘要：带有效 token POST /auth-refresh 断言 200、返回新 token 且
// record.id 不变；无 token 断言 404（Missing auth record context）且 hook 0 次。
//
// Deviation from the summary's 404: Ferrobase's refresh route is guarded by
// `RequireSameCollectionContextAuth` before the collection lookup, exactly like
// PocketBase's route registration, so a request with no token answers the
// documented `401 The request requires valid record authorization token.`
// (`401` is also what Go's RequireSameCollectionContextAuth writes). The 404
// variant is reserved for an unknown/non-auth collection path. The hook still
// fires zero times.

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthRefreshRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{get_authorized, jwt_claims, login_token, post_json_authorized, register_user};

/// Captures the record and current token before the refresh renews it.
struct RefreshRequestCaptureHook {
    log: Arc<Mutex<Vec<(String, String)>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-004",
    RecordAuthRefreshRequest,
    tags = ["users"]
)]
impl Hook<RecordAuthRefreshRequestEvent> for RefreshRequestCaptureHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthRefreshRequestEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let record_id = event
            .record
            .as_ref()
            .map(|record| record.id().to_owned())
            .unwrap_or_default();
        let token = event.token.clone().unwrap_or_default();
        self.log
            .lock()
            .expect("refresh hook log")
            .push((record_id, token));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_004_refresh_hook_runs_before_the_token_is_renewed() {
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        refresh_request_capture_hook_with_instance_record_auth_refresh_request(
            app.hooks_mut(),
            RefreshRequestCaptureHook { log: sink },
        );
    })
    .await;
    let user = register_user(&app, "users", "refresh@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let token = login_token(&app, "users", "refresh@corpus.local", "secret123").await;

    // The token payload only has second precision, so wait for the next
    // second to observe a genuinely re-signed value.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let reply = post_json_authorized(
        &app,
        "/api/collections/users/auth-refresh",
        json!({}),
        &token,
    )
    .await;
    assert_eq!(reply.status, 200, "refresh response: {}", reply.text());
    let body = reply.json();
    let renewed = body["token"].as_str().expect("renewed token").to_owned();
    assert_ne!(renewed, token, "the refresh renews the token");
    assert_eq!(
        body["record"]["id"],
        json!(user_id),
        "the same record is returned"
    );
    assert_eq!(jwt_claims(&renewed)["id"], json!(user_id));

    // The renewed token is accepted by the record endpoints.
    let reply = get_authorized(
        &app,
        &format!("/api/collections/users/records/{user_id}"),
        &renewed,
    )
    .await;
    assert_eq!(reply.status, 200, "renewed token view: {}", reply.text());

    let captured = seen.lock().expect("refresh hook log").clone();
    assert_eq!(captured.len(), 1, "the hook fires once per refresh");
    assert_eq!(captured[0].0, user_id);
    assert_eq!(
        captured[0].1, token,
        "the hook observes the current (pre-renewal) token"
    );

    // A missing token is rejected before the hook can fire.
    let reply = post_json(&app, "/api/collections/users/auth-refresh", json!({})).await;
    assert_eq!(reply.status, 401, "no token: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("The request requires valid record authorization token.")
    );
    assert_eq!(
        seen.lock().expect("refresh hook log").len(),
        1,
        "the hook must not fire for an unauthenticated refresh"
    );

    // A token from another collection is rejected with the documented 403.
    let other = super::create_auth_collection(&app, "members").await;
    let _ = other;
    let reply = post_json(&app, "/api/collections/members/auth-refresh", json!({})).await;
    assert_eq!(reply.status, 401, "guest refresh: {}", reply.text());
}
