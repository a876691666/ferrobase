// id: mod-006
// source: seriousm4x/UpSnap https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/pb.go#L161-L183
// license: MIT, commit 14b9e031d5a97728820fd978dac2fd78fc457005
//
// go (quoted verbatim, MIT, 23 lines):
//
//		} else if e.Model.TableName() == "devices" {
//			// when a device is created, give the user all rights to the device he just created
//			deviceRec := e.Model.(*core.Record)
//			userId := deviceRec.GetString("created_by")
//
//			var permissionRec *core.Record
//			permissionRec, err := app.FindFirstRecordByFilter("permissions",
//				fmt.Sprintf("user.id = '%s'", userId))
//			if err != nil && err.Error() != "sql: no rows in result set" {
//				logging.Logger(e.App).Error("Failed to load permissions for new device", "error", err)
//				return err
//			} else if permissionRec != nil {
//				permissionRec.Set("read", append(permissionRec.GetStringSlice("read"), deviceRec.Id))
//				permissionRec.Set("update", append(permissionRec.GetStringSlice("update"), deviceRec.Id))
//				permissionRec.Set("delete", append(permissionRec.GetStringSlice("delete"), deviceRec.Id))
//				permissionRec.Set("power", append(permissionRec.GetStringSlice("power"), deviceRec.Id))
//				if err := app.Save(permissionRec); err != nil {
//					logging.Logger(e.App).Error("Failed to grant permissions for new device", "error", err)
//					return err
//				}
//			}
//		}
//
// Behaviour: after a device row is committed, the creator's existing
// `permissions` row gains the new device id in `read`, `update`, `delete` and
// `power`. A creator without a permissions row is ignored; other users' rows
// are untouched.
//
// Ferrobase mapping: the write happens in
// `on_model_after_create_success.bind_tagged("devices", ..)`. The
// `FindFirstRecordByFilter("permissions", "user.id = ...")` lookup is a raw
// `App::db().with_conn` SELECT (Ferrobase has no public find-first-by-filter
// helper), the row is loaded and saved through `RecordService` (the same
// pipeline the HTTP endpoints use), and the JSON fields are rewritten with the
// device id appended. The `created_by` relation is a plain text column here.

use ferrobase_api::record_service::RecordAppExt;
use ferrobase_core::Error;
use ferrobase_core::ModelEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_schema::Field;
use serde_json::{Value, json};

use crate::{boot_with_app, create_base, get};

use super::{Log, push, seed, snapshot};

/// Grants the device creator full rights on the device they just created.
struct GrantCreatorPermissionsHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "mod_006",
    ModelAfterCreateSuccess,
    tags = ["devices"]
)]
impl Hook<ModelEvent> for GrantCreatorPermissionsHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let Some(device) = ctx.event().model.as_record().cloned() else {
            return Ok(());
        };
        let Ok(app) = ctx.app() else {
            return Ok(());
        };
        let user_id = device.get_str("created_by");
        let device_id = device.id().to_owned();
        // `FindFirstRecordByFilter("permissions", "user.id = ...")`.
        let permission_id = app
            .db()
            .with_conn(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT id FROM permissions WHERE user = ?1 LIMIT 1",
                        [user_id.as_str()],
                        |row| row.get::<_, String>(0),
                    )
                    .ok())
            })
            .await
            .expect("find the creator's permissions row");

        if let Some(permission_id) = permission_id {
            let permissions = app
                .collection("permissions")
                .expect("the permissions collection is cached");
            let Some(mut permission) = app
                .record_service()
                .find_by_id(&permissions, &permission_id)
                .await
                .expect("load the permissions row")
            else {
                return Ok(());
            };
            for field in ["read", "update", "delete", "power"] {
                let mut ids = permission
                    .get(field)
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                ids.push(json!(device_id));
                permission.set(field, Value::Array(ids));
            }
            app.record_service()
                .save(&mut permission, None)
                .await
                .expect("save the granted permissions");
            push(&self.log, format!("granted:{permission_id}:{device_id}"));
        }
        Ok(())
    }
}

#[tokio::test]
async fn mod_006_grant_creator_permissions_after_device_create() {
    let seen: Log = Log::default();
    let hook_log = seen.clone();
    let app = boot_with_app(move |app| {
        grant_creator_permissions_hook_with_instance_model_after_create_success(
            app.hooks_mut(),
            GrantCreatorPermissionsHook { log: hook_log },
        );
    })
    .await;

    create_base(
        &app,
        "devices",
        vec![Field::text("name"), Field::text("created_by")],
    )
    .await;
    create_base(
        &app,
        "permissions",
        vec![
            Field::text("user"),
            Field::json("read"),
            Field::json("update"),
            Field::json("delete"),
            Field::json("power"),
        ],
    )
    .await;

    let alice = seed(
        &app,
        "permissions",
        json!({"user": "user_alice", "read": [], "update": [], "delete": [], "power": []}),
    )
    .await;
    let bob = seed(
        &app,
        "permissions",
        json!({"user": "user_bob", "read": [], "update": [], "delete": [], "power": []}),
    )
    .await;

    let reply = crate::post_json(
        &app,
        "/api/collections/devices/records",
        json!({"name": "nas", "created_by": "user_alice"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "device create: {}",
        reply.text()
    );
    let device = reply.json();
    let device_id = device["id"].as_str().expect("device id").to_owned();
    assert_eq!(device["created_by"], json!("user_alice"));

    assert_eq!(
        snapshot(&seen),
        [format!("granted:{alice}:{device_id}")],
        "the after-success hook must save exactly the creator's permissions row"
    );

    let reply = get(
        &app,
        &format!("/api/collections/permissions/records/{alice}"),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "alice permissions view: {}",
        reply.text()
    );
    let granted = reply.json();
    for field in ["read", "update", "delete", "power"] {
        assert_eq!(
            granted[field],
            json!([device_id]),
            "{field} must gain the new device id"
        );
    }

    let reply = get(&app, &format!("/api/collections/permissions/records/{bob}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "bob permissions view: {}",
        reply.text()
    );
    let untouched = reply.json();
    for field in ["read", "update", "delete", "power"] {
        assert_eq!(
            untouched[field],
            json!([]),
            "{field} of another user must stay untouched"
        );
    }
}
