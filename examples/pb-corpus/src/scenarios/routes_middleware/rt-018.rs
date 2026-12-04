//! rt-018 — edge heartbeat routes plus a stale-instance cron (pockethost).
//!
//! source: pockethost/pockethost
//!         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_edges.go#L25-L40
//!         (MIT, f23384696449805a966f1d8c9761d131934c296a)
//! go: `registerEdgeRoutes` mounts `POST /api/edge/heartbeat` and
//!     `POST /api/mirror` (the latter also binds `apis.Gzip()`), plus
//!     `POST /api/instances/runtime/reset`, all behind
//!     `apis.RequireSuperuserAuth()`; it also registers the `edges-stale` cron
//!     (`* * * * *`) that marks stale edges.
//!
//! Mapping: the routes are `RouteTable::post(...).with_auth(
//! RouteAuth::Superuser)` and the job is `app.cron().add("edges-stale", "* * * *
//! *", ...)`. `apis.Gzip()` has no per-route equivalent in Ferrobase (the
//! response is tiny and already plain JSON), so the scenario asserts the auth
//! and JSON contract only.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

// id: rt-018
#[tokio::test]
async fn rt_018_edge_heartbeat_routes_and_stale_cron() {
    let mut test = RouteTest::boot().await;
    seed_superuser(test.test_app()).await;

    let idle_instances = Arc::new(AtomicUsize::new(7));
    let cron_runs = Arc::new(AtomicUsize::new(0));

    let reset_counter = Arc::clone(&idle_instances);
    let reset = move |_context: RouteContext| {
        let reset_counter = Arc::clone(&reset_counter);
        async move {
            let reset = reset_counter.swap(0, Ordering::SeqCst);
            Ok::<_, ApiError>(Response::json(json!({ "ok": true, "reset": reset })))
        }
    };
    let heartbeat = |_context: RouteContext| async move {
        Ok::<_, ApiError>(Response::json(json!({ "ok": true })))
    };
    let mirror = |_context: RouteContext| async move {
        Ok::<_, ApiError>(Response::json(json!({ "ok": true })))
    };

    // `e.App.Cron().MustAdd("edges-stale", "* * * * *", fn)`.
    let runs = Arc::clone(&cron_runs);
    test.app()
        .cron()
        .add("edges-stale", "* * * * *", move || {
            let runs = Arc::clone(&runs);
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
            }
        })
        .expect("register the edges-stale cron job");

    test.start(|table| {
        table
            .post("/api/edge/heartbeat", heartbeat)
            .with_auth(RouteAuth::Superuser);
        table
            .post("/api/mirror", mirror)
            .with_auth(RouteAuth::Superuser);
        table
            .post("/api/instances/runtime/reset", reset)
            .with_auth(RouteAuth::Superuser);
    })
    .await;

    // Guests 401, record users 403, superusers pass.
    let reply = test.post_json("/api/edge/heartbeat", json!({})).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt018",
        "rt018@corpus.local",
    )
    .await;
    let token = test
        .login("accounts", "rt018@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/api/edge/heartbeat", json!({}), &token)
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    let superuser = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    for path in ["/api/edge/heartbeat", "/api/mirror"] {
        let reply = test.post_json_as(path, json!({}), &superuser).await;
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "path {path}: {}",
            reply.text()
        );
        assert_eq!(reply.json(), json!({ "ok": true }));
    }

    let reply = test
        .post_json_as("/api/instances/runtime/reset", json!({}), &superuser)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "ok": true, "reset": 7 }));
    assert_eq!(idle_instances.load(Ordering::SeqCst), 0);

    // The cron job is registered with the extension's expression and runs.
    let job = test
        .app()
        .cron()
        .get("edges-stale")
        .expect("edges-stale job is registered");
    assert_eq!(job.expression(), "* * * * *");
    job.future().await;
    assert_eq!(cron_runs.load(Ordering::SeqCst), 1);

    test.shutdown().await;
}
