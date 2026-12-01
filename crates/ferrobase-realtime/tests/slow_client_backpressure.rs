//! T13 — slow-client behaviour is strict PocketBase by default.
//!
//! PocketBase's client channel is unbuffered and `Send` blocks, so a slow
//! consumer applies backpressure and no message is lost. These tests pin the
//! Ferrobase default to that behaviour and prove the bounded/drop policy is
//! still available as an explicit opt-in.

use std::sync::Arc;
use std::time::Duration;

use ferrobase_realtime::{Broker, Client, Message, RealtimeSse, SlowClientPolicy};

const MESSAGES: usize = 40;

/// Default broker policy must block (not drop) for a slow consumer and deliver
/// every message, in order.
#[tokio::test]
async fn default_policy_delivers_every_message_to_a_slow_consumer() {
    let broker = Arc::new(Broker::new());
    assert_eq!(
        broker.policy(),
        SlowClientPolicy::Wait,
        "PocketBase blocks on a full channel"
    );
    assert_eq!(
        broker.wait_timeout(),
        None,
        "the strict default must not impose a deadline"
    );

    let client = Client::with_capacity(1).shared();
    client.subscribe(["users/rec1"]);
    broker.register(Arc::clone(&client));
    let mut receiver = client.take_receiver().expect("receiver");

    // The consumer deliberately drains slower than the producer publishes.
    let consumer = tokio::spawn(async move {
        let mut received = Vec::new();
        while let Some(message) = receiver.recv().await {
            received.push(String::from_utf8(message.data.to_vec()).expect("utf8"));
            if received.len() == MESSAGES {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        received
    });

    let producer = tokio::spawn(async move {
        let mut reports = Vec::new();
        for index in 0..MESSAGES {
            reports.push(
                broker
                    .broadcast("users/rec1?", format!("m{index}").into_bytes())
                    .await,
            );
        }
        reports
    });

    let reports = producer.await.expect("producer task");
    let received = consumer.await.expect("consumer task");

    assert_eq!(
        received,
        (0..MESSAGES)
            .map(|index| format!("m{index}"))
            .collect::<Vec<_>>(),
        "every message must arrive, in publish order"
    );
    for report in &reports {
        assert_eq!(report.delivered, 1);
        assert_eq!(report.dropped, 0);
        assert_eq!(report.timed_out, 0);
        assert_eq!(report.failed, 0);
    }
}

/// W19 integration probe: a deliberately slow SSE consumer receives every
/// frame, in order, with the unchanged PocketBase envelope (`id:`, `event:`,
/// `data:` and a blank line). The 64-slot buffer is still present (W19 remains
/// open), so this test records the transport contract any future buffer removal
/// must preserve.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_sse_consumer_preserves_envelope_and_order() {
    use http_body_util::BodyExt;

    const FRAMES: usize = 8;

    let broker = Arc::new(Broker::new());
    let client = Client::new().shared();
    client.subscribe(["users/rec1"]);
    let client_id = client.id().to_owned();

    let stream = RealtimeSse::new(Arc::clone(&broker), Arc::clone(&client)).expect("stream");
    let mut body = stream.into_body();

    // Publish from a task while this consumer polls the body slowly.
    let producer = {
        let broker = Arc::clone(&broker);
        tokio::spawn(async move {
            for index in 0..FRAMES {
                let report = broker
                    .broadcast("users/rec1?", format!("m{index}").into_bytes())
                    .await;
                assert_eq!(report.delivered, 1);
                assert_eq!(report.dropped, 0);
            }
        })
    };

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

        // Deliberately slower than the producer.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    producer.await.expect("producer task");
    assert_eq!(broker.total_clients(), 1);
    assert!(!client.is_discarded());

    drop(body);
    assert_eq!(broker.total_clients(), 0);
}

/// The API record path (`Broker::deliver_many`) uses the same lossless default.
#[tokio::test]
async fn default_prepared_delivery_is_lossless() {
    let broker = Arc::new(Broker::new());
    let client = Client::with_capacity(1).shared();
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

    let delivery_broker = Arc::clone(&broker);
    let producer = tokio::spawn(async move { delivery_broker.deliver_many(messages).await });

    let mut received = Vec::new();
    while received.len() < MESSAGES {
        let message = receiver.recv().await.expect("message");
        received.push(String::from_utf8(message.data.to_vec()).expect("utf8"));
    }

    let report = producer.await.expect("delivery task");
    assert_eq!(report.delivered, MESSAGES);
    assert_eq!(report.dropped, 0);
    assert_eq!(report.timed_out, 0);
    assert_eq!(report.failed, 0);
    assert_eq!(
        received,
        (0..MESSAGES)
            .map(|index| format!("prepared-{index}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(broker.metrics().messages_dropped, 0);
}

/// A stalled client must not hold up delivery to the other clients: the broker
/// fans out concurrently and the publisher only waits for the slow client's own
/// budget (unbounded by default, released here by draining it).
#[tokio::test]
async fn stalled_client_does_not_block_other_clients() {
    let broker = Arc::new(Broker::new());
    let slow = Client::with_capacity(1).shared();
    slow.subscribe(["users/rec1"]);
    let fast = Client::with_capacity(8).shared();
    fast.subscribe(["users/rec1"]);
    broker.register(Arc::clone(&slow));
    broker.register(Arc::clone(&fast));

    let mut slow_rx = slow.take_receiver().expect("slow receiver");
    let mut fast_rx = fast.take_receiver().expect("fast receiver");

    // Fill the slow client's only slot.
    broker.broadcast("users/rec1?", "fill").await;

    let publisher = {
        let broker = Arc::clone(&broker);
        tokio::spawn(async move { broker.broadcast("users/rec1?", "second").await })
    };

    // The fast client is served while the slow one is still blocked.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        !publisher.is_finished(),
        "the slow client still blocks the publish"
    );
    assert_eq!(
        fast_rx
            .try_recv()
            .expect("first fast message")
            .data
            .as_ref(),
        b"fill"
    );
    assert_eq!(
        fast_rx
            .try_recv()
            .expect("second fast message")
            .data
            .as_ref(),
        b"second",
        "a stalled client must not delay the other clients"
    );

    // Draining the slow client releases the publish; nothing was dropped.
    assert_eq!(
        slow_rx.recv().await.expect("slow first").data.as_ref(),
        b"fill"
    );
    assert_eq!(
        slow_rx.recv().await.expect("slow second").data.as_ref(),
        b"second"
    );

    let report = publisher.await.expect("publisher task");
    assert_eq!(report.delivered, 2);
    assert_eq!(report.dropped, 0);
    assert_eq!(report.failed, 0);
}

/// The bounded/drop policy remains available as an explicit opt-in.
#[tokio::test]
async fn opt_in_drop_policy_still_works() {
    let broker = Broker::with_policy(SlowClientPolicy::Drop);
    assert_eq!(broker.policy(), SlowClientPolicy::Drop);

    let client = Client::with_capacity(1).shared();
    client.subscribe(["users/rec1"]);
    broker.register(Arc::clone(&client));
    let _receiver = client.take_receiver().expect("receiver");

    assert_eq!(broker.broadcast("users/rec1?", "1").await.delivered, 1);
    let report = broker.broadcast("users/rec1?", "2").await;

    assert_eq!(report.dropped, 1);
    assert_eq!(report.delivered, 0);
    assert_eq!(report.timed_out, 0);
    assert!(broker.contains(client.id()));
    assert!(!client.is_discarded());
    assert_eq!(broker.metrics().messages_dropped, 1);
}

/// An opt-in wait deadline bounds the blocking default: the stalled client is
/// disconnected and the abandonment is counted, so a dead connection cannot pin
/// a publishing task forever.
#[tokio::test(start_paused = true)]
async fn opt_in_wait_deadline_disconnects_a_stalled_client() {
    let broker = Broker::new().with_wait_timeout(Some(Duration::from_secs(10)));
    assert_eq!(broker.wait_timeout(), Some(Duration::from_secs(10)));

    let client = Client::with_capacity(1).shared();
    client.subscribe(["users/rec1"]);
    broker.register(Arc::clone(&client));
    let _receiver = client.take_receiver().expect("receiver");

    // The first message fills the buffer, the second one starts waiting.
    assert_eq!(broker.broadcast("users/rec1?", "1").await.delivered, 1);
    let report = broker.broadcast("users/rec1?", "2").await;

    assert_eq!(report.timed_out, 1);
    assert_eq!(report.disconnected, 1);
    assert!(!broker.contains(client.id()));
    assert!(client.is_discarded());
    assert_eq!(broker.metrics().clients_timed_out, 1);
    assert_eq!(broker.metrics().clients_disconnected, 1);
}
