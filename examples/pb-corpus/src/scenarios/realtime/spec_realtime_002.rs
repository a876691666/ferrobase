// id: spec-realtime-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/realtime.go#L101
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/realtime.go:101 (`OnRealtimeMessageSend` is triggered before
//         every outgoing SSE message, PB_CONNECT included; the handler may
//         mutate `event.Message` and `e.Next()` writes it, or it may return an
//         error to close the connection).
//
// design intent (from the PocketBase source): `realtimeMessageSend` builds one
// `RealtimeMessageEvent` per outgoing frame, carrying the client, the message
// and the connect request, and the terminal handler is
// `Message.WriteSSE` + `Flush`. That makes the hook the single choke point for
// redaction/decoration: a handler can rewrite the payload of record events
// while leaving the protocol frame (`PB_CONNECT`) untouched — exactly what a
// privacy extension does.
//
// Ferrobase mapping: `AppHooks::on_realtime_message` is installed by
// `install_message_hook` around `ferrobase_realtime::RealtimeSse`; writing the
// frame is the chain's terminal default, so a handler that returns without
// `next()` drops the frame and one that calls `next()` writes the possibly
// rewritten name/payload. The scenario subscribes to a public collection,
// creates a record through the real router and asserts the broadcast's `data:`
// line is the rewritten payload while the `PB_CONNECT` frame keeps its exact
// PB bytes.

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, post_json};

use super::{connect_client_id, frame_data, post_subscribe, start_server, start_sse, wait_until};

/// The payload the hook substitutes for every non-connect frame.
const REDACTED: &str = r#"{"redacted":true}"#;

// id: spec-realtime-002
#[tokio::test]
async fn spec_realtime_002_message_hook_rewrites_record_frames_but_not_pb_connect() {
    // Every frame name the hook observed, in order.
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_realtime_message.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("message log").push(event.name.clone());
                // Redact every application payload; the protocol frame keeps
                // its documented `{"clientId":"..."}` body.
                if event.name != "PB_CONNECT" {
                    event.message = REDACTED.to_owned();
                }
                // Writing the (possibly rewritten) frame is the chain default.
                event.next().await
            })
        });
    })
    .await;

    create_base(
        &app,
        "posts",
        vec![Field::text("title"), Field::text("body")],
    )
    .await;

    let server = start_server(&app).await;
    let mut sse = start_sse(&server).await;

    // 1. PB_CONNECT is delivered verbatim.
    let connect_frame = sse.next_frame().await;
    let client_id = connect_client_id(&connect_frame);
    assert_eq!(
        connect_frame,
        format!("id:{client_id}\nevent:PB_CONNECT\ndata:{{\"clientId\":\"{client_id}\"}}\n\n"),
        "the message hook must not touch the connect frame"
    );

    // 2. A record event is redacted before it reaches the wire.
    let reply = post_subscribe(&server, &client_id, &["posts/*"], None).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "hello", "body": "server-side secret" }),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());

    let frame = sse.next_frame().await;
    assert_eq!(
        frame,
        format!("id:{client_id}\nevent:posts/*\ndata:{REDACTED}\n\n"),
        "the record frame carries the hook's rewritten payload"
    );

    // The hook fired for the connect frame too, and only the record frame was
    // rewritten.
    wait_until(|| seen.lock().expect("message log").len() == 2).await;
    let seen = seen.lock().expect("message log").clone();
    assert_eq!(
        seen,
        ["PB_CONNECT".to_owned(), "posts/*".to_owned()],
        "message hook order: connect frame first, then the record broadcast"
    );

    // A second record confirms the rewrite is applied per frame, not once.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "second", "body": "another secret" }),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let frame = sse.next_frame().await;
    assert_eq!(
        frame_data(&frame)["redacted"],
        json!(true),
        "the second broadcast is redacted too: {frame:?}"
    );

    sse.close().await;
    server.shutdown().await;
}
