// id: mod-005
// source: seriousm4x/UpSnap https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/pb.go#L103-L126
// license: MIT, commit 14b9e031d5a97728820fd978dac2fd78fc457005
//
// go (quoted verbatim, MIT, 24 lines):
//
//		// restart ping cronjobs or wake/shutdown cronjobs on model update
//		// add event hook before starting server.
//		// using this outside App.OnBeforeServe() would not work
//		app.OnModelAfterUpdateSuccess("settings_private", "devices").BindFunc(func(e *core.ModelEvent) error {
//			if e.Model.TableName() == "settings_private" {
//				cronjobs.SetPingJobs(app)
//			} else if e.Model.TableName() == "devices" {
//				// only restart wake/shutdown cronjobs if new model's cron changed
//				record := e.Model.(*core.Record)
//				newRecord := record.Fresh()
//				oldRecord := record.Original()
//
//				newWakeCron := newRecord.GetString("wake_cron")
//				newWakeCmd := newRecord.GetString("wake_cmd")
//				newWakeCronEnabled := newRecord.GetBool("wake_cron_enabled")
//				newShutdownCron := newRecord.GetString("shutdown_cron")
//				newShutdownCmd := newRecord.GetString("shutdown_cmd")
//				newShutdownCronEnabled := newRecord.GetBool("shutdown_cron_enabled")
//
//				oldWakeCron := oldRecord.GetString("wake_cron")
//				oldWakeCmd := oldRecord.GetString("wake_cmd")
//				oldWakeCronEnabled := oldRecord.GetBool("wake_cron_enabled")
//				oldShutdownCron := oldRecord.GetString("shutdown_cron")
//				oldShutdownCmd := oldRecord.GetString("shutdown_cmd")
//
// Behaviour: every device update is compared against the pre-update row; the
// ping jobs restart for `settings_private`, and the wake/shutdown cron jobs
// restart only when one of their six cron fields changed. An update that leaves
// them alone must not restart anything.
//
// v0.22- forward mapping: v0.22-'s chained
// `app.OnModelAfterUpdateSuccess("settings_private", "devices").BindFunc(fn)`
// becomes v0.42.3's
// `app.OnModelAfterUpdateSuccess("settings_private", "devices").
// Bind(&hook.Handler[*core.ModelEvent]{Func: fn})` (default priority); the tag
// list and `e.Model.TableName()` branch are unchanged. Ferrobase keeps the tag
// filter as `bind_tagged("devices", ..)`.
//
// Ferrobase deviation: the after-success event carries a record rehydrated from
// the committed row (`Record::from_data` marks that row as `original`), so
// `record.original()` there equals the new values, not Go's pre-update snapshot.
// This scenario keeps the observable behaviour by reading the stored row from
// `on_model_update` (which runs before the UPDATE) and comparing the six cron
// fields in the after-success slot. The missing pre-update `original()` is
// reported as a deviation, not papered over.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelEvent};
use ferrobase_schema::Field;
use serde_json::{Value, json};

use crate::{boot_with_app, create_base, get};

use super::{Log, patch_json, push, seed, snapshot};

/// The fields UpSnap compares before restarting the cron jobs: the six
/// wake/shutdown fields plus `ip` and `ping_cmd`.
const RESTART_FIELDS: [&str; 8] = [
    "wake_cron",
    "wake_cmd",
    "wake_cron_enabled",
    "shutdown_cron",
    "shutdown_cmd",
    "shutdown_cron_enabled",
    "ip",
    "ping_cmd",
];

/// Pre-update snapshots keyed by device id.
type Snapshots = Arc<Mutex<HashMap<String, Value>>>;

/// Returns `true` when one of [`RESTART_FIELDS`] differs between `previous`
/// and `current`.
fn fields_changed(previous: &Value, current: &serde_json::Map<String, Value>) -> bool {
    RESTART_FIELDS.iter().any(|field| {
        let Some(old) = previous.get(*field) else {
            return true;
        };
        current.get(*field) != Some(old)
    })
}

/// Reads the stored row before the UPDATE, while it is still the old one.
struct PreUpdateSnapshotHook {
    snapshots: Snapshots,
}

#[ferrobase_hook_derive::hook(
    module = "mod_005",
    ModelUpdate,
    tags = ["devices"],
    priority = -1
)]
impl Hook<ModelEvent> for PreUpdateSnapshotHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let id = ctx
            .event()
            .model
            .as_record()
            .map(|record| record.id().to_owned());
        let Ok(app) = ctx.app() else {
            return Ok(());
        };
        if let Some(id) = id {
            let key = id.clone();
            let row = app
                .db()
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT wake_cron, wake_cmd, wake_cron_enabled,
                                shutdown_cron, shutdown_cmd, shutdown_cron_enabled,
                                ip, ping_cmd
                           FROM devices WHERE id = ?1",
                        [key.as_str()],
                        |row| {
                            Ok(json!({
                                "wake_cron": row.get::<_, String>(0)?,
                                "wake_cmd": row.get::<_, String>(1)?,
                                "wake_cron_enabled": row.get::<_, bool>(2)?,
                                "shutdown_cron": row.get::<_, String>(3)?,
                                "shutdown_cmd": row.get::<_, String>(4)?,
                                "shutdown_cron_enabled": row.get::<_, bool>(5)?,
                                "ip": row.get::<_, String>(6)?,
                                "ping_cmd": row.get::<_, String>(7)?,
                            }))
                        },
                    )
                })
                .await
                .expect("load the device row in on_model_update");
            self.snapshots.lock().expect("snapshot map").insert(id, row);
        }
        // The save body is this chain's terminal element
        // (`core/db.go:262-336`): an observing handler still has to call
        // `e.Next()` (`tools/hook/hook.go:152-173`) or the UPDATE never runs.
        ctx.next().await
    }
}

/// Compares the committed row against the pre-update snapshot.
struct CronRestartHook {
    log: Log,
    snapshots: Snapshots,
}

#[ferrobase_hook_derive::hook(
    module = "mod_005",
    ModelAfterUpdateSuccess,
    tags = ["devices"]
)]
impl Hook<ModelEvent> for CronRestartHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let Some(record) = ctx.event().model.as_record() else {
            return Ok(());
        };
        let id = record.id().to_owned();
        let previous = self
            .snapshots
            .lock()
            .expect("snapshot map")
            .get(&id)
            .cloned();
        let line = if previous
            .as_ref()
            .is_some_and(|previous| fields_changed(previous, record.data().as_map()))
        {
            format!("restart:{id}")
        } else {
            format!("noop:{id}")
        };
        push(&self.log, line);
        Ok(())
    }
}

#[tokio::test]
async fn mod_005_restart_jobs_only_when_cron_fields_change() {
    let seen: Log = Log::default();
    let snapshots: Snapshots = Arc::new(Mutex::new(HashMap::new()));
    let hook_log = seen.clone();
    let hook_snapshots = Arc::clone(&snapshots);

    let app = boot_with_app(move |app| {
        pre_update_snapshot_hook_with_instance_model_update(
            app.hooks_mut(),
            PreUpdateSnapshotHook {
                snapshots: Arc::clone(&hook_snapshots),
            },
        );
        cron_restart_hook_with_instance_model_after_update_success(
            app.hooks_mut(),
            CronRestartHook {
                log: hook_log,
                snapshots: Arc::clone(&hook_snapshots),
            },
        );
    })
    .await;

    create_base(
        &app,
        "devices",
        vec![
            Field::text("name"),
            Field::text("wake_cron"),
            Field::text("wake_cmd"),
            Field::bool("wake_cron_enabled"),
            Field::text("shutdown_cron"),
            Field::text("shutdown_cmd"),
            Field::bool("shutdown_cron_enabled"),
            Field::text("ip"),
            Field::text("ping_cmd"),
        ],
    )
    .await;

    let id = seed(
        &app,
        "devices",
        json!({
            "name": "nas",
            "wake_cron": "0 7 * * *",
            "wake_cmd": "wake",
            "wake_cron_enabled": true,
            "shutdown_cron": "0 23 * * *",
            "shutdown_cmd": "shutdown",
            "shutdown_cron_enabled": true,
            "ip": "192.168.1.10",
            "ping_cmd": "ping -c 1",
        }),
    )
    .await;

    // A field outside the compared set must not restart the jobs.
    let reply = patch_json(
        &app,
        &format!("/api/collections/devices/records/{id}"),
        json!({"name": "nas-2"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "non-restart update: {}",
        reply.text()
    );
    assert_eq!(
        snapshot(&seen),
        [format!("noop:{id}")],
        "a changed display name alone must not restart the cron jobs"
    );

    // A changed cron field must restart them.
    seen.lock().expect("observation log").clear();
    let reply = patch_json(
        &app,
        &format!("/api/collections/devices/records/{id}"),
        json!({"wake_cron": "30 6 * * *"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "cron update: {}",
        reply.text()
    );
    assert_eq!(
        snapshot(&seen),
        [format!("restart:{id}")],
        "a changed wake cron must restart the jobs"
    );

    let reply = get(&app, &format!("/api/collections/devices/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "device view: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["wake_cron"], json!("30 6 * * *"));
    assert_eq!(body["name"], json!("nas-2"));
}
