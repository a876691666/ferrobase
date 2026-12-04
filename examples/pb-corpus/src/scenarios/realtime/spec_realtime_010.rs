// id: spec-platform-subscriptions-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/subscriptions/broker.go#L51
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/subscriptions/broker.go:51 (`Broker` keeps a concurrent map of
//         live clients with `Register`/`Unregister`/`ClientById`/`Clients`,
//         `Broadcast(prefix, data)` chunks the fan-out and `TotalClients` backs
//         presence-style introspection).
//
// design intent (from the PocketBase source): the broker is the single source of
// truth for "who is connected". `Register`/`Unregister` mutate a concurrent map,
// `Clients` returns a snapshot for presence features, `TotalClients` is the live
// counter, and `Broadcast(topic, data)` delivers only to clients whose
// subscriptions match the topic prefix (one message per matching subscription,
// named after the raw subscription). A disconnect must remove exactly its own
// client, and the snapshot must never observe a torn half-registered state.
//
// Ferrobase mapping: `ferrobase_realtime::Broker` is that type; the API layer's
// `RealtimeSse` registers on connect and unregisters on stream drop. The
// scenario drives two live connections through the real router, checks the
// registry/snapshot and a prefix broadcast (one recipient, no cross-talk), closes
// one stream and re-checks the count, then hammers register/unregister with
// concurrent connections and asserts the registry settles back to the one
// remaining client with a consistent `Clients()` snapshot.

use std::time::Duration;

use crate::create_base;
use ferrobase_schema::Field;

use super::{
    SseConnection, connect_client_id, post_subscribe, start_server, start_sse, wait_until,
};

// id: spec-platform-subscriptions-001
#[tokio::test]
async fn spec_platform_subscriptions_001_broker_registry_and_broadcast() {
    let app = crate::boot().await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    create_base(&app, "notes", vec![Field::text("title")]).await;

    let server = start_server(&app).await;
    let broker = app.app().realtime_broker();

    let mut posts = start_sse(&server).await;
    let posts_id = connect_client_id(&posts.next_frame().await);
    let mut notes = start_sse(&server).await;
    let notes_id = connect_client_id(&notes.next_frame().await);

    let reply = post_subscribe(&server, &posts_id, &["posts/*"], None).await;
    assert_eq!(reply.status, 204, "posts subscribe: {}", reply.text());
    let reply = post_subscribe(&server, &notes_id, &["notes/*"], None).await;
    assert_eq!(reply.status, 204, "notes subscribe: {}", reply.text());

    // 1. Both connections are registered; the snapshot is complete.
    assert_eq!(broker.total_clients(), 2);
    let snapshot = broker.clients();
    assert_eq!(snapshot.len(), 2);
    assert!(snapshot.contains_key(&posts_id));
    assert!(snapshot.contains_key(&notes_id));
    let mut sorted_ids: Vec<&str> = snapshot.keys().map(String::as_str).collect();
    sorted_ids.sort_unstable();
    let mut expected_ids = [posts_id.as_str(), notes_id.as_str()];
    expected_ids.sort_unstable();
    assert_eq!(sorted_ids, expected_ids);

    // 2. A prefix broadcast reaches only the subscribed client, as one frame
    //    named after the raw subscription.
    let report = broker.broadcast("posts/*?", r#"{"custom":true}"#);
    assert_eq!(report.matched_clients, 1, "only posts/* matches");
    assert_eq!(report.delivered, 1);
    assert_eq!(report.failed, 0);

    let frame = posts.next_frame().await;
    assert_eq!(
        frame,
        format!("id:{posts_id}\nevent:posts/*\ndata:{{\"custom\":true}}\n\n")
    );
    assert!(
        notes
            .next_frame_within(Duration::from_millis(300))
            .await
            .is_none(),
        "a posts broadcast must not leak to the notes subscriber"
    );

    // 3. Unregister removes exactly the closed client.
    posts.close().await;
    wait_until(|| !broker.contains(&posts_id)).await;
    assert_eq!(broker.total_clients(), 1);
    assert!(broker.contains(&notes_id));
    assert!(broker.client_by_id(&posts_id).is_err());

    // 4. Concurrent register/unregister leaves a consistent registry: only the
    //    still-open notes stream survives, and Clients() agrees with the count.
    let addr = server.addr();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        tasks.spawn(async move {
            let connection = SseConnection::open(addr).await;
            // Dropping the socket is the disconnect; the server unregisters.
            drop(connection);
        });
    }
    while let Some(joined) = tasks.join_next().await {
        joined.expect("concurrent realtime connection task");
    }

    wait_until(|| broker.total_clients() == 1).await;
    let snapshot = broker.clients();
    assert_eq!(snapshot.len(), 1);
    assert!(snapshot.contains_key(&notes_id));
    assert_eq!(broker.metrics().active_clients, 1);
    assert_eq!(
        broker.clients_vec().len(),
        1,
        "the deterministic snapshot has the same single client"
    );

    let reply = post_subscribe(&server, "missing-after-churn", &["posts/*"], None).await;
    assert_eq!(
        reply.status,
        404,
        "a client id from no live connection is unknown: {}",
        reply.text()
    );

    notes.close().await;
    wait_until(|| broker.total_clients() == 0).await;
    assert!(
        broker.clients().is_empty(),
        "closing the last stream empties the registry"
    );

    server.shutdown().await;
}
