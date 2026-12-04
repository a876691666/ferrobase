//! rt-001 — a custom permission check on device routes (UpSnap).
//!
//! source: seriousm4x/UpSnap
//!         https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/middlewares.go#L46-L70
//!         (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
//! go: `RequireUpSnapPermission()` is a route middleware: superusers pass; a
//!     missing `e.Auth` is 401 "The request requires superuser or record
//!     authorization token to be set."; a record user must own a `permissions`
//!     row matching `user.id` and the `{id}` path value on `power`, otherwise
//!     403 "You are not allowed to perform this request.". On success
//!     `e.Next()` runs the handler.
//!
//! Mapping: the middleware becomes `RouteAuth::Optional` plus an explicit check
//! in the handler. `RouteAuth::Record` would reject the request before the
//! handler could distinguish the superuser bypass or render the middleware's own
//! 401 message, so the handler owns the decision (same observable statuses and
//! messages). The relation filter is ported to SQL against the same records.

use super::*;

/// The middleware + handler pair, collapsed into one handler.
async fn wake_device(context: RouteContext) -> Result<Response, ApiError> {
    let device_id = context.param("id")?.to_owned();

    if let Some(auth) = context.auth() {
        // `if e.HasSuperuserAuth() { return e.Next() }`
        if auth.record.is_superuser() {
            return Ok(Response::json(json!({ "woken": device_id })));
        }

        // `FindFirstRecordByFilter("permissions", "user.id = {:userId} && power.id ?= {:deviceId}")`
        let permission = find_first_string_with(
            context.app(),
            "SELECT `id` FROM `permissions` WHERE `user` = ?1 AND `power` = ?2 LIMIT 1",
            &auth.record.id,
            &device_id,
        )
        .await;
        if permission.is_none() {
            return Err(ApiError::forbidden(
                "You are not allowed to perform this request.",
            ));
        }
        return Ok(Response::json(json!({
            "woken": device_id,
            "user": auth.record.id,
        })));
    }

    Err(ApiError::unauthorized(
        "The request requires superuser or record authorization token to be set.",
    ))
}

// id: rt-001
#[tokio::test]
async fn rt_001_require_device_permission_on_wake_route() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt001_allowed",
        "rt001-allowed@corpus.local",
    )
    .await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt001_denied",
        "rt001-denied@corpus.local",
    )
    .await;
    seed_superuser(test.test_app()).await;

    create_base(
        test.test_app(),
        "permissions",
        vec![Field::text("user"), Field::text("power")],
    )
    .await;
    test.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `permissions` (`id`, `user`, `power`) VALUES (?1, ?2, ?3)",
                ["perm_rt001", "usr_rt001_allowed", "device-1"],
            )?;
            Ok(())
        })
        .await
        .expect("seed the device permission row");

    test.start(|table| {
        table
            .post("/api/devices/{id}/wake", wake_device)
            .with_auth(RouteAuth::Optional);
    })
    .await;

    // No token: the middleware's 401 message (not RouteAuth's generic one).
    let reply = test
        .post_json("/api/devices/device-1/wake", json!({}))
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        "The request requires superuser or record authorization token to be set."
    );

    // A record without the matching permission row is forbidden.
    let denied = test
        .login("accounts", "rt001-denied@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/api/devices/device-1/wake", json!({}), &denied)
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.json()["message"],
        "You are not allowed to perform this request."
    );

    // The record with the `power` permission passes.
    let allowed = test
        .login("accounts", "rt001-allowed@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/api/devices/device-1/wake", json!({}), &allowed)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["woken"], "device-1");
    assert_eq!(reply.json()["user"], "usr_rt001_allowed");

    // Superusers bypass the permission lookup.
    let superuser = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/api/devices/device-2/wake", json!({}), &superuser)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["woken"], "device-2");

    test.shutdown().await;
}
