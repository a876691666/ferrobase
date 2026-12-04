// id: spec-platform-realtime-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/realtime.go#L51
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/realtime.go:51 (`realtimeConnect`: set `text/event-stream`,
//         `Cache-Control: no-store`, `X-Accel-Buffering: no`, register the
//         broker client, then write `event: PB_CONNECT` with
//         `data: {"clientId":"<id>"}`; idle 5m / max 30m close the stream).
//
// design intent (from the PocketBase source): `GET /api/realtime` has a fixed
// observable contract that every SDK depends on — three response headers, one
// registration on the broker and an immediate `PB_CONNECT` frame whose SSE
// `id:` and JSON `clientId` are the same value. The frame is byte-exact: no
// space after the field colon, no `retry:`, and a trailing blank line.
//
// Ferrobase mapping: `ferrobase_api::realtime::dispatch` + the
// `ferrobase_realtime::Broker`/`RealtimeSse` primitives. The scenario drives
// the real router on a loopback socket, asserts the header triple from the raw
// response head and the exact first frame, then checks the broker registry
// (`contains`/`total_clients`) grows on connect and drops when the TCP stream is
// closed — the same deferred `Unregister` the idle/max-lifetime expiry uses.

use crate::boot;

use super::{connect_client_id, start_server, start_sse, wait_until};

// id: spec-platform-realtime-001
#[tokio::test]
async fn spec_platform_realtime_001_connect_streams_pb_connect_and_registers_the_client() {
    let app = boot().await;
    let broker = app.app().realtime_broker();
    assert_eq!(broker.total_clients(), 0, "a fresh broker is empty");

    let server = start_server(&app).await;
    let mut sse = start_sse(&server).await;

    // 1. The documented SSE response head.
    assert_eq!(sse.status(), 200);
    assert_eq!(sse.header("content-type"), Some("text/event-stream"));
    assert_eq!(sse.header("cache-control"), Some("no-store"));
    assert_eq!(sse.header("x-accel-buffering"), Some("no"));

    // 2. The first frame is exactly `id:<clientId> event:PB_CONNECT
    //    data:{"clientId":"<clientId>"}` with PocketBase's whitespace.
    let frame = sse.next_frame().await;
    let client_id = connect_client_id(&frame);
    assert_eq!(
        frame,
        format!("id:{client_id}\nevent:PB_CONNECT\ndata:{{\"clientId\":\"{client_id}\"}}\n\n")
    );

    // 3. The broker holds exactly that client, with no subscriptions yet.
    assert_eq!(broker.total_clients(), 1);
    assert!(broker.contains(&client_id));
    let snapshot = broker.clients();
    assert_eq!(snapshot.len(), 1);
    assert!(
        snapshot.contains_key(&client_id),
        "Clients() exposes the live connection under the frame's client id"
    );
    assert_eq!(
        broker
            .client_by_id(&client_id)
            .expect("registered client")
            .subscription_count(),
        0
    );

    // 4. Dropping the stream unregisters the client (the timer paths share it).
    sse.close().await;
    wait_until(|| broker.total_clients() == 0).await;
    assert!(broker.client_by_id(&client_id).is_err());
    assert!(broker.clients().is_empty());

    server.shutdown().await;
}
