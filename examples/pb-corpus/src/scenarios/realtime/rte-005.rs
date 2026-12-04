//! rte-005 — apply auth state on subscribe.
//!
//! source: pocketbase/pocketbase
//!         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/realtime.go#L224-L248
//!         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//!         api_generation: v0.23+
//! go: `realtimeSetSubscriptions` builds the subscribe event with the resolved
//!     client and the submitted list, then the default (reached through
//!     `e.Next()`) updates the auth state, unsubscribes everything and
//!     subscribes the new list:
//!
//!     event := new(core.RealtimeSubscribeRequestEvent)
//!     event.Client = client
//!     event.Subscriptions = form.Subscriptions
//!     return e.App.OnRealtimeSubscribeRequest().Trigger(event, func(e *core.RealtimeSubscribeRequestEvent) error {
//!         // update auth state
//!         e.Client.Set(RealtimeClientAuthKey, e.Auth)
//!         e.Client.Unsubscribe()
//!         e.Client.Subscribe(e.Subscriptions...)
//!         ...
//!     })
//!
//! rust: `on_realtime_subscribe` runs after the form and the auth transition
//!     were validated; the chain's default calls
//!     `Broker::update_subscriptions`, which stores the auth identity and
//!     *replaces* every previous subscription. The auth transition check stays
//!     before the hook (PocketBase's order), so an auth change answers the 403
//!     envelope without the hook observing it.

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;

use super::{login_token, post_subscribe, register_user, start_server, start_sse, wait_until};

/// One subscribe-hook observation.
#[derive(Debug, Clone)]
struct SubscribeSeen {
    client_id: String,
    subscriptions: Vec<String>,
    authorization: Option<String>,
}

// id: rte-005
#[tokio::test]
async fn rte_005_subscribe_applies_auth_state_and_replaces_subscriptions() {
    let seen: Arc<Mutex<Vec<SubscribeSeen>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_realtime_subscribe.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("subscribe log").push(SubscribeSeen {
                    client_id: event.client_id.clone(),
                    subscriptions: event.subscriptions.clone(),
                    authorization: event
                        .request
                        .as_ref()
                        .and_then(|request| request.header("authorization").map(str::to_owned)),
                });
                event.next().await
            })
        });
    })
    .await;

    // Two real users: the auth transition only allows guest -> authenticated.
    let alice_id = register_user(&app, "realtime-alice@corpus.local").await;
    let alice_token = login_token(&app, "realtime-alice@corpus.local").await;
    register_user(&app, "realtime-bob@corpus.local").await;
    let bob_token = login_token(&app, "realtime-bob@corpus.local").await;
    let users_collection_id = app
        .app()
        .collection("users")
        .expect("the built-in users collection")
        .id
        .clone();

    let server = start_server(&app).await;
    let mut sse = start_sse(&server).await;
    let frame = sse.next_frame().await;
    let client_id = frame
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .and_then(|payload| payload["clientId"].as_str().map(str::to_owned))
        .expect("the PB_CONNECT frame carries the client id");

    // Guest -> authenticated: the broker stores the auth identity together
    // with the new subscription list.
    let alice_topic = format!("users/{alice_id}");
    let reply = post_subscribe(
        &server,
        &client_id,
        &[alice_topic.as_str()],
        Some(&alice_token),
    )
    .await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());

    let broker = app.app().realtime_broker();
    let client = broker.client_by_id(&client_id).expect("registered client");
    let identity = client
        .auth_identity()
        .expect("the subscribe applied the request auth state");
    assert_eq!(
        identity.id, alice_id,
        "RealtimeClientAuthKey is the user id"
    );
    assert_eq!(
        identity.collection_id, users_collection_id,
        "the auth identity keeps the collection, like PocketBase's *core.Record"
    );
    assert!(
        client.has_subscription(&alice_topic),
        "the submitted list replaces all previous subscriptions"
    );

    // Auth change to another record is rejected before the hook: 403 and the
    // previous auth/subscriptions stay untouched (PocketBase's isSameAuth).
    let reply = post_subscribe(&server, &client_id, &["users/whatever"], Some(&bob_token)).await;
    assert_eq!(reply.status, 403, "subscribe response: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        serde_json::json!("The current and the previous request authorization don't match.")
    );
    assert_eq!(
        client.auth_id().as_deref(),
        Some(alice_id.as_str()),
        "the rejected update keeps the previous auth identity"
    );
    assert!(client.has_subscription(&alice_topic));
    assert!(!client.has_subscription("users/whatever"));

    // The hook observed the accepted update (with the request's Authorization
    // header in the `e.Request` snapshot) but not the rejected one.
    wait_until(|| seen.lock().expect("subscribe log").len() == 1).await;
    let seen = seen.lock().expect("subscribe log").clone();
    assert_eq!(
        seen.len(),
        1,
        "the 403 happens before OnRealtimeSubscribeRequest"
    );
    assert_eq!(seen[0].client_id, client_id);
    assert_eq!(seen[0].subscriptions, vec![alice_topic]);
    assert_eq!(seen[0].authorization.as_deref(), Some(alice_token.as_str()));

    sse.close().await;
    server.shutdown().await;
}
