// id: mail-003
// source: pockethost/pockethost https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_live.go#L122-L132 (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go: `serve` refreshes the live platform counters once, registers
//     `e.App.Cron().MustAdd("live-view-stats", "* * * * *", refresh)`, and binds
//     `POST /api/admin/live/platform/refresh` with `apis.RequireSuperuserAuth()`
//     returning `re.JSON(200, platform)`.
//     Forward mapping: `Cron().MustAdd` -> `Scheduler::add` (the error is
//     returned instead of panicking), the superuser binding ->
//     `RouteTable::post(...).with_auth(RouteAuth::Superuser)`, `re.JSON` ->
//     `server::Response::json`.
//
// The observable contract has four parts, all asserted below:
//   1. the per-minute job is registered with its expression and fires,
//   2. the admin route is mounted next to the built-in API,
//   3. an unauthenticated POST is refused by the route auth before the handler
//      runs (PocketBase's `RequireSuperuserAuth` 401 envelope),
//   4. a real superuser token obtained from
//      `/api/collections/_superusers/auth-with-password` passes the same guard
//      and gets the refreshed JSON.
//
// The route is mounted on the real host lifecycle (`ServerBuilder`) and every
// request travels through the production middleware stack, including the global
// auth-token loader.

use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_api::ApiError;
use ferrobase_api::server::{Response, RouteAuth, RouteContext, ServerBuilder};
use http::{HeaderMap, Method, StatusCode};
use serde_json::json;

use crate::boot;
use crate::scenarios::mailer_cron::{auth_headers, login_over_http, seed_superuser};

/// Refreshes recorded by both entry points: the cron job and the route.
static REFRESHES: AtomicUsize = AtomicUsize::new(0);

/// The shared refresh body (`l.refresh(e.App)` in the Go source).
fn refresh_now() {
    REFRESHES.fetch_add(1, Ordering::SeqCst);
}

/// `POST /api/admin/live/platform/refresh`: refresh and return the counters.
async fn refresh_route(_context: RouteContext) -> Result<Response, ApiError> {
    refresh_now();
    Ok(Response::json(json!({
        "refreshes": REFRESHES.load(Ordering::SeqCst),
    })))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_003() {
    let app = boot().await;
    seed_superuser(&app).await;

    // `e.App.Cron().MustAdd("live-view-stats", "* * * * *", fn)`.
    app.app()
        .cron()
        .add("live-view-stats", "* * * * *", || async { refresh_now() })
        .expect("MustAdd equivalent registers the per-minute job");
    let job = app
        .app()
        .cron()
        .get("live-view-stats")
        .expect("the live-stats job is registered");
    assert_eq!(job.expression(), "* * * * *");

    // The per-minute tick refreshes the counters.
    app.app()
        .cron()
        .run_now("live-view-stats")
        .expect("registered job")
        .run()
        .await;
    assert_eq!(REFRESHES.load(Ordering::SeqCst), 1);

    // The admin route is mounted on the real server lifecycle.
    let mut builder = ServerBuilder::new(app.app_arc());
    builder.bind_addr(
        "127.0.0.1:0"
            .parse::<std::net::SocketAddr>()
            .expect("loopback address"),
    );
    builder
        .route_table()
        .post("/api/admin/live/platform/refresh", refresh_route)
        .with_auth(RouteAuth::Superuser);

    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
    builder.on_serve(move |event| {
        let _ = addr_tx.send(event.local_addr());
        Ok(())
    });
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        builder
            .serve_with_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
    });
    let addr = addr_rx
        .await
        .expect("OnServe runs")
        .expect("the listener is bound before OnServe");
    let base_url = format!("http://{addr}");
    let path = "/api/admin/live/platform/refresh";

    // Unauthenticated: the route policy refuses before the handler.
    let reply =
        ferrobase_testkit::request(&base_url, Method::POST, path, None, HeaderMap::new()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        "The request requires valid record authorization token."
    );
    assert_eq!(
        REFRESHES.load(Ordering::SeqCst),
        1,
        "the superuser guard runs before the handler"
    );

    // A real superuser token from the real auth endpoint passes the guard.
    let token = login_over_http(&base_url).await;
    let reply =
        ferrobase_testkit::request(&base_url, Method::POST, path, None, auth_headers(&token)).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "authorized response: {}",
        reply.text()
    );
    assert_eq!(reply.json()["refreshes"], 2);
    assert_eq!(
        REFRESHES.load(Ordering::SeqCst),
        2,
        "the authorized request ran the handler exactly once"
    );

    let _ = shutdown_tx.send(());
    server
        .await
        .expect("the server task finishes")
        .expect("graceful shutdown");
}
