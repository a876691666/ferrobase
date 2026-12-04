// id: rec-006
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_live.go#L92-L118
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     app.OnRecordAfterCreateSuccess("instances").BindFunc(func(e *core.RecordEvent) error {
//         l.bumpStatus(e.App, "", e.Record.GetString("status"))
//         return e.Next()
//     })
//     app.OnRecordAfterUpdateSuccess("instances").BindFunc(func(e *core.RecordEvent) error {
//         l.bumpStatus(e.App, e.Record.Original().GetString("status"), e.Record.GetString("status"))
//         return e.Next()
//     })
//     app.OnRecordAfterDeleteSuccess("instances").BindFunc(func(e *core.RecordEvent) error {
//         l.bumpStatus(e.App, e.Record.GetString("status"), "")
//         return e.Next()
//     })
//
// rust: the three after-success slots map one to one. PocketBase's
// `Original()` keeps the pre-write snapshot because its `dbx` UPDATE does not
// re-scan the model; Ferrobase's after-success event is hydrated from the row
// it wrote (the group docs list the measured payloads), so the update leg
// captures the stored row in `on_record_update` (`bind_before_snapshot`; the
// newer `event.original_str(...)` is the direct `Original()` spelling — the
// same value `Original()` returns — and the success handler reads the old
// status from it. Create/delete need no snapshot. The scenario asserts the
// exact transition triple a status counter would book.

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// `OnRecordAfterCreateSuccess("instances")`: books `"" -> status`.
///
/// Stateful (it owns the transition log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct InstanceCreateStatusHook {
    /// `(lifecycle action, status before, status after)`.
    log: Log<(&'static str, String, String)>,
}

#[ferrobase_hook_derive::hook(
    module = "instances",
    RecordCreateSuccess,
    tags = ["instances"]
)]
impl Hook<RecordEvent> for InstanceCreateStatusHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let to = ctx.event().record.get_str("status");
        self.log
            .lock()
            .expect("status log")
            .push(("create", String::new(), to));
        Ok(())
    }
}

/// `OnRecordAfterUpdateSuccess("instances")`: books `snapshot -> status`.
///
/// Stateful (it owns the transition log and the before-snapshot map), so it is
/// bound through the generated `*_with_instance` function instead of a
/// `default` install.
struct InstanceUpdateStatusHook {
    /// `(lifecycle action, status before, status after)`.
    log: Log<(&'static str, String, String)>,
    /// Stored rows captured by `on_record_update` before the write.
    snapshots: Snapshots,
}

#[ferrobase_hook_derive::hook(
    module = "instances",
    RecordUpdateSuccess,
    tags = ["instances"]
)]
impl Hook<RecordEvent> for InstanceUpdateStatusHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let id = event.record.id().to_owned();
        let to = event.record.get_str("status");
        let before = snapshot_of(&self.snapshots, &id);
        let from = before
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.log
            .lock()
            .expect("status log")
            .push(("update", from, to));
        Ok(())
    }
}

/// `OnRecordAfterDeleteSuccess("instances")`: books `status -> ""`.
///
/// Stateful (it owns the transition log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct InstanceDeleteStatusHook {
    /// `(lifecycle action, status before, status after)`.
    log: Log<(&'static str, String, String)>,
}

#[ferrobase_hook_derive::hook(
    module = "instances",
    RecordDeleteSuccess,
    tags = ["instances"]
)]
impl Hook<RecordEvent> for InstanceDeleteStatusHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let from = ctx.event().record.get_str("status");
        self.log
            .lock()
            .expect("status log")
            .push(("delete", from, String::new()));
        Ok(())
    }
}

#[tokio::test]
async fn rec_006_bump_status_counters_after_instance_writes() {
    // `(lifecycle action, status before, status after)`.
    let transitions: Log<(&'static str, String, String)> = Arc::default();
    let asserted = Arc::clone(&transitions);
    let snapshots: Snapshots = Arc::default();
    let app = boot_with_app(move |app| {
        instance_create_status_hook_with_instance_record_create_success(
            app.hooks_mut(),
            InstanceCreateStatusHook {
                log: Arc::clone(&transitions),
            },
        );
        bind_before_snapshot(app.hooks_mut(), "instances", Arc::clone(&snapshots));
        instance_update_status_hook_with_instance_record_update_success(
            app.hooks_mut(),
            InstanceUpdateStatusHook {
                log: Arc::clone(&transitions),
                snapshots: Arc::clone(&snapshots),
            },
        );
        instance_delete_status_hook_with_instance_record_delete_success(
            app.hooks_mut(),
            InstanceDeleteStatusHook {
                log: Arc::clone(&transitions),
            },
        );
    })
    .await;
    create_base(&app, "instances", vec![Field::text("status")]).await;

    let reply = post_json(
        &app,
        "/api/collections/instances/records",
        json!({"status": "starting"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let id = reply.json()["id"].as_str().expect("created id").to_owned();

    let reply = patch_json(
        &app,
        &format!("/api/collections/instances/records/{id}"),
        json!({"status": "running"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(reply.json()["status"], "running");

    let reply = delete_as(
        &app,
        &format!("/api/collections/instances/records/{id}"),
        None,
    )
    .await;
    assert_eq!(reply.status, 204, "delete response: {}", reply.text());

    assert_eq!(
        take(&asserted),
        vec![
            ("create", String::new(), "starting".to_owned()),
            ("update", "starting".to_owned(), "running".to_owned()),
            ("delete", "running".to_owned(), String::new()),
        ],
        "each after-success slot must book the transition it observes"
    );
}
