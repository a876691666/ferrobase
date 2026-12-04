//! rte-002 — gate realtime subscriptions by auth.
//!
//! source: pockethost/pockethost
//!         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_live.go#L68-L90
//!         (MIT, f23384696449805a966f1d8c9761d131934c296a)
//!         api_generation: v0.23+
//! go: `OnRealtimeSubscribeRequest` rejects the privileged live-stats topics for
//!     anyone who is not a superuser, and otherwise lets the default apply the
//!     submitted list:
//!
//!     app.OnRealtimeSubscribeRequest().BindFunc(func(e *core.RealtimeSubscribeRequestEvent) error {
//!         wantsPlatform := slices.Contains(e.Subscriptions, livePlatformTopic)
//!         if !wantsPlatform {
//!             return e.Next()
//!         }
//!         if !e.HasSuperuserAuth() {
//!             return apis.NewForbiddenError("Superuser required for live platform stats", nil)
//!         }
//!         if err := e.Next(); err != nil {
//!             return err
//!         }
//!         ...
//!     })
//!
//! unsupported: `RealtimeSubscribeEvent` has no `HasSuperuserAuth()` equivalent:
//!     unlike PocketBase's event it does not embed the request's auth identity
//!     (only `client_id`, `subscriptions` and the `e.Request` snapshot). The
//!     drop-in substitute used here reads the `Authorization` header from the
//!     request snapshot and treats its presence as the "authenticated" signal;
//!     a real deployment would validate it in its own middleware. The 403
//!     envelope itself **is** parity: a typed `Error::api(403, ...)` is rendered
//!     verbatim, exactly like `apis.NewForbiddenError`.
//!
//! rust: the hook can also *replace* `event.subscriptions` before `next()`, and
//!     a handler that returns without `next()` leaves the client's current
//!     subscriptions untouched and answers Go's unwritten `200 OK`.

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RealtimeSubscribeEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_testkit::SseClient;
use serde_json::json;

use super::boot_with_app;
use super::{login_token, register_user, start_server, wait_until};

/// One subscribe-hook observation.
#[derive(Debug, Clone)]
struct SubscribeSeen {
    client_id: String,
    subscriptions: Vec<String>,
    authorization: Option<String>,
}

// id: rte-002
/// Gates and rewrites the subscriptions a realtime client asks for.
struct SubscribeHook {
    seen: Arc<Mutex<Vec<SubscribeSeen>>>,
}

#[ferrobase_hook_derive::hook(module = "realtime", RealtimeSubscribe, tags = ["subscribe"])]
impl Hook<RealtimeSubscribeEvent> for SubscribeHook {
    async fn call(&self, ctx: &mut Ctx<'_, RealtimeSubscribeEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let authorization = event
            .request
            .as_ref()
            .and_then(|request| request.header("authorization").map(str::to_owned));
        self.seen
            .lock()
            .expect("subscribe log")
            .push(SubscribeSeen {
                client_id: event.client_id.clone(),
                subscriptions: event.subscriptions.clone(),
                authorization: authorization.clone(),
            });

        // Returning without `next()` stops the chain: PocketBase's
        // apply-subscriptions default never runs and the endpoint
        // answers the unwritten empty `200 OK`.
        if event.subscriptions.iter().any(|topic| topic == "skip/me") {
            return Ok(());
        }

        // PocketBase's `e.HasSuperuserAuth()` gate (see the header
        // comment for the documented substitute).
        if event
            .subscriptions
            .iter()
            .any(|topic| topic == "live/platform")
            && authorization.is_none()
        {
            // No trailing period here: `sentenize` adds it when the
            // envelope is rendered, so the wire message keeps the period
            // asserted below.
            return Err(Error::api(
                403,
                "Superuser required for live platform stats",
                json!({}),
            ));
        }

        // Applying the submitted list is the chain's terminal default.
        ctx.next().await
    }
}

#[tokio::test]
async fn rte_002_subscribe_hook_gates_and_rewrites_realtime_subscriptions() {
    let seen: Arc<Mutex<Vec<SubscribeSeen>>> = Arc::default();
    let hook_seen = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        subscribe_hook_with_instance_realtime_subscribe(
            app.hooks_mut(),
            SubscribeHook { seen: hook_seen },
        );
    })
    .await;

    // A real token: the router rejects an unknown `Authorization` value before
    // the route action (`rejectUnknownToken`), so the "authenticated" branch
    // needs a token the global middleware resolves.
    register_user(&app, "realtime-gate@corpus.local").await;
    let auth_token = login_token(&app, "realtime-gate@corpus.local").await;

    let server = start_server(&app).await;
    // `connect` consumes the `PB_CONNECT` frame, so the client id and the
    // connect event come from the stream itself.
    let sse = SseClient::connect(&server)
        .await
        .expect("open the pb-corpus realtime stream");
    let client_id = sse.client_id().to_owned();

    // 1. Privileged topic without auth: PocketBase's exact 403 envelope.
    let reply = sse
        .subscribe(&["live/platform"])
        .await
        .expect("submit the unauthenticated subscribe");
    assert_eq!(reply.status, 403, "subscribe response: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({
            "status": 403,
            "message": "Superuser required for live platform stats.",
            "data": {},
        }),
        "a typed hook error is rendered verbatim, like e.ForbiddenError"
    );

    let broker = app.app().realtime_broker();
    let client = broker.client_by_id(&client_id).expect("registered client");
    assert_eq!(
        client.subscription_count(),
        0,
        "a rejected subscribe must not apply the list"
    );

    // 2. Authenticated: the default applies the submitted list unchanged.
    let reply = sse
        .subscribe_with_token(&["users/keep", "live/platform"], Some(&auth_token))
        .await
        .expect("submit the authenticated subscribe");
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());
    let mut applied: Vec<String> = client.subscriptions().into_keys().collect();
    applied.sort();
    assert_eq!(applied, ["live/platform", "users/keep"]);

    // 3. A handler that stops the chain leaves the existing list untouched and
    //    answers the unwritten empty 200 (PocketBase's `e.Next()` skip path).
    //    The client is authenticated now, so the request must carry the same
    //    token: PocketBase checks the auth transition *before* the subscribe
    //    event exists (`apis/realtime.go`, `isSameAuth`), and an auth -> guest
    //    switch is the only forbidden one.
    let reply = sse
        .subscribe_with_token(&["skip/me", "users/new"], Some(&auth_token))
        .await
        .expect("submit the skipped subscribe");
    assert_eq!(reply.status, 200, "body: {}", reply.text());
    assert!(
        reply.body.is_empty(),
        "the stopped chain writes no body, got {:?}",
        reply.text()
    );
    let mut still_applied: Vec<String> = client.subscriptions().into_keys().collect();
    still_applied.sort();
    assert_eq!(
        still_applied,
        ["live/platform", "users/keep"],
        "the submitted list must not replace the existing subscriptions"
    );

    // 4. An auth -> guest downgrade is PocketBase's one forbidden transition:
    //    `clientAuth != nil && !isSameAuth(clientAuth, e.Auth)` answers the
    //    exact 403 envelope before the subscribe event is built, so the hook
    //    never observes this request.
    let reply = sse
        .subscribe(&["users/guest"])
        .await
        .expect("submit the downgraded subscribe");
    assert_eq!(reply.status, 403, "subscribe response: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({
            "status": 403,
            "message": "The current and the previous request authorization don't match.",
            "data": {},
        }),
        "an auth downgrade is rejected with PocketBase's exact envelope"
    );
    let mut after_downgrade: Vec<String> = client.subscriptions().into_keys().collect();
    after_downgrade.sort();
    assert_eq!(
        after_downgrade,
        ["live/platform", "users/keep"],
        "a rejected auth transition must not touch the subscriptions"
    );

    // Three observed requests: the gate, the applied list and the skipped one.
    // The auth-mismatch rejection happens before the hook, so it adds no entry.
    wait_until(|| seen.lock().expect("subscribe log").len() == 3).await;
    let seen = seen.lock().expect("subscribe log").clone();
    assert!(seen.iter().all(|entry| entry.client_id == client_id));
    assert_eq!(
        seen[0].subscriptions,
        vec!["live/platform".to_owned()],
        "the hook sees the submitted list before it is applied"
    );
    assert_eq!(seen[0].authorization, None);
    assert_eq!(seen[1].authorization.as_deref(), Some(auth_token.as_str()));
    assert!(
        seen[2].subscriptions.contains(&"skip/me".to_owned()),
        "the hook runs for the skipped update too"
    );

    sse.close().await;
    server.shutdown().await;
}
