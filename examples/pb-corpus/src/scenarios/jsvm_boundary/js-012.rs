// id: js-012
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/telemetry.pb.js#L13-L23
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). The hook file registers
//     a periodic telemetry job with `cronAdd` and a superuser-only status route
//     with `routerAdd(..., $apis.requireSuperuserAuth())` that reports the last
//     telemetry snapshot.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `cronAdd` → `App::cron().add`; `routerAdd(method, path, handler, $apis
// .requireSuperuserAuth())` → `RouteTable` route + `RouteAuth::Superuser`. The
// job's closure publishes the snapshot the route reads, so the assertion covers
// the registry, one real firing, and both sides of the auth guard.

use std::sync::Mutex;

use super::*;

/// The latest telemetry snapshot (the JS job's module-level state).
static SNAPSHOT: Mutex<Option<String>> = Mutex::new(None);

/// `GET /api/telemetry/ping`: report the last snapshot.
async fn telemetry_ping(_context: RouteContext) -> Result<Response, ApiError> {
    let snapshot = SNAPSHOT.lock().expect("snapshot lock").clone();
    Ok(Response::json(json!({ "snapshot": snapshot })))
}

#[tokio::test]
async fn js_012_cron_telemetry_and_superuser_ping_route() {
    let mut test = RouteTest::boot().await;
    seed_superuser(test.test_app()).await;

    // `cronAdd("telemetry", "*/5 * * * *", fn)`.
    test.app()
        .cron()
        .add("js012_telemetry", "*/5 * * * *", || async {
            *SNAPSHOT.lock().expect("snapshot lock") = Some("2026-01-01T00:00:00Z".to_owned());
        })
        .expect("the telemetry job registers");
    assert_eq!(
        test.app()
            .cron()
            .get("js012_telemetry")
            .expect("job registered")
            .expression(),
        "*/5 * * * *"
    );

    test.start(|table| {
        table
            .get("/api/telemetry/ping", telemetry_ping)
            .with_auth(RouteAuth::Superuser);
    })
    .await;

    // The route reports before the job ever fired, then the job's own tick
    // publishes the snapshot (one firing, like PocketBase's cron).
    let token = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test.get_as("/api/telemetry/ping", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["snapshot"], Value::Null);

    test.app()
        .cron()
        .run_now("js012_telemetry")
        .expect("registered job")
        .run()
        .await;

    let reply = test.get_as("/api/telemetry/ping", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["snapshot"], json!("2026-01-01T00:00:00Z"));

    // `$apis.requireSuperuserAuth()`: anonymous is refused before the handler.
    let reply = test.get("/api/telemetry/ping").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        json!("The request requires valid record authorization token.")
    );

    test.shutdown().await;
}
