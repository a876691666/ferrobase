//! rt-038 — public stats/versions routes with an hourly cron (pockethost).
//!
//! source: pockethost/pockethost
//!         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_public.go#L22-L43
//!         (MIT, f23384696449805a966f1d8c9761d131934c296a)
//! go: `registerPublicRoutes` mounts `GET /api/versions` and `GET /stats.json`
//!     (serving the cached public stats, refreshing them on a miss) and
//!     registers the `public-stats` cron with `"0 * * * *"` to refresh the
//!     snapshot every hour.
//!
//! Mapping: the routes are `RouteTable::get`; the cron is
//! `app.cron().add("public-stats", "0 * * * *", ...)`. The scenario runs the job
//! deterministically through the scheduler and asserts the route serves the
//! refreshed snapshot.

use std::sync::Mutex;

use super::*;

// id: rt-038
#[tokio::test]
async fn rt_038_public_stats_and_versions_with_hourly_cron() {
    let mut test = RouteTest::boot().await;
    let stats: Arc<Mutex<Value>> = Arc::new(Mutex::new(json!({ "instances": 0 })));

    let stats_route = {
        let stats = Arc::clone(&stats);
        move |_context: RouteContext| {
            let stats = Arc::clone(&stats);
            async move {
                let snapshot = stats.lock().expect("public stats").clone();
                Ok::<_, ApiError>(Response::json(snapshot))
            }
        }
    };
    let versions_route = |_context: RouteContext| async move {
        Ok::<_, ApiError>(Response::json(json!({
            "versions": ["0.42.3", "0.43.0"],
        })))
    };

    // `e.App.Cron().MustAdd("public-stats", "0 * * * *", refreshPublicStats)`
    let cron_stats = Arc::clone(&stats);
    test.app()
        .cron()
        .add("public-stats", "0 * * * *", move || {
            let stats = Arc::clone(&cron_stats);
            async move {
                *stats.lock().expect("public stats") = json!({ "instances": 42 });
            }
        })
        .expect("register the public-stats cron job");

    test.start(|table| {
        table.get("/api/versions", versions_route);
        table.get("/stats.json", stats_route);
    })
    .await;

    // Both routes are public (no auth binding, no token sent).
    let reply = test.get("/api/versions").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["versions"][0], "0.42.3");

    let reply = test.get("/stats.json").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "instances": 0 }));

    // The hourly job is registered with the PocketBase expression and running it
    // refreshes the snapshot the route serves.
    let job = test
        .app()
        .cron()
        .get("public-stats")
        .expect("public-stats job is registered");
    assert_eq!(job.expression(), "0 * * * *");
    job.future().await;

    let reply = test.get("/stats.json").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "instances": 42 }));

    test.shutdown().await;
}
