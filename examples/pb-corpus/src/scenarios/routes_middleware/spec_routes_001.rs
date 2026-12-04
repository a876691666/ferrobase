// id: spec-lifecycle-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/serve.go#L221
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/serve.go:221 (`OnServe().Trigger(&core.ServeEvent{...})` runs
//         after `net.Listen` succeeded and before `e.Router.ServeHTTP` blocks).
//
// design intent (from the PocketBase source): `OnServe` is the single startup
// seam an extension gets between "the TCP port is already accepting" and "the
// blocking serve call starts". Its `ServeEvent` carries the live router and the
// bound `*http.Server`, so a plugin mounts its own `GET /api/hello` there and
// can read the real address (`e.Server.Addr`) — which matters for ephemeral
// ports and for anything that renders the address into a banner.
//
// Ferrobase mapping: `ServerBuilder::on_serve` replaces the hook. The event is
// synchronous and runs **after** the listener is bound and **before** the
// router is frozen, so `event.route_table()` is still mutable and the route
// added there inherits every global layer (CORS, security headers, auth, rate
// limit, body limits). The bound address is `event.local_addr()` (the
// `listener` field is the concrete `TcpListener`), and `event.app()` upgrades
// PocketBase's `e.App` weak handle.
//
// deferred: PocketBase's `ServeEvent.Server` is a mutable `*http.Server` whose
// `Addr`/`Handler`/`BaseContext` a hook may rewrite; Ferrobase exposes the same
// information read-only through `local_addr()`/`listener`/`routes`. There is no
// supported way to swap the router or the accept loop from a hook.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_api::server::ServeEvent;

use super::*;

/// What the hook observed while it ran: bound address, listener presence and
/// `e.App` presence.
type Observation = (SocketAddr, bool, bool);

// id: spec-lifecycle-003
#[tokio::test]
async fn spec_lifecycle_003_on_serve_registers_a_route_after_the_listener_is_bound() {
    let mut test = RouteTest::boot().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let observed: Arc<Mutex<Option<Observation>>> = Arc::new(Mutex::new(None));

    let hook_calls = Arc::clone(&calls);
    let hook_observed = Arc::clone(&observed);
    test.start_with(move |builder| {
        builder.on_serve(move |event: &mut ServeEvent<'_>| {
            hook_calls.fetch_add(1, Ordering::SeqCst);
            let addr = event
                .local_addr()
                .expect("the listener is bound before OnServe runs");
            *hook_observed.lock().expect("observation slot") =
                Some((addr, event.listener.is_some(), event.app().is_some()));
            event.route_table().get("/api/hello", || async {
                Response::json(json!({"msg": "ok"}))
            });
            Ok(())
        });
    })
    .await;

    // The hook observed the already-bound address: it must be the very socket
    // the scenario's client reaches. (`e.Server.Addr` on the Go side.)
    let (hook_addr, listener_present, app_present) = observed
        .lock()
        .expect("observation slot")
        .take()
        .expect("OnServe must run exactly once during startup");
    assert!(
        listener_present,
        "e.Server equivalent must be bound at OnServe"
    );
    assert!(app_present, "e.App equivalent must be reachable at OnServe");
    assert_eq!(
        format!("http://{hook_addr}"),
        test.base_url(),
        "OnServe must see the real bound address, not a placeholder"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "OnServe fires exactly once per serve"
    );

    // The route registered from the hook is live and served through the full
    // middleware chain.
    let reply = test.get("/api/hello").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("application/json"),
        "the JSON response helper sets the PocketBase content type"
    );
    assert_eq!(reply.json(), json!({"msg": "ok"}));

    // A route added at OnServe is an ordinary route: unknown methods get the
    // router 404, not a 405.
    let reply = test
        .send(Method::POST, "/api/hello", Some(json!({})), &[])
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.json()["message"],
        "The requested resource wasn't found."
    );

    test.shutdown().await;
}
