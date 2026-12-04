// id: spec-platform-realtime-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/realtime.go#L595
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/realtime.go:595 (`realtimeBroadcastRecord`: topics are
//         `collection/id` or `collection/*`, the per-record access rule is
//         re-checked against the client's auth (viewRule for record topics,
//         listRule for wildcard topics) and create/update/delete are all sent
//         under the same raw subscription name).
//
// design intent (from the PocketBase source): a subscription is an access
// request, not an entitlement. For every record event the server rebuilds the
// six prefixes (`<name|id>/<recordId>?`, `<name|id>/*?`, `<name|id>?`), finds
// the client's matching subscriptions and runs the collection rule before
// queueing a message. A guest subscribed to `posts/*` therefore receives only
// records the list rule allows — a record it could not `GET` never reaches its
// stream — while `posts/<id>` is scoped to one record and checked against the
// view rule.
//
// Ferrobase mapping: `prepare_record_broadcast` in
// `crates/ferrobase-api/src/records.rs` mirrors that prefix table and rule
// choice, and `subscription_can_access` denies the frame instead of sending a
// redacted one. The scenario asserts all three observable halves: a public
// create arrives, a private create is filtered out (and is a REST `404` for the
// same guest), and a record-topic subscriber receives only its own id.

use ferrobase_schema::Field;
use http::Method;
use serde_json::json;

use crate::{get, post_json};

use super::{
    connect_client_id, create_with_rules, frame_data, post_subscribe, request_with_token,
    start_server, start_sse,
};

// id: spec-platform-realtime-003
#[tokio::test]
async fn spec_platform_realtime_003_topics_apply_list_and_view_rules() {
    let app = crate::boot().await;
    create_with_rules(
        &app,
        "posts",
        vec![Field::text("title"), Field::bool("secret")],
        |collection| {
            // Wildcard subscriptions are checked against the list rule (public
            // records only); record subscriptions against the view rule.
            collection.list_rule = Some("secret = false".to_owned());
            collection.view_rule = Some("secret = false".to_owned());
        },
    )
    .await;

    let server = start_server(&app).await;

    // A guest subscribed to the collection wildcard.
    let mut wildcard = start_sse(&server).await;
    let wildcard_id = connect_client_id(&wildcard.next_frame().await);
    let reply = post_subscribe(&server, &wildcard_id, &["posts/*"], None).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());
    let broker = app.app().realtime_broker();
    let wildcard_client = broker
        .client_by_id(&wildcard_id)
        .expect("registered wildcard client");
    let mut wildcard_keys: Vec<String> = wildcard_client.subscriptions().into_keys().collect();
    wildcard_keys.sort();
    assert_eq!(wildcard_keys, ["posts/*".to_owned()]);

    // 1. A public record passes the list rule and is delivered as `create`.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "public", "secret": false }),
    )
    .await;
    assert_eq!(reply.status, 200, "public create: {}", reply.text());
    let public_id = reply.json()["id"]
        .as_str()
        .expect("public record id")
        .to_owned();

    let frame = wildcard.next_frame().await;
    assert!(
        frame.contains("event:posts/*"),
        "the event name is the raw subscription: {frame:?}"
    );
    let data = frame_data(&frame);
    assert_eq!(data["action"], json!("create"));
    assert_eq!(data["record"]["id"], json!(public_id));
    assert_eq!(data["record"]["title"], json!("public"));

    // 2. A private record fails the list rule: no frame is queued at all.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "private", "secret": true }),
    )
    .await;
    assert_eq!(reply.status, 200, "private create: {}", reply.text());
    let private_id = reply.json()["id"]
        .as_str()
        .expect("private record id")
        .to_owned();
    assert!(
        wildcard
            .next_frame_within(std::time::Duration::from_millis(300))
            .await
            .is_none(),
        "a record the guest cannot list must not be broadcast"
    );

    // The filter matches the REST contract for the same guest.
    let reply = get(
        &app,
        &format!("/api/collections/posts/records/{private_id}"),
    )
    .await;
    assert_eq!(
        reply.status,
        404,
        "the guest cannot GET the filtered record either: {}",
        reply.text()
    );

    // 3. A record-topic subscription is scoped to exactly one id.
    let mut record_topic = start_sse(&server).await;
    let record_topic_id = connect_client_id(&record_topic.next_frame().await);
    let record_subscription = format!("posts/{public_id}");
    let reply = post_subscribe(
        &server,
        &record_topic_id,
        &[record_subscription.as_str()],
        None,
    )
    .await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());

    // Another public record reaches the wildcard subscriber, not the
    // record-topic one.
    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "another public", "secret": false }),
    )
    .await;
    assert_eq!(reply.status, 200, "create: {}", reply.text());
    let another_id = reply.json()["id"].as_str().expect("record id").to_owned();
    let frame = wildcard.next_frame().await;
    assert_eq!(frame_data(&frame)["record"]["id"], json!(another_id));
    assert!(
        record_topic
            .next_frame_within(std::time::Duration::from_millis(300))
            .await
            .is_none(),
        "posts/<id> must ignore every other record id"
    );

    // 4. An update to the subscribed record arrives under `posts/<id>`.
    let reply = request_with_token(
        &app,
        Method::PATCH,
        &format!("/api/collections/posts/records/{public_id}"),
        Some(json!({ "title": "updated" })),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "update: {}", reply.text());

    let frame = wildcard.next_frame().await;
    assert!(frame.contains("event:posts/*"), "{frame:?}");
    let data = frame_data(&frame);
    assert_eq!(data["action"], json!("update"));
    assert_eq!(data["record"]["title"], json!("updated"));

    let frame = record_topic.next_frame().await;
    assert!(
        frame.contains(&format!("event:posts/{public_id}")),
        "the record subscription keeps its raw topic as the event name: {frame:?}"
    );
    let data = frame_data(&frame);
    assert_eq!(data["action"], json!("update"));
    assert_eq!(data["record"]["id"], json!(public_id));

    wildcard.close().await;
    record_topic.close().await;
    server.shutdown().await;
}
