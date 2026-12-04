// id: mod-004
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/realtime.go#L459-L481
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
//
// go (quoted verbatim, MIT, 23 lines):
//
//	// delete: dry cache
//	app.OnModelDelete().Bind(&hook.Handler[*core.ModelEvent]{
//		Func: func(e *core.ModelEvent) error {
//			record := realtimeResolveRecord(e.App, e.Model, "")
//			if record != nil {
//				// note: use the outside scoped app instance for the access checks so that the API rules
//				// are performed out of the delete transaction ensuring that they would still work even if
//				// a cascade-deleted record's API rule relies on an already deleted parent record
//				err := realtimeBroadcastRecord(e.App, "delete", record, true, app)
//				if err != nil {
//					app.Logger().Debug(
//						"Failed to dry cache record delete",
//						slog.String("id", record.Id),
//						slog.String("collectionName", record.Collection().Name),
//						slog.String("error", err.Error()),
//					)
//				}
//			}
//
//			return e.Next()
//		},
//		Priority: 99, // execute as later as possible
//	})
//
// Behaviour: the delete broadcast is *prepared before* the row is removed
// ("dry cache"), so access rules and expansion still see the record, and it is
// sent only after the delete succeeds. Priority 99 makes the handler run as late
// as possible, after every other `OnModelDelete` handler.
//
// Ferrobase mapping: Ferrobase prepares the delete broadcast while the row still
// exists and sends it only if the delete commits. The slot is
// `on_model_delete` with the collection name tag and priority 99; the scenario
// binds an early observer (priority 0) and the late one (priority 99) to pin the
// order, reads the still-present row from the late handler, then asserts the
// subscribed client receives the `delete` message and the row is gone.

use std::time::Duration;

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelEvent};
use ferrobase_schema::Field;
use ferrobase_testkit::TestServer;
use serde_json::json;

use crate::{boot_with_app, create_base, get};

use super::{Log, RealtimeStream, delete, push, seed, snapshot};

/// The late (priority 99) delete observer: reads the still-present row.
struct LateDeleteObserver {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "mod_004",
    ModelDelete,
    tags = ["devices"],
    priority = 99
)]
impl Hook<ModelEvent> for LateDeleteObserver {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let record = ctx.event().model.as_record().cloned();
        let Ok(app) = ctx.app() else {
            return Ok(());
        };
        if let Some(record) = record {
            let id = record.id().to_owned();
            // The "dry cache" contract: the row is still there when the late
            // delete handler runs, so the pre-delete access checks and
            // expansion could still read it. The delete body is the chain's
            // terminal element, so it has not run yet.
            let key = id.clone();
            let exists: i64 = app
                .db()
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM devices WHERE id = ?1",
                        [key.as_str()],
                        |row| row.get::<_, i64>(0),
                    )
                })
                .await
                .expect("count the row from the model-delete handler");
            push(&self.log, format!("late:{id}:exists={exists}"));
        }
        // The Go handler returns `e.Next()`, so both handlers and the delete
        // body sit in one chain (`tools/hook/hook.go:152-173`).
        ctx.next().await
    }
}

/// The early (priority 0) delete observer.
struct EarlyDeleteObserver {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "mod_004",
    ModelDelete,
    tags = ["devices"],
    priority = 0
)]
impl Hook<ModelEvent> for EarlyDeleteObserver {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let line = ctx
            .event()
            .model
            .as_record()
            .map(|record| format!("early:{}", record.id()));
        if let Some(line) = line {
            push(&self.log, line);
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn mod_004_dry_realtime_cache_before_model_delete() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        // Bound first, but priority 99 sorts it after the priority-0 handler.
        late_delete_observer_with_instance_model_delete(
            app.hooks_mut(),
            LateDeleteObserver { log: log.clone() },
        );
        early_delete_observer_with_instance_model_delete(
            app.hooks_mut(),
            EarlyDeleteObserver { log: log.clone() },
        );
    })
    .await;

    create_base(&app, "devices", vec![Field::text("name")]).await;
    let id = seed(&app, "devices", json!({"name": "server"})).await;

    // Subscribe before the delete: the dry-cache broadcast targets connected
    // clients only. The client comes from the production realtime endpoint, as
    // in mod-003.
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
        .subscribe(["devices/*"]);

    let reply = delete(&app, &format!("/api/collections/devices/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "delete response: {}",
        reply.text()
    );

    assert_eq!(
        snapshot(&seen),
        [format!("early:{id}"), format!("late:{id}:exists=1")],
        "priority 99 must run after priority 0, with the row still present"
    );

    let frame = sse.next_event("devices/*").await;
    let data_line = frame
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .expect("the SSE frame carries a data line");
    let data: serde_json::Value =
        serde_json::from_str(data_line).expect("broadcast payload is JSON");
    assert_eq!(data["action"], json!("delete"));
    assert_eq!(data["record"]["id"], json!(id));
    assert_eq!(data["record"]["name"], json!("server"));

    let reply = get(&app, &format!("/api/collections/devices/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NOT_FOUND,
        "the row must be gone after the delete: {}",
        reply.text()
    );
}
