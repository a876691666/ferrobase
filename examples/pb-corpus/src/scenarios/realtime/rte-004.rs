//! rte-004 — send the `PB_CONNECT` message through the message hook.
//!
//! source: pocketbase/pocketbase
//!         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/realtime.go#L86-L99
//!         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//!         api_generation: v0.23+
//! go: the connect handler builds a `RealtimeMessageEvent` for the first
//!     `PB_CONNECT` frame and passes writing it as the one-off handler:
//!
//!     connectMsgEvent.Message = &subscriptions.Message{
//!         Name: "PB_CONNECT",
//!         Data: []byte(`{"clientId":"` + ce.Client.Id() + `"}`),
//!     }
//!     connectMsgErr := ce.App.OnRealtimeMessageSend().Trigger(connectMsgEvent, func(me *core.RealtimeMessageEvent) error {
//!         err := me.Message.WriteSSE(me.Response, me.Client.Id())
//!         ...
//!         return me.Flush()
//!     })
//!
//! rust: `on_realtime_message` fires for every outgoing frame, `PB_CONNECT`
//!     included. Writing the frame is the chain's terminal default, so the
//!     scenario proves both halves of the contract: a handler that calls
//!     `event.next()` can rewrite the frame (name and data), and a handler that
//!     returns without it drops that frame while the connection stays open
//!     (PocketBase never reaches `Message.WriteSSE`).

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;

use super::{post_subscribe, start_server, start_sse, wait_until};

// id: rte-004
#[tokio::test]
async fn rte_004_pb_connect_frame_flows_through_the_message_hook() {
    // (name, data, client_id) for every frame the hook sees.
    let seen: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_realtime_message.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("message log").push((
                    event.name.clone(),
                    event.message.clone(),
                    event.client_id.clone(),
                ));
                match event.name.as_str() {
                    // Rewrite the connect frame and let the chain write it.
                    "PB_CONNECT" => {
                        event.message =
                            format!(r#"{{"clientId":"{}","hooked":true}}"#, event.client_id);
                        event.next().await
                    }
                    // Returning without `next()` skips the default frame write:
                    // the frame is dropped, the connection stays open.
                    "skip/me" => Ok(()),
                    _ => event.next().await,
                }
            })
        });
    })
    .await;

    let server = start_server(&app).await;
    let mut sse = start_sse(&server).await;

    let frame = sse.next_frame().await;
    assert!(
        frame.starts_with("id:"),
        "the frame keeps PocketBase's `id:<clientId>` prefix: {frame:?}"
    );
    assert!(frame.contains("event:PB_CONNECT"), "{frame:?}");
    let data = frame
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .expect("the SSE frame has a data line");
    let payload: serde_json::Value = serde_json::from_str(data).expect("PB_CONNECT json payload");
    let client_id = payload["clientId"]
        .as_str()
        .expect("the payload carries the client id")
        .to_owned();
    assert_eq!(
        payload["hooked"],
        serde_json::json!(true),
        "the message hook's rewrite reaches the wire: {frame:?}"
    );
    assert!(
        frame.contains(&format!("id:{client_id}")),
        "the SSE id is the client id: {frame:?}"
    );

    wait_until(|| seen.lock().expect("message log").len() == 1).await;
    let seen_frames = seen.lock().expect("message log").clone();
    assert_eq!(
        seen_frames[0].0, "PB_CONNECT",
        "the message hook fires for the initial connect frame too"
    );
    assert_eq!(seen_frames[0].2, client_id);
    assert!(
        seen_frames[0].1.contains(&client_id),
        "the event message is PocketBase's `{{\"clientId\":\"...\"}}` payload"
    );

    // Subscribe to two topics: one is dropped by the hook, one is sent.
    let reply = post_subscribe(&server, &client_id, &["skip/me", "keep/me"], None).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());

    let broker = app.app().realtime_broker();
    broker.broadcast("skip/me?", "dropped");
    broker.broadcast("keep/me?", "kept");

    let frame = sse.next_frame().await;
    assert_eq!(
        frame,
        format!("id:{client_id}\nevent:keep/me\ndata:kept\n\n"),
        "the skipped frame must not be written; the next one must be"
    );
    assert_eq!(
        broker.total_clients(),
        1,
        "dropping a frame must keep the connection open"
    );
    assert!(
        sse.next_frame_within(std::time::Duration::from_millis(200))
            .await
            .is_none(),
        "the dropped frame never reaches the wire"
    );

    wait_until(|| seen.lock().expect("message log").len() == 3).await;
    let seen_frames = seen.lock().expect("message log").clone();
    assert_eq!(
        seen_frames
            .iter()
            .map(|(name, _, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["PB_CONNECT", "skip/me", "keep/me"],
        "a dropped frame still fires the hook exactly once"
    );

    sse.close().await;
    server.shutdown().await;
}
