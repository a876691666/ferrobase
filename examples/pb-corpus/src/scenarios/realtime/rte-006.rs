//! rte-006 — distinguish a realtime refresh from a disconnect by client id.
//!
//! source: seriousm4x/UpSnap
//!         https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/pb.go#L218-L238
//!         (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
//!         api_generation: v0.23+
//! go: PocketBase has no realtime disconnect hook, so the extension compensates
//!     inside `OnRealtimeConnectRequest`: it takes the connecting client's id,
//!     defers the offline transition, and only marks the device offline when no
//!     client is left in `SubscriptionsBroker().Clients()` — a browser refresh
//!     registers the replacement client before the old one disappears:
//!
//!     clientID := e.Client.Id()
//!     defer func() {
//!         ...
//!         if len(e.App.SubscriptionsBroker().Clients()) != 0 {
//!             return
//!         }
//!     }()
//!
//! unsupported: Ferrobase has no realtime disconnect hook either, and no
//!     `ClientSession` timer accessor on the event. The equivalent compensation
//!     surface is `App::realtime_broker()`: `client_by_id`/`contains` tell a
//!     handler whether the *old* id is still registered while a *new* id
//!     connects, which is how the Go code tells a refresh from a genuine
//!     disconnect.
//!
//! rust: the scenario pins that surface: two connections have two ids, a
//!     refresh opens a third id while the previous one is still live, closing
//!     the old stream unregisters exactly that id, and the replacement client's
//!     stream keeps streaming.

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;

use super::{start_server, start_sse, wait_until};

// id: rte-006
#[tokio::test]
async fn rte_006_client_id_distinguishes_a_refresh_from_a_disconnect() {
    // (client_id, broker client count observed *before* this client registers).
    let connected: Arc<Mutex<Vec<(String, usize)>>> = Arc::default();
    let log = Arc::clone(&connected);
    let app = crate::boot_with(move |hooks| {
        hooks.on_realtime_connect.bind(move |event| {
            let log = Arc::clone(&log);
            let client_id = event.client_id.clone();
            Box::pin(async move {
                // PocketBase's deferred offline transition reads the broker
                // client count: while a browser refreshes, the replacement
                // connects *before* the old client is gone.
                let app = event.app.as_ref().and_then(|handle| handle.upgrade());
                let registered_before = app
                    .as_ref()
                    .map_or(0, |app| app.realtime_broker().total_clients());
                log.lock()
                    .expect("connect log")
                    .push((client_id, registered_before));
                event.next().await
            })
        });
    })
    .await;

    let server = start_server(&app).await;
    let broker = app.app().realtime_broker();

    let mut device = start_sse(&server).await;
    let device_frame = device.next_frame().await;
    let device_id = frame_client_id(&device_frame);

    let mut second = start_sse(&server).await;
    let second_frame = second.next_frame().await;
    let second_id = frame_client_id(&second_frame);
    assert_ne!(
        device_id, second_id,
        "every connection gets its own client id"
    );
    assert_eq!(broker.total_clients(), 2);

    // A browser refresh: the replacement connects *while the old stream is
    // still registered*. The handler sees a third id next to the old one and
    // can therefore tell it apart from a genuine disconnect.
    let mut refreshed = start_sse(&server).await;
    let refreshed_frame = refreshed.next_frame().await;
    let refreshed_id = frame_client_id(&refreshed_frame);
    assert_ne!(refreshed_id, device_id);
    assert_ne!(refreshed_id, second_id);
    assert_eq!(broker.total_clients(), 3);
    assert!(
        broker.contains(&device_id),
        "the old stream is still registered"
    );
    assert!(
        broker.contains(&refreshed_id),
        "the replacement carries a new id"
    );
    assert_eq!(
        broker
            .client_by_id(&refreshed_id)
            .expect("the replacement client is registered")
            .subscription_count(),
        0,
        "the replacement starts a fresh subscription state, like a new client"
    );

    // The old stream goes away: exactly its id is unregistered; the
    // replacement and the unrelated connection keep their streams.
    device.close().await;
    wait_until(|| !broker.contains(&device_id)).await;
    assert_eq!(broker.total_clients(), 2);
    assert!(
        broker.client_by_id(&device_id).is_err(),
        "the old client id is gone after the disconnect"
    );
    assert!(broker.contains(&second_id));
    assert!(broker.contains(&refreshed_id));

    // The replacement stream is still alive and unregisters only when closed.
    refreshed.close().await;
    wait_until(|| !broker.contains(&refreshed_id)).await;
    assert_eq!(broker.total_clients(), 1);

    let connected = connected.lock().expect("connect log").clone();
    assert_eq!(
        connected,
        vec![
            (device_id.clone(), 0),
            (second_id.clone(), 1),
            (refreshed_id.clone(), 2),
        ],
        "the connect hook saw each connection once, and the refresh saw the old client still registered"
    );

    second.close().await;
    wait_until(|| broker.total_clients() == 0).await;
    server.shutdown().await;
}

/// Extracts the `clientId` of a `PB_CONNECT` frame.
fn frame_client_id(frame: &str) -> String {
    frame
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .and_then(|payload| payload["clientId"].as_str().map(str::to_owned))
        .expect("the PB_CONNECT frame carries the client id")
}
