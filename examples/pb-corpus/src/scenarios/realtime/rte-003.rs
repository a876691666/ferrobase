//! rte-003 — the realtime connect event carries the client and its request.
//!
//! source: pocketbase/pocketbase
//!         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/realtime.go#L67-L78
//!         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//!         api_generation: v0.23+
//! go: the connect handler fills the event before triggering the hook:
//!
//!     connectEvent := new(core.RealtimeConnectRequestEvent)
//!     connectEvent.RequestEvent = e
//!     connectEvent.IdleTimeout = 5 * time.Minute
//!     connectEvent.MaxTimeout = 30 * time.Minute
//!     connectEvent.Client = subscriptions.NewDefaultClient()
//!
//!     // could be used as an optional cross-reference check in other API endpoints
//!     connectEvent.Client.Set(RealtimeClientIPKey, e.RealIP())
//!
//!     return e.App.OnRealtimeConnectRequest().Trigger(connectEvent, func(...) error {
//!         ce.App.SubscriptionsBroker().Register(ce.Client)
//!
//! unsupported: `RealtimeConnectEvent` has no `idle_timeout`/`max_timeout`
//!     fields (PocketBase's `IdleTimeout`/`MaxTimeout`). Ferrobase fixes them as
//!     `ferrobase_realtime::ClientSession::defaults()` (5 min idle / 30 min max)
//!     and does not expose them on the event; the connected client's IP is on
//!     the request snapshot (`event.request.remote_ip()`), not on the client.
//!
//! rust: the event exposes `client_id`, `subscriptions` (mutable, applied at
//!     `next()`) and the request snapshot (`e.Request`). The scenario also
//!     exercises the opaque response slot (`e.Written()`): a handler that
//!     answers the connect request itself wins over the register-and-stream
//!     default. That precedence is a Ferrobase extension — PocketBase never
//!     checks `e.Written()` in `apis/realtime.go` and would append the SSE
//!     default to whatever the handler wrote.

use std::sync::{Arc, Mutex};

use ferrobase_api::HookResponseExt;
use http::StatusCode;

use super::start_server;

/// What the hook observed on the connect event.
#[derive(Debug, Clone)]
struct ObservedConnect {
    client_id: String,
    subscriptions: Vec<String>,
    method: String,
    path: String,
    remote_ip: String,
}

// id: rte-003
#[tokio::test]
async fn rte_003_connect_event_exposes_client_request_and_response_slot() {
    let seen: Arc<Mutex<Option<ObservedConnect>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_realtime_connect.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                let request = event.request.as_ref();
                *log.lock().expect("connect log") = Some(ObservedConnect {
                    client_id: event.client_id.clone(),
                    subscriptions: event.subscriptions.clone(),
                    method: request
                        .map(|request| request.method().to_owned())
                        .unwrap_or_default(),
                    path: request
                        .map(|request| request.path().to_owned())
                        .unwrap_or_default(),
                    remote_ip: request
                        .and_then(|request| request.remote_ip().map(str::to_owned))
                        .unwrap_or_default(),
                });

                // PocketBase handlers can answer the request in place
                // (`e.JSON`). Ferrobase keeps that in the opaque response slot;
                // the connect chain returns it instead of starting the stream.
                event
                    .set_json(
                        StatusCode::OK,
                        serde_json::json!({
                            "hooked": true,
                            "clientId": event.client_id.clone(),
                        }),
                    )
                    .expect("the connect override serializes");
                Ok(())
            })
        });
    })
    .await;

    let server = start_server(&app).await;
    let reply = server
        .request(
            http::Method::GET,
            "/api/realtime",
            None,
            http::HeaderMap::new(),
        )
        .await;

    assert_eq!(reply.status, 200, "connect response: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("application/json"),
        "the stored response replaces the SSE stream"
    );
    let body = reply.json();
    assert_eq!(body["hooked"], serde_json::json!(true));
    let client_id = body["clientId"].as_str().expect("client id").to_owned();
    assert!(
        !app.app().realtime_broker().contains(&client_id),
        "a handler that answers the connect itself never registers the client"
    );

    let observed = seen
        .lock()
        .expect("connect log")
        .clone()
        .expect("the connect hook fired once");
    assert_eq!(observed.client_id, client_id);
    assert!(
        observed.subscriptions.is_empty(),
        "a fresh connection starts with no subscriptions"
    );
    assert_eq!(observed.method, "GET");
    assert_eq!(observed.path, "/api/realtime");
    assert_eq!(
        observed.remote_ip, "127.0.0.1",
        "the request snapshot carries PocketBase's e.RemoteIP()"
    );

    server.shutdown().await;
}
