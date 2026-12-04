// id: spec-platform-subscriptions-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/subscriptions/message.go#L20
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/subscriptions/message.go:20 (`Message.WriteSSE` serializes as
//         `id:<eventId>\nevent:<name>\ndata:<json>\n\n` — no spaces after the
//         field colons, no `retry:` field, one trailing blank line; a client's
//         channel is the single delivery point and a discarded client's send is
//         dropped).
//
// design intent (from the PocketBase source): the wire format is fixed and every
// SDK parses it: `id:` is the client id, `event:` is the raw subscription name,
// `data:` is the opaque JSON payload and the frame is terminated by a blank
// line. The client channel is the only delivery point — the broker hands it a
// message, the connection loop writes it — and once the client is discarded the
// outbox is closed, which also unblocks the reader waiting on it.
//
// Ferrobase mapping: `ferrobase_realtime::Message::to_sse_bytes` implements
// `WriteSSE` byte-for-byte and `ferrobase_realtime::Client` owns the unbounded
// outbox consumed by `RealtimeSse`. The scenario sends one custom message
// through the broker, asserts the exact wire bytes (one frame, exactly one
// trailing blank line), then closes the stream and asserts the client was
// discarded and unregistered: the reader ended, and a later broadcast reaches
// nobody instead of panicking on a dead channel.

use serde_json::json;

use super::{connect_client_id, post_subscribe, start_server, start_sse, wait_until};

// id: spec-platform-subscriptions-002
#[tokio::test]
async fn spec_platform_subscriptions_002_sse_framing_and_closed_client_channel() {
    let app = crate::boot().await;
    let server = start_server(&app).await;
    let broker = app.app().realtime_broker();

    let mut sse = start_sse(&server).await;
    let client_id = connect_client_id(&sse.next_frame().await);
    let reply = post_subscribe(&server, &client_id, &["posts/1"], None).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());
    let client = broker.client_by_id(&client_id).expect("registered client");

    // 1. One broker message becomes the exact `Message.WriteSSE` frame.
    let report = broker.broadcast("posts/1?", r#"{"a":1}"#);
    assert_eq!(report.matched_clients, 1);
    assert_eq!(report.delivered, 1);

    let frame = sse.next_frame().await;
    assert_eq!(
        frame,
        format!("id:{client_id}\nevent:posts/1\ndata:{{\"a\":1}}\n\n"),
        "the frame must match Go's WriteSSE bytes exactly"
    );
    assert!(
        !frame.contains("id: ") && !frame.contains("event: ") && !frame.contains("data: "),
        "no space follows an SSE field colon: {frame:?}"
    );
    assert!(
        !frame.contains("retry:"),
        "PocketBase never writes a retry field: {frame:?}"
    );
    assert_eq!(
        frame.matches("\n\n").count(),
        1,
        "the frame ends with exactly one blank line: {frame:?}"
    );
    assert!(frame.ends_with("\n\n"));

    // 2. A broadcast whose prefix matches no subscription delivers nothing.
    let report = broker.broadcast("notes/1?", r#"{"a":2}"#);
    assert!(report.is_empty());
    assert_eq!(report.delivered, 0);

    // 3. Closing the TCP stream discards the client and closes its outbox:
    //    the connection reader ends (the deferred unregister), and later
    //    broadcasts have no channel to write to.
    sse.close().await;
    wait_until(|| broker.total_clients() == 0).await;
    assert!(
        client.is_discarded(),
        "the connection drop discards the client and closes its channel"
    );
    assert!(broker.client_by_id(&client_id).is_err());

    let report = broker.broadcast("posts/1?", json!({"a": 3}).to_string());
    assert!(
        report.is_empty(),
        "a discarded client is no longer a delivery target"
    );
    assert_eq!(report.delivered, 0);
    assert_eq!(report.failed, 0, "the broker never touches a dead channel");

    server.shutdown().await;
}
