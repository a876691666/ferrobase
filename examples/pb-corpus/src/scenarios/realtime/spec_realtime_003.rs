// id: spec-realtime-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/realtime.go#L222
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/realtime.go:222 (`OnRealtimeSubscribeRequest` is triggered by
//         `realtimeSetSubscriptions` after the form and the auth transition
//         were validated; the handler may rewrite `event.Subscriptions` and
//         `e.Next()` applies the replacement list).
//
// design intent (from the PocketBase source): the subscribe event is realtime's
// authorization point. The submitted set is validated but not yet applied, so
// an extension can drop privileged topics, keep the client's existing grants or
// rewrite the list; whatever the chain's default sees at `Next()` is what the
// broker stores, replacing every previous subscription atomically. The event is
// built from the same client id the connection was registered under, so a hook
// can correlate the two.
//
// Ferrobase mapping: `AppHooks::on_realtime_subscribe` fires at the same place.
// The scenario binds a hook that drops every `posts/` topic, submits
// `["posts/*", "notes/*"]`, then asserts the broker holds only `notes/*` and
// that a real `posts` record event produces no frame while the matching `notes`
// event does — i.e. the hook's rewrite, not the HTTP form, decided delivery.

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, post_json};

use super::{connect_client_id, frame_data, post_subscribe, start_server, start_sse, wait_until};

/// One subscribe observation: `(client id, submitted subscriptions)`.
type SubscribeSeen = Arc<Mutex<Vec<(String, Vec<String>)>>>;

// id: spec-realtime-003
#[tokio::test]
async fn spec_realtime_003_subscribe_hook_filters_privileged_topics() {
    let seen: SubscribeSeen = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_realtime_subscribe.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("subscribe log")
                    .push((event.client_id.clone(), event.subscriptions.clone()));
                // PocketBase's `slices.DeleteFunc`-style filter: privileged
                // topics never reach the broker.
                event
                    .subscriptions
                    .retain(|subscription| !subscription.starts_with("posts/"));
                event.next().await
            })
        });
    })
    .await;

    create_base(&app, "posts", vec![Field::text("title")]).await;
    create_base(&app, "notes", vec![Field::text("title")]).await;

    let server = start_server(&app).await;
    let mut sse = start_sse(&server).await;
    let client_id = connect_client_id(&sse.next_frame().await);

    let reply = post_subscribe(&server, &client_id, &["posts/*", "notes/*"], None).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());

    // The hook saw the submitted list; the broker stored the rewritten one.
    wait_until(|| seen.lock().expect("subscribe log").len() == 1).await;
    let seen = seen.lock().expect("subscribe log").clone();
    assert_eq!(
        seen[0],
        (
            client_id.clone(),
            vec!["posts/*".to_owned(), "notes/*".to_owned()]
        ),
        "the hook runs for the connection's own client id and sees the submitted list"
    );

    let broker = app.app().realtime_broker();
    let client = broker.client_by_id(&client_id).expect("registered client");
    let mut applied: Vec<String> = client.subscriptions().into_keys().collect();
    applied.sort();
    assert_eq!(
        applied,
        ["notes/*".to_owned()],
        "the filtered list replaces every previous subscription"
    );

    // A posts record produces no frame: the subscription never existed.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "must not leak" }),
    )
    .await;
    assert_eq!(reply.status, 200, "post create: {}", reply.text());
    assert!(
        sse.next_frame_within(std::time::Duration::from_millis(300))
            .await
            .is_none(),
        "a record event for a filtered topic must not be delivered"
    );

    // A notes record is delivered under the retained topic.
    let reply = post_json(
        &app,
        "/api/collections/notes/records",
        json!({ "title": "delivered" }),
    )
    .await;
    assert_eq!(reply.status, 200, "note create: {}", reply.text());
    let frame = sse.next_frame().await;
    assert!(
        frame.contains("event:notes/*"),
        "the retained subscription delivers the event: {frame:?}"
    );
    let data = frame_data(&frame);
    assert_eq!(data["action"], json!("create"));
    assert_eq!(data["record"]["title"], json!("delivered"));

    sse.close().await;
    server.shutdown().await;
}
