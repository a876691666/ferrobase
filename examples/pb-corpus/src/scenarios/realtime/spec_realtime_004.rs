// id: spec-realtime-004
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/realtime.go#L222
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/realtime.go:222 (`OnRealtimeSubscribeRequest` returning an error
//         aborts the whole subscription update before anything is applied; the
//         router wraps the handler error in PocketBase's generic 400).
//
// design intent (from the PocketBase source): rejecting a subscription is a
// single error return. `realtimeSetSubscriptions` triggers the hook *before* it
// touches the client, so an error leaves the previous subscription set (and the
// connection) intact and answers `400 Something went wrong while processing
// your request.`; the client keeps receiving the events it was already allowed
// to. This is the "forbid a user from subscribing to a collection" recipe.
//
// Ferrobase mapping: `AppHooks::on_realtime_subscribe` returning
// `Error::Hook(..)` is rendered through `hook_errors::hook_error` with the
// generic request-stage 400 envelope (`data:{}`), and the chain never reaches
// `Broker::update_subscriptions`, exactly like Go's `e.Next()` never running.
// A typed `Error::Api` would be rendered verbatim (that is the escape hatch for
// a custom 403); this scenario pins the plain-error path.

use std::sync::{Arc, Mutex};

use ferrobase_core::{ChainEvent, hooks::hook_error};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, post_json};

use super::{connect_client_id, frame_data, post_subscribe, start_server, start_sse, wait_until};

/// One subscribe observation: `(client id, submitted subscriptions)`.
type SubscribeSeen = Arc<Mutex<Vec<(String, Vec<String>)>>>;

// id: spec-realtime-004
#[tokio::test]
async fn spec_realtime_004_subscribe_hook_error_rejects_the_update_and_keeps_old_subscriptions() {
    let seen: SubscribeSeen = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_realtime_subscribe.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("subscribe log")
                    .push((event.client_id.clone(), event.subscriptions.clone()));
                if event
                    .subscriptions
                    .iter()
                    .any(|subscription| subscription.starts_with("secret/"))
                {
                    // Go's `return fmt.Errorf(...)`: the router renders the
                    // generic 400 and the subscribe default never runs.
                    return Err(hook_error("secret topics are not allowed"));
                }
                event.next().await
            })
        });
    })
    .await;

    create_base(&app, "notes", vec![Field::text("title")]).await;
    create_base(&app, "secret", vec![Field::text("title")]).await;

    let server = start_server(&app).await;
    let mut sse = start_sse(&server).await;
    let client_id = connect_client_id(&sse.next_frame().await);
    let broker = app.app().realtime_broker();
    let client = broker.client_by_id(&client_id).expect("registered client");

    // 1. Allowed list: applied, and the client receives record events.
    let reply = post_subscribe(&server, &client_id, &["notes/*"], None).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());
    assert!(client.has_subscription("notes/*"));

    let reply = post_json(
        &app,
        "/api/collections/notes/records",
        json!({ "title": "first" }),
    )
    .await;
    assert_eq!(reply.status, 200, "note create: {}", reply.text());
    let frame = sse.next_frame().await;
    assert!(frame.contains("event:notes/*"), "{frame:?}");
    assert_eq!(frame_data(&frame)["record"]["title"], json!("first"));

    // 2. A list carrying a forbidden topic is rejected as a whole.
    let reply = post_subscribe(&server, &client_id, &["secret/*"], None).await;
    assert_eq!(
        reply.status,
        400,
        "a hook error must answer the generic 400: {}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({
            "status": 400,
            "message": "Something went wrong while processing your request.",
            "data": {},
        }),
        "the plain hook error keeps PocketBase's request-stage envelope"
    );

    // Nothing was applied: the previous grant is still the only one.
    let mut applied: Vec<String> = client.subscriptions().into_keys().collect();
    applied.sort();
    assert_eq!(applied, ["notes/*".to_owned()]);
    assert!(
        !client.has_subscription("secret/*"),
        "the rejected topics must not reach the broker"
    );

    // 3. The old subscription still delivers after the rejected update.
    let reply = post_json(
        &app,
        "/api/collections/notes/records",
        json!({ "title": "still delivered" }),
    )
    .await;
    assert_eq!(reply.status, 200, "note create: {}", reply.text());
    let frame = sse.next_frame().await;
    assert!(frame.contains("event:notes/*"), "{frame:?}");
    assert_eq!(
        frame_data(&frame)["record"]["title"],
        json!("still delivered")
    );

    // The hook observed both requests for the connection's own client id.
    wait_until(|| seen.lock().expect("subscribe log").len() == 2).await;
    let seen = seen.lock().expect("subscribe log").clone();
    assert!(seen.iter().all(|(seen_id, _)| seen_id == &client_id));
    assert_eq!(seen[0].1, vec!["notes/*".to_owned()]);
    assert_eq!(
        seen[1].1,
        vec!["secret/*".to_owned()],
        "the hook sees the rejected list before returning the error"
    );

    sse.close().await;
    server.shutdown().await;
}
