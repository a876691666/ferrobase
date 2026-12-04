// id: spec-platform-realtime-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/realtime.go#L192
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/realtime.go:192 (`realtimeSetSubscriptions`: the submitted list
//         replaces the previous set atomically, the form allows up to 1000
//         topics of at most 2500 chars, an unknown client id is 404 and an auth
//         change on an already-authenticated client is 403; a success is 204).
//
// design intent (from the PocketBase source): `POST /api/realtime` is a
// set-operation, never an append. The endpoint resolves the client first (404
// `Missing or invalid client id.`), then enforces the auth transition
// (`clientAuth != nil && !isSameAuth` → 403 with the exact
// "The current and the previous request authorization don't match." envelope)
// *before* the subscribe event exists, and only then replaces the whole list and
// answers `204 No Content`. Validation runs in field order: `clientId` (1..=255)
// before `subscriptions` (≤1000 entries, each ≤2500 chars).
//
// Ferrobase mapping: `ferrobase_api::realtime::subscribe` does the same in the
// same order; `Broker::update_subscriptions` stores the new auth identity and
// replaces every previous subscription. The scenario pins the observable
// states: 204 + delivered event, replacement (old topic silent, new topic
// delivers), the 1000/1001 boundary, the 404 envelope, and the guest→auth
// upgrade followed by the forbidden auth change.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, post_json};

use super::{
    connect_client_id, frame_data, login_token, post_subscribe, register_user, start_server,
    start_sse, wait_until,
};

/// Sorted raw subscription strings of a broker client.
///
/// The realtime crate is not a direct dependency of `pb-corpus`, so the helper
/// stays a macro: the typed `Client` is only ever reached through the broker's
/// return value and never named here.
macro_rules! sorted_subscriptions {
    ($client:expr) => {{
        let mut keys: Vec<String> = $client.subscriptions().into_keys().collect();
        keys.sort();
        keys
    }};
}

#[tokio::test]
async fn spec_platform_realtime_002_post_replaces_subscriptions_and_guards_auth() {
    let app = crate::boot().await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    create_base(&app, "notes", vec![Field::text("title")]).await;

    // Two real users: the auth transition allows guest→auth and same-auth only.
    let alice_id = register_user(&app, "realtime-set-alice@corpus.local").await;
    register_user(&app, "realtime-set-bob@corpus.local").await;
    let alice_token = login_token(&app, "realtime-set-alice@corpus.local").await;
    let bob_token = login_token(&app, "realtime-set-bob@corpus.local").await;

    let server = start_server(&app).await;
    let mut sse = start_sse(&server).await;
    let client_id = connect_client_id(&sse.next_frame().await);
    let broker = app.app().realtime_broker();
    let client = broker.client_by_id(&client_id).expect("registered client");

    // 1. A first list is applied and delivers its record events.
    let reply = post_subscribe(&server, &client_id, &["posts/*"], None).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());
    assert!(reply.body.is_empty(), "204 carries no body");
    assert_eq!(sorted_subscriptions!(client), ["posts/*".to_owned()]);

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "first post" }),
    )
    .await;
    assert_eq!(reply.status, 200, "post create: {}", reply.text());
    let frame = sse.next_frame().await;
    assert!(frame.contains("event:posts/*"), "{frame:?}");
    assert_eq!(frame_data(&frame)["action"], json!("create"));

    // 2. A second POST replaces the whole set atomically.
    let reply = post_subscribe(&server, &client_id, &["notes/*"], None).await;
    assert_eq!(reply.status, 204, "replace response: {}", reply.text());
    assert_eq!(sorted_subscriptions!(client), ["notes/*".to_owned()]);
    assert!(!client.has_subscription("posts/*"));

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "must not arrive" }),
    )
    .await;
    assert_eq!(reply.status, 200, "post create: {}", reply.text());
    assert!(
        sse.next_frame_within(std::time::Duration::from_millis(300))
            .await
            .is_none(),
        "the replaced posts/* subscription must stay silent"
    );

    let reply = post_json(
        &app,
        "/api/collections/notes/records",
        json!({ "title": "replacement arrived" }),
    )
    .await;
    assert_eq!(reply.status, 200, "note create: {}", reply.text());
    let frame = sse.next_frame().await;
    assert!(frame.contains("event:notes/*"), "{frame:?}");
    assert_eq!(
        frame_data(&frame)["record"]["title"],
        json!("replacement arrived")
    );

    // 3. Exactly 1000 topics are accepted; 1001 is a validation 400.
    let max_topics: Vec<String> = (0..1000).map(|index| format!("bulk/{index}")).collect();
    let max_refs: Vec<&str> = max_topics.iter().map(String::as_str).collect();
    let reply = post_subscribe(&server, &client_id, &max_refs, None).await;
    assert_eq!(
        reply.status,
        204,
        "1000 subscriptions are inside the form limit: {}",
        reply.text()
    );
    assert_eq!(client.subscription_count(), 1000);

    let too_many: Vec<String> = (0..=1000).map(|index| format!("bulk/{index}")).collect();
    let too_many_refs: Vec<&str> = too_many.iter().map(String::as_str).collect();
    let reply = post_subscribe(&server, &client_id, &too_many_refs, None).await;
    assert_eq!(reply.status, 400, "1001 topics must be rejected");
    let body = reply.json();
    assert_eq!(
        body["data"]["subscriptions"]["code"],
        json!("validation_length_too_long")
    );
    assert_eq!(
        body["data"]["subscriptions"]["message"],
        json!("The length must be no more than 1000.")
    );
    assert_eq!(
        client.subscription_count(),
        1000,
        "a rejected form must not change the applied set"
    );

    // 4. Unknown client id: PocketBase's exact 404 envelope, before the hook.
    let reply = post_subscribe(&server, "missing-client", &["posts/*"], None).await;
    assert_eq!(reply.status, 404, "unknown client: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({
            "status": 404,
            "message": "Missing or invalid client id.",
            "data": {},
        })
    );

    // 5. Guest→authenticated is the one allowed transition.
    let reply = post_subscribe(
        &server,
        &client_id,
        &["posts/*"],
        Some(alice_token.as_str()),
    )
    .await;
    assert_eq!(reply.status, 204, "auth upgrade: {}", reply.text());
    assert_eq!(client.auth_id().as_deref(), Some(alice_id.as_str()));
    assert_eq!(sorted_subscriptions!(client), ["posts/*".to_owned()]);

    // 6. A different auth record is rejected with the exact 403 envelope and
    //    leaves the previous auth + subscriptions untouched.
    let reply = post_subscribe(&server, &client_id, &["notes/*"], Some(bob_token.as_str())).await;
    assert_eq!(reply.status, 403, "auth change: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({
            "status": 403,
            "message": "The current and the previous request authorization don't match.",
            "data": {},
        })
    );
    assert_eq!(client.auth_id().as_deref(), Some(alice_id.as_str()));
    assert_eq!(sorted_subscriptions!(client), ["posts/*".to_owned()]);

    wait_until(|| broker.total_clients() == 1).await;
    sse.close().await;
    server.shutdown().await;
}
