// id: mod-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/realtime.go#L419-L437
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
//
// go (quoted verbatim, MIT, 19 lines):
//
//	app.OnModelAfterCreateSuccess().Bind(&hook.Handler[*core.ModelEvent]{
//		Func: func(e *core.ModelEvent) error {
//			record := realtimeResolveRecord(e.App, e.Model, "")
//			if record != nil {
//				err := realtimeBroadcastRecord(e.App, "create", record, false)
//				if err != nil {
//					app.Logger().Debug(
//						"Failed to broadcast record create",
//						slog.String("id", record.Id),
//						slog.String("collectionName", record.Collection().Name),
//						slog.String("error", err.Error()),
//					)
//				}
//			}
//
//			return e.Next()
//		},
//		Priority: -99,
//	})
//
// Behaviour: PocketBase registers its own realtime broadcast at the model
// after-create-success slot with priority -99. A committed record therefore
// fans out one `create` message to every subscribed client, and the slot itself
// observes the same stored model.
//
// Ferrobase mapping: the shared record pipeline broadcasts adjacent to
// `on_model_after_create_success`, so the slot sees the committed row and a
// client subscribed to `posts/*` receives the same wire message
// (`{record, action:"create"}`). Priority -99 is PocketBase's built-in priority.
// The test asserts the slot payload, the delivered broker message and the
// stored row, not just that a handler was registered.

use std::time::Duration;

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelEvent};
use ferrobase_schema::Field;
use ferrobase_testkit::TestServer;
use serde_json::json;

use crate::{boot_with_app, create_base, get, post_json};

use super::{Log, RealtimeStream, base_collection_id, push, snapshot};

/// The deterministic id of the `posts` base collection.
///
/// `Collection::new_base` derives it from the collection type and name, so the
/// id is known before the collection exists — that is what makes an id-tagged
/// binding testable. `#[hook]` tags are literals, so the value is spelled out
/// here and the test re-derives it with [`base_collection_id`] to prove the two
/// agree.
const POSTS_COLLECTION_ID: &str = "pbc_1125843985";

/// Observes the committed row at PocketBase's built-in priority `-99`.
struct ModelCreateObserver {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "mod_003",
    ModelAfterCreateSuccess,
    tags = ["pbc_1125843985"],
    priority = -99
)]
impl Hook<ModelEvent> for ModelCreateObserver {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let Some(record) = ctx.event().model.as_record() else {
            // The collection-save half of the same slot carries a
            // `ModelValue::Collection`, which the Go hook filters out.
            return Ok(());
        };
        let line = format!("after:create:{}:{}", record.id(), record.get_str("title"));
        push(&self.log, line);
        Ok(())
    }
}

#[tokio::test]
async fn mod_003_broadcast_model_create_after_success() {
    let seen: Log = Log::default();
    let hook_log = seen.clone();
    // The tag is the collection *id* here (the other half of Ferrobase's
    // `[name, id]` dual tag), so the handler also proves id-tagged binding. The
    // literal above must be the id `Collection::new_base("posts")` derives.
    assert_eq!(base_collection_id("posts"), POSTS_COLLECTION_ID);
    let app = boot_with_app(move |app| {
        // PocketBase's built-in handler runs at priority -99; binding at the
        // same priority proves the slot is observable without changing order.
        model_create_observer_with_instance_model_after_create_success(
            app.hooks_mut(),
            ModelCreateObserver { log: hook_log },
        );
    })
    .await;

    create_base(&app, "posts", vec![Field::text("title")]).await;

    // A realtime broadcast is only prepared when the broker has a client. Open
    // the production `GET /api/realtime` stream on a loopback server, then
    // subscribe the client it registers (`Client` is not a package dependency,
    // so the broker's own registry supplies the handle).
    let server = TestServer::start(&app)
        .await
        .expect("start the pb-corpus realtime test server");
    let mut sse = RealtimeStream::open(server.addr()).await;
    let broker = app.app().realtime_broker();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let client_id = loop {
        if let Some((id, _)) = broker.clients().into_iter().next() {
            break id;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the realtime client did not register"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    broker
        .client_by_id(&client_id)
        .expect("the connected client is registered")
        .subscribe(["posts/*"]);

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "hello"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "create response: {}",
        reply.text()
    );
    let id = reply.json()["id"]
        .as_str()
        .expect("the create response carries the id")
        .to_owned();

    assert_eq!(
        snapshot(&seen),
        [format!("after:create:{id}:hello")],
        "the model after-success slot must observe the committed row exactly once"
    );

    // The Go hook's observable effect: one `create` event for `posts/*`.
    let frame = sse.next_event("posts/*").await;
    let data_line = frame
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .expect("the SSE frame carries a data line");
    let data: serde_json::Value =
        serde_json::from_str(data_line).expect("broadcast payload is JSON");
    assert_eq!(data["action"], json!("create"));
    assert_eq!(data["record"]["id"], json!(id));
    assert_eq!(data["record"]["title"], json!("hello"));

    // The slot observed the stored row, not a pre-write copy.
    let reply = get(&app, &format!("/api/collections/posts/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "view response: {}",
        reply.text()
    );
    assert_eq!(reply.json()["title"], json!("hello"));
}
