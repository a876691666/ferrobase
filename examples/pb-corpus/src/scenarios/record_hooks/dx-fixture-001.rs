//! dx-fixture-001 — the corpus setup written once with the testkit primitives.
//!
//! This scenario exists to prove the DX ticket D2 primitives (`Fixture`,
//! `SseClient`, `Multipart`) reproduce an **already covered** observable result
//! instead of inventing a new contract. It lives in the `record_hooks` group per
//! the ticket, but the two assertions it pins belong to other groups:
//!
//! * `files_batch/spec_files_001.rs` — `POST /api/collections/media/records`
//!   with a multipart body answers `200`, stores the upload under
//!   PocketBase's `<name>_<id>.<ext>` name, and a fresh `GET` reads that same
//!   name back.
//! * `realtime/spec_realtime_002.rs` — a client subscribed to `posts/*` receives
//!   exactly one frame per created record, shaped
//!   `id:<clientId>\nevent:posts/*\ndata:{"action":"create","record":{...}}`.
//!
//! What the testkit replaces (line counts from `.scratch/pb-corpus/dx-audit.md`
//! §X and its Top-20 table):
//!
//! * [`Fixture`] replaces `boot`/`create_base`/`start_server` plus the five
//!   `create_auth_collection` and seven `seed_superuser` copies, and creates
//!   every collection with public rules so the record endpoints cannot 403.
//! * [`SseClient`] replaces the 240-line hand-written `SseConnection` (socket,
//!   header scan, chunked-transfer decoder, frame splitter) with `connect`,
//!   `subscribe` and `next_event`.
//! * [`Multipart`] replaces the 61-line `multipart_body` + `post_multipart`
//!   pair with one builder whose bytes match Go's `multipart.Writer`.

use std::time::Duration;

use ferrobase_testkit::{Fixture, Multipart, SseClient};
use serde_json::json;

// id: dx-fixture-001
#[tokio::test]
async fn dx_fixture_001_upload_and_realtime_broadcast_through_the_fixture() {
    // One fixture replaces: boot the app, create two collections, start the
    // loopback server and seed a superuser. Both collections are public, which
    // is the fixture's "no 403" default.
    let context = Fixture::new()
        .await
        .expect("boot the dx-fixture app")
        .collection("media", |fields| {
            fields.text("title").required().file("cover", 1);
        })
        .collection("posts", |fields| {
            fields.text("title");
        })
        .run()
        .await
        .expect("run the dx-fixture app");

    // --- realtime side: SseClient replaces the 240-line reader -------------
    let mut sse = SseClient::connect(&context.server)
        .await
        .expect("open the realtime stream");
    assert_eq!(sse.status(), 200, "the handshake is the SSE response");
    assert_eq!(
        sse.connect_event().event_name(),
        "PB_CONNECT",
        "connect consumes the documented first frame"
    );
    assert_eq!(
        sse.connect_event().json(),
        json!({ "clientId": sse.client_id() }),
        "PB_CONNECT carries exactly the client id"
    );
    let reply = sse
        .subscribe(&["posts/*"])
        .await
        .expect("subscribe to posts");
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());

    // --- upload side: Multipart replaces the hand-written body ------------
    let mut multipart = Multipart::new();
    multipart.field("title", "photo").file(
        "cover",
        "photo.png",
        "image/png",
        b"\x89PNG\r\n\x1a\n".as_slice(),
    );
    let reply = context
        .post_multipart("/api/collections/media/records", &multipart)
        .await
        .expect("upload the multipart body");
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let uploaded = reply.json();
    assert_eq!(uploaded["title"], "photo", "the text field round-trips");
    assert_eq!(uploaded["collectionName"], "media");
    let stored = uploaded["cover"]
        .as_str()
        .expect("a single-file field returns the stored name");
    assert!(
        stored.starts_with("photo_") && stored.ends_with(".png"),
        "PocketBase's stored name shape: {stored}"
    );

    // The upload is not only echoed: a fresh GET reads the same stored name.
    let media_id = uploaded["id"].as_str().expect("the upload carries the id");
    let reply = context
        .get(&format!("/api/collections/media/records/{media_id}"))
        .await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(
        reply.json()["cover"],
        json!(stored),
        "the stored file name is persisted"
    );

    // --- one create, one broadcast frame, PocketBase's wire shape ---------
    let reply = context
        .post_json("/api/collections/posts/records", json!({ "title": "live" }))
        .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();

    let event = sse
        .next_event(Duration::from_secs(2))
        .await
        .expect("one broadcast frame");
    assert_eq!(
        event.event_name(),
        "posts/*",
        "the event name is the subscribed topic"
    );
    assert_eq!(
        event.id.as_deref(),
        Some(sse.client_id()),
        "the frame id is the client id"
    );
    assert_eq!(
        event.json(),
        json!({ "action": "create", "record": created }),
        "the frame data is exactly the documented create broadcast"
    );
    // One `id:`, one `event:` and one `data:` line, terminated by a blank line
    // (PocketBase's SSE framing, `apis/realtime.go`).
    let lines: Vec<&str> = event.raw.lines().collect();
    assert_eq!(lines.len(), 4, "unexpected frame framing: {:?}", event.raw);
    assert!(lines[0].starts_with("id:"), "{:?}", event.raw);
    assert_eq!(lines[1], "event:posts/*");
    assert!(lines[2].starts_with("data:"), "{:?}", event.raw);
    assert_eq!(lines[3], "", "the frame ends with a blank line");
    assert!(event.raw.ends_with("\n\n"), "{:?}", event.raw);

    // The subscription list has exactly one match: no duplicate frame.
    assert!(
        sse.next_event(Duration::from_millis(200)).await.is_none(),
        "a single create writes a single frame for this subscription"
    );

    sse.close().await;
    context.shutdown().await;
}
