// id: spec-platform-realtime-004
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/realtime.go#L676
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/realtime.go:676 (`realtimeBroadcastRecord` builds the payload
//         with `record.Fresh()`, applies the subscription's `?expand=` through
//         the normal expand resolver and projects it through the same
//         `?fields=` picker the REST endpoints use; a picker error keeps the
//         whole record).
//
// design intent (from the PocketBase source): realtime payload shaping is not a
// separate dialect — the per-subscription options
// (`?options={"query":{"expand":"author","fields":"id,title"}}`) feed the same
// expand and picker code as `GET /api/collections/.../records`. Expand is
// resolved against the subscriber's auth (target view rules still apply), then
// `fields` projects the result; an unparsable/missing option list simply means
// "no shaping", so the frame carries the whole record.
//
// Ferrobase mapping: `subscription_record_data` (in
// `crates/ferrobase-api/src/records.rs`) removes any request-inherited
// `expand`, runs `expand_record` with the subscription's mock request and auth,
// then `crate::pick_fields::pick_fields`; on a picker error the unpicked record
// is kept. The scenario pins expand, projection and the invalid-options
// fallback, and asserts the SSE event name stays the raw subscription string
// (options included), as PocketBase does.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, post_json};

use super::{connect_client_id, frame_data, post_subscribe, start_server, start_sse};

// id: spec-platform-realtime-004
#[tokio::test]
async fn spec_platform_realtime_004_subscription_options_shape_the_record_payload() {
    let app = crate::boot().await;
    let authors = create_base(&app, "authors", vec![Field::text("name")]).await;
    create_base(
        &app,
        "posts",
        vec![
            Field::text("title"),
            Field::text("body"),
            Field::relation("author", authors.id.clone(), 1),
        ],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/authors/records",
        json!({ "name": "ann" }),
    )
    .await;
    assert_eq!(reply.status, 200, "author seed: {}", reply.text());
    let author_id = reply.json()["id"]
        .as_str()
        .expect("author record id")
        .to_owned();

    let server = start_server(&app).await;

    // 1. `?expand=author` resolves the relation on the broadcast record.
    let mut expanded = start_sse(&server).await;
    let expanded_id = connect_client_id(&expanded.next_frame().await);
    let expand_subscription = r#"posts/*?options={"query":{"expand":"author"}}"#;
    let reply = post_subscribe(&server, &expanded_id, &[expand_subscription], None).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "with author", "body": "text", "author": author_id }),
    )
    .await;
    assert_eq!(reply.status, 200, "post create: {}", reply.text());
    let post_id = reply.json()["id"].as_str().expect("post id").to_owned();

    let frame = expanded.next_frame().await;
    assert!(
        frame.contains(&format!("event:{expand_subscription}")),
        "the event name is the raw subscription (options included): {frame:?}"
    );
    let data = frame_data(&frame);
    assert_eq!(data["record"]["id"], json!(post_id));
    assert_eq!(
        data["record"]["expand"]["author"]["id"],
        json!(author_id),
        "the subscription's expand reaches the SSE payload: {frame:?}"
    );
    assert_eq!(data["record"]["expand"]["author"]["name"], json!("ann"));

    // 2. `?fields=id,title` projects the payload like the REST picker.
    let mut projected = start_sse(&server).await;
    let projected_id = connect_client_id(&projected.next_frame().await);
    let fields_subscription = r#"posts/*?options={"query":{"fields":"id,title"}}"#;
    let reply = post_subscribe(&server, &projected_id, &[fields_subscription], None).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "projected", "body": "must be dropped" }),
    )
    .await;
    assert_eq!(reply.status, 200, "post create: {}", reply.text());
    let projected_post = reply.json()["id"].as_str().expect("post id").to_owned();

    let frame = projected.next_frame().await;
    assert!(
        frame.contains(&format!("event:{fields_subscription}")),
        "{frame:?}"
    );
    let data = frame_data(&frame);
    let record = data["record"].as_object().expect("record object");
    assert_eq!(data["record"]["id"], json!(projected_post));
    assert_eq!(data["record"]["title"], json!("projected"));
    assert!(
        !record.contains_key("body"),
        "the picker drops every unlisted field: {frame:?}"
    );
    assert!(
        !record.contains_key("expand"),
        "no expand was requested, so none may appear: {frame:?}"
    );

    // 3. An invalid options payload falls back to the full record.
    let mut fallback = start_sse(&server).await;
    let fallback_id = connect_client_id(&fallback.next_frame().await);
    let invalid_subscription = "posts/*?options=not-json";
    let reply = post_subscribe(&server, &fallback_id, &[invalid_subscription], None).await;
    assert_eq!(
        reply.status,
        204,
        "invalid options are ignored, not rejected: {}",
        reply.text()
    );

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "fallback", "body": "kept", "author": author_id }),
    )
    .await;
    assert_eq!(reply.status, 200, "post create: {}", reply.text());

    let frame = fallback.next_frame().await;
    assert!(
        frame.contains(&format!("event:{invalid_subscription}")),
        "{frame:?}"
    );
    let data = frame_data(&frame);
    assert_eq!(data["record"]["title"], json!("fallback"));
    assert_eq!(
        data["record"]["body"],
        json!("kept"),
        "invalid options keep the whole record"
    );
    assert_eq!(
        data["record"]["author"],
        json!(author_id),
        "the relation value still rides along without expand"
    );

    expanded.close().await;
    projected.close().await;
    fallback.close().await;
    server.shutdown().await;
}
