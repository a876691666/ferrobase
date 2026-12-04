// id: spec-realtime-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/realtime.go#L84
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/realtime.go:84 (`OnRealtimeConnectRequest` is triggered by
//         `realtimeConnect` after the client exists and before it is
//         registered on the broker; the hook may change `IdleTimeout` /
//         `MaxTimeout` or replace `Client`, and `e.Next()` is the
//         register-and-stream default).
//
// design intent (from the PocketBase source): the connect event is the one
// place a realtime extension can see a fresh client before any byte of the SSE
// stream is written. `GET /api/realtime` answers `text/event-stream` with
// `Cache-Control: no-store` and `X-Accel-Buffering: no`, registers the client
// on the subscriptions broker and immediately writes the `PB_CONNECT` frame
// whose data carries the client id. Everything else (per-topic authorization,
// message shaping) happens later.
//
// Ferrobase mapping: `AppHooks::on_realtime_connect` fires from the same point
// of the connect chain (`crates/ferrobase-api/src/realtime.rs`, `connect`), the
// chain's `next()` registers the client and opens the `RealtimeSse` stream, and
// `ferrobase_realtime::sse_response_headers` writes the three headers. The
// scenario asserts that observable half: one connect callback with the client
// id, the empty initial subscription set, the real request snapshot, the exact
// header triple and the byte-exact `PB_CONNECT` frame.
//
// unsupported: `RealtimeConnectEvent` has no `idle_timeout`/`max_timeout`
//   fields (PocketBase's `IdleTimeout`/`MaxTimeout`), so the "set it to 1s"
//   part of the Go snippet has no event slot. The timers live in
//   `ferrobase_realtime::ClientSession` (5 min idle / 30 min max, fixed by the
//   API layer) and cannot be shortened from the corpus; the timer state
//   machine is covered by `crates/ferrobase-realtime/tests/realtime_contract.rs`.
//   The scenario pins the rest of the event contract instead of inventing a
//   slot.

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;

use super::{connect_client_id, post_subscribe, start_server, start_sse, wait_until};

/// One connect-hook observation: `(client id, subscriptions, request path)`.
type ConnectSeen = Arc<Mutex<Vec<(String, Vec<String>, String)>>>;

// id: spec-realtime-001
#[tokio::test]
async fn spec_realtime_001_connect_hook_runs_before_the_sse_stream_starts() {
    let seen: ConnectSeen = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_realtime_connect.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("connect log").push((
                    event.client_id.clone(),
                    event.subscriptions.clone(),
                    event
                        .request
                        .as_ref()
                        .map(|request| request.path().to_owned())
                        .unwrap_or_default(),
                ));
                // Go's handler would set `event.IdleTimeout = time.Second`
                // here (see the `unsupported` note above). Registering the
                // client and opening the stream is the chain default.
                event.next().await
            })
        });
    })
    .await;

    let server = start_server(&app).await;
    let mut sse = start_sse(&server).await;

    // The SSE response head is the real `realtimeConnect` contract.
    assert_eq!(sse.status(), 200, "the connect must answer 200 OK");
    assert_eq!(
        sse.header("content-type"),
        Some("text/event-stream"),
        "realtime is a Server-Sent-Events stream"
    );
    assert_eq!(
        sse.header("cache-control"),
        Some("no-store"),
        "an SSE stream must never be cached"
    );
    assert_eq!(
        sse.header("x-accel-buffering"),
        Some("no"),
        "nginx must not buffer the stream"
    );

    // First frame: byte-exact PocketBase `PB_CONNECT`.
    let frame = sse.next_frame().await;
    let client_id = connect_client_id(&frame);
    assert_eq!(
        frame,
        format!("id:{client_id}\nevent:PB_CONNECT\ndata:{{\"clientId\":\"{client_id}\"}}\n\n"),
        "the first frame is the documented PB_CONNECT message"
    );

    wait_until(|| seen.lock().expect("connect log").len() == 1).await;
    let seen = seen.lock().expect("connect log").clone();
    assert_eq!(
        seen[0].0, client_id,
        "the hook sees the same id the PB_CONNECT frame carries"
    );
    assert!(
        seen[0].1.is_empty(),
        "a fresh connection starts with no subscriptions"
    );
    assert_eq!(
        seen[0].2, "/api/realtime",
        "the event carries the connect request snapshot"
    );

    // The chain default registered the client and the frame is gone from its
    // outbox: only later broadcasts/subscriptions are queued.
    let broker = app.app().realtime_broker();
    assert!(broker.contains(&client_id));
    assert_eq!(broker.total_clients(), 1);
    assert_eq!(
        broker
            .client_by_id(&client_id)
            .expect("registered client")
            .subscription_count(),
        0
    );
    let reply = post_subscribe(&server, &client_id, &["posts/*"], None).await;
    assert_eq!(
        reply.status,
        204,
        "the registered client accepts subscriptions: {}",
        reply.text()
    );

    sse.close().await;
    wait_until(|| broker.total_clients() == 0).await;
    server.shutdown().await;
}
