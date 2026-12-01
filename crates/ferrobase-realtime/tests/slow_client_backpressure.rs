//! W19 — fire-and-forget delivery to a slow/stalled realtime consumer.
//!
//! PocketBase's `apis/realtime.go` sends every broadcast from a throw-away
//! goroutine (`routine.FireAndForget(func() { client.Send(message) })`), so a
//! stalled SSE consumer can never delay a record mutation and each client keeps
//! its own pending messages. Ferrobase gets the same isolation from one
//! unbounded outbox per client, consumed by the connection task (the single
//! writer). These tests prove:
//!
//! - the publisher completes while the consumer is not reading at all;
//! - every queued message is then delivered, in publish order;
//! - the SSE envelope (`id:`/`event:`/`data:` + blank line) is unchanged and
//!   `PB_CONNECT` stays the first frame;
//! - a stalled client cannot delay another client.

use std::sync::Arc;
use std::time::Duration;

use ferrobase_realtime::{Broker, Client, Message, RealtimeSse};

const MESSAGES: usize = 256;

const PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);

/// The default broker has no bounded buffer to fill: a consumer that never
/// reads cannot block or lose a single published message.
#[tokio::test]
async fn stalled_consumer_never_blocks_the_publisher_and_keeps_order() {
    let broker = Arc::new(Broker::new());
    let client = Client::new().shared();
    client.subscribe(["users/rec1"]);
    broker.register(Arc::clone(&client));
    let mut receiver = client.take_receiver().expect("receiver");

    // The consumer does not poll while the publisher runs. Every broadcast must
    // still return immediately, queuing the message.
    let reports = tokio::time::timeout(PUBLISH_TIMEOUT, async {
        let mut reports = Vec::new();
        for index in 0..MESSAGES {
            reports.push(broker.broadcast("users/rec1?", format!("m{index}").into_bytes()));
        }
        reports
    })
    .await
    .expect("a stalled consumer must never block the publisher");

    assert_eq!(
        receiver.len(),
        MESSAGES,
        "every message must be queued for the stalled consumer"
    );
    for report in &reports {
        assert_eq!(report.delivered, 1);
        assert_eq!(report.failed, 0);
    }

    let mut received = Vec::new();
    while let Some(message) = receiver.recv().await {
        received.push(String::from_utf8(message.data.to_vec()).expect("utf8"));
        if received.len() == MESSAGES {
            break;
        }
    }
    assert_eq!(
        received,
        (0..MESSAGES)
            .map(|index| format!("m{index}"))
            .collect::<Vec<_>>(),
        "every message must arrive, in publish order"
    );

    let metrics = broker.metrics();
    assert_eq!(metrics.messages_delivered, MESSAGES as u64);
    assert_eq!(metrics.messages_failed, 0);
}

/// The API record path (`Broker::deliver_many`) has the same fire-and-forget
/// contract: it returns before the consumer reads anything, and no message is
/// lost or reordered.
#[tokio::test]
async fn stalled_consumer_never_blocks_prepared_delivery() {
    let broker = Arc::new(Broker::new());
    let client = Client::new().shared();
    broker.register(Arc::clone(&client));
    let mut receiver = client.take_receiver().expect("receiver");

    let messages: Vec<(Arc<Client>, Message)> = (0..MESSAGES)
        .map(|index| {
            (
                Arc::clone(&client),
                Message::new("users/rec1", format!("prepared-{index}")),
            )
        })
        .collect();

    let report = tokio::time::timeout(PUBLISH_TIMEOUT, async { broker.deliver_many(messages) })
        .await
        .expect("a stalled consumer must never block a record broadcast");

    assert_eq!(report.delivered, MESSAGES);
    assert_eq!(report.failed, 0);
    assert_eq!(receiver.len(), MESSAGES);

    let mut received = Vec::new();
    while received.len() < MESSAGES {
        let message = receiver.recv().await.expect("message");
        received.push(String::from_utf8(message.data.to_vec()).expect("utf8"));
    }
    assert_eq!(
        received,
        (0..MESSAGES)
            .map(|index| format!("prepared-{index}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(broker.metrics().messages_failed, 0);
}

/// The SSE transport keeps the exact PocketBase envelope and order after an
/// arbitrary stall: publish a whole burst before polling the body, then read
/// every frame. `PB_CONNECT` is still the first frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_sse_consumer_preserves_envelope_and_order() {
    use http_body_util::BodyExt;

    const FRAMES: usize = 200;

    let broker = Arc::new(Broker::new());
    let client = Client::new().shared();
    client.subscribe(["users/rec1"]);
    let client_id = client.id().to_owned();

    let stream = RealtimeSse::connect(Arc::clone(&broker), Arc::clone(&client)).expect("stream");
    let mut body = stream.into_body();

    // Stalled consumer: publish everything before polling the body.
    tokio::time::timeout(PUBLISH_TIMEOUT, async {
        for index in 0..FRAMES {
            let report = broker.broadcast("users/rec1?", format!("m{index}").into_bytes());
            assert_eq!(report.delivered, 1);
            assert_eq!(report.failed, 0);
        }
    })
    .await
    .expect("a stalled SSE consumer must never block the publisher");

    let connect_frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .expect("PB_CONNECT frame timeout")
        .expect("PB_CONNECT frame")
        .expect("PB_CONNECT data");
    assert_eq!(
        String::from_utf8(connect_frame.into_data().expect("data frame").to_vec())
            .expect("utf8 frame"),
        format!("id:{client_id}\nevent:PB_CONNECT\ndata:{{\"clientId\":\"{client_id}\"}}\n\n"),
        "PB_CONNECT must stay the first frame"
    );

    for index in 0..FRAMES {
        let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await
            .expect("frame timeout")
            .expect("frame")
            .expect("frame data");
        let frame =
            String::from_utf8(frame.into_data().expect("data frame").to_vec()).expect("utf8 frame");
        assert_eq!(
            frame,
            format!(
                "id:{client_id}
event:users/rec1
data:m{index}

"
            ),
            "SSE envelope/order changed for frame {index}"
        );

        // Deliberately slow, but the burst is already queued.
        if index % 32 == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    assert_eq!(broker.total_clients(), 1);
    assert!(!client.is_discarded());

    drop(body);
    assert_eq!(broker.total_clients(), 0);
}

/// A stalled client accumulates only its own queue: the other client receives
/// the same burst immediately.
#[tokio::test]
async fn stalled_client_does_not_block_other_clients() {
    let broker = Arc::new(Broker::new());
    let slow = Client::new().shared();
    slow.subscribe(["users/rec1"]);
    let fast = Client::new().shared();
    fast.subscribe(["users/rec1"]);
    broker.register(Arc::clone(&slow));
    broker.register(Arc::clone(&fast));

    let mut slow_rx = slow.take_receiver().expect("slow receiver");
    let mut fast_rx = fast.take_receiver().expect("fast receiver");

    tokio::time::timeout(PUBLISH_TIMEOUT, async {
        for index in 0..MESSAGES {
            let report = broker.broadcast("users/rec1?", format!("m{index}").into_bytes());
            assert_eq!(report.matched_clients, 2);
            assert_eq!(report.delivered, 2);
            assert_eq!(report.failed, 0);
        }
    })
    .await
    .expect("the stalled client must not block the publisher");

    // The fast client got every frame while the slow one never read.
    for index in 0..MESSAGES {
        assert_eq!(
            fast_rx.try_recv().expect("fast message").data.as_ref(),
            format!("m{index}").as_bytes()
        );
    }
    assert!(fast_rx.try_recv().is_err());
    assert_eq!(
        slow_rx.len(),
        MESSAGES,
        "the slow client keeps its own queue"
    );

    for index in 0..MESSAGES {
        assert_eq!(
            slow_rx.try_recv().expect("slow message").data.as_ref(),
            format!("m{index}").as_bytes()
        );
    }
}

/// A connection that is already gone is reported as `failed` but still never
/// blocks the publisher.
#[tokio::test]
async fn discarded_client_is_reported_without_blocking() {
    let broker = Broker::new();
    let client = Client::new().shared();
    client.subscribe(["users/rec1"]);
    broker.register(Arc::clone(&client));
    let _receiver = client.take_receiver().expect("receiver");

    client.discard();
    let report = broker.broadcast("users/rec1?", "lost");
    assert_eq!(report.matched_clients, 1);
    assert_eq!(report.delivered, 0);
    assert_eq!(report.failed, 1);

    assert_eq!(
        broker
            .send_to(client.id(), Message::new("custom", "data"))
            .expect_err("discarded client")
            .status(),
        410
    );
}
