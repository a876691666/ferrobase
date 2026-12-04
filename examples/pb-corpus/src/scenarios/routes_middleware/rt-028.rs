//! rt-028 — require a scan-devices permission on routes (UpSnap).
//!
//! source: seriousm4x/UpSnap
//!         https://github.com/seriousm4x/UpSnap (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
//!         backend/pb/middlewares.go#L20-L43
//! go: `RequireScanDevicesPermission()` lets superusers through, returns 401
//!     "The request requires superuser or record authorization token to be set."
//!     when `e.Auth` is nil, and otherwise requires a `permissions` row with
//!     `user.id = {:userId} && create = true`; without it the response is 403
//!     "You are not allowed to perform this request.".
//!
//! Mapping: `hook.Handler` middleware → `RouteAuth::Optional` plus the explicit
//! handler check (so the superuser bypass and the middleware's own 401 message
//! survive); `dbx.Params` → the bound SQL parameters.

use super::*;

async fn scan_devices(context: RouteContext) -> Result<Response, ApiError> {
    if let Some(auth) = context.auth() {
        if auth.record.is_superuser() {
            return Ok(Response::json(json!({ "scanned": true })));
        }

        // `"user.id = {:userId} && create = true"`
        let permission = find_first_string(
            context.app(),
            "SELECT `id` FROM `permissions` WHERE `user` = ?1 AND `create` = 1 LIMIT 1",
            &auth.record.id,
        )
        .await;
        if permission.is_none() {
            return Err(ApiError::forbidden(
                "You are not allowed to perform this request.",
            ));
        }
        return Ok(Response::json(
            json!({ "scanned": true, "user": auth.record.id }),
        ));
    }

    Err(ApiError::unauthorized(
        "The request requires superuser or record authorization token to be set.",
    ))
}

// id: rt-028
#[tokio::test]
async fn rt_028_scan_devices_permission() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt028_allowed",
        "rt028-allowed@corpus.local",
    )
    .await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt028_denied",
        "rt028-denied@corpus.local",
    )
    .await;
    seed_superuser(test.test_app()).await;

    create_base(
        test.test_app(),
        "permissions",
        vec![Field::text("user"), Field::bool("create")],
    )
    .await;
    test.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `permissions` (`id`, `user`, `create`) VALUES (?1, ?2, ?3)",
                ["perm_rt028", "usr_rt028_allowed", "1"],
            )?;
            Ok(())
        })
        .await
        .expect("seed the scan permission row");

    test.start(|table| {
        table
            .post("/api/devices/scan", scan_devices)
            .with_auth(RouteAuth::Optional);
    })
    .await;

    let reply = test.post_json("/api/devices/scan", json!({})).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        "The request requires superuser or record authorization token to be set."
    );

    let denied = test
        .login("accounts", "rt028-denied@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/api/devices/scan", json!({}), &denied)
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.json()["message"],
        "You are not allowed to perform this request."
    );

    let allowed = test
        .login("accounts", "rt028-allowed@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/api/devices/scan", json!({}), &allowed)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["scanned"], true);

    let superuser = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/api/devices/scan", json!({}), &superuser)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "scanned": true }));

    test.shutdown().await;
}
