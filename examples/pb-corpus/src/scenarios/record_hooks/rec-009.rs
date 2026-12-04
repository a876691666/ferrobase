// id: rec-009
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_instance_rules.go#L28-L39
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     app.OnRecordUpdate("instances").BindFunc(func(e *core.RecordEvent) error {
//         version := e.Record.GetString("version")
//         if version != e.Record.Original().GetString("version") {
//             if msg := selectableVersionError(version, listVersions(e.App)); msg != "" {
//                 return apis.NewBadRequestError(msg, nil)
//             }
//         }
//         if err := checkCname(e.App, e.Record); err != nil {
//             return err
//         }
//         return e.Next()
//     })
//
// rust: `OnRecordUpdate` → `hooks.on_record_update`. PocketBase's event carries
// the eager-loaded record, so `e.Record.Original()` still holds the stored
// version; Ferrobase's update-before event carries only the submitted patch
// (its `original()` snapshot is empty — see the group docs), so the equivalent
// reads the stored row through `RecordService::find_by_id`, which returns
// exactly the value PocketBase's `Original()` exposes. The scenario asserts the
// rejected update leaves the stored version untouched.

use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Versions the extension's `listVersions` would select.
const SELECTABLE_VERSIONS: [&str; 3] = ["0.22.0", "0.23.0", "0.24.0"];

/// Rejects an unselectable version change on the update leg.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct InstanceVersionUpdateHook;

#[ferrobase_hook_derive::hook(
    module = "instances",
    RecordUpdate,
    tags = ["instances"],
    default
)]
impl Hook<RecordEvent> for InstanceVersionUpdateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // The app handle first, so no `event_mut()` borrow is held across it.
        let app = ctx.app()?;
        let event = ctx.event_mut();
        let id = event.record.id().to_owned();
        let collection = event.record.collection_arc().clone();
        // PocketBase hands `OnRecordUpdate` the stored row with the
        // submitted patch applied, so `e.Record.GetString("version")`
        // is the stored value when the patch omits the field.
        // Ferrobase's update-before record carries only the patch, so
        // record whether the key was submitted at all and fall back to
        // the stored version below.
        let submitted = event
            .record
            .data()
            .as_map()
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let stored = app
            .record_service()
            .find_by_id(&collection, &id)
            .await
            .ok()
            .flatten();
        let Some(stored) = stored else {
            return Ok(());
        };
        let current = stored.get_str("version");
        let submitted = submitted.unwrap_or_else(|| current.clone());
        if submitted != current && !SELECTABLE_VERSIONS.contains(&submitted.as_str()) {
            return Err(Error::api(
                400,
                format!("Version {submitted} is not selectable."),
                json!({}),
            ));
        }
        Ok(())
    }
}

#[tokio::test]
async fn rec_009_reject_invalid_version_changes_on_update() {
    let app = boot_with_app(move |app| {
        app.install_hooks(
            &[&INSTANCE_VERSION_UPDATE_HOOK_RECORD_UPDATE_DECL],
            &Selector::module("instances"),
        );
    })
    .await;
    create_base(
        &app,
        "instances",
        vec![Field::text("version"), Field::text("name")],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/instances/records",
        json!({"version": "0.22.0", "name": "blue"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let id = reply.json()["id"].as_str().expect("created id").to_owned();

    let reply = patch_json(
        &app,
        &format!("/api/collections/instances/records/{id}"),
        json!({"version": "9.9.9"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 400, "bad version update: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("Version 9.9.9 is not selectable.")
    );
    assert_eq!(
        db_string(&app, "SELECT version FROM instances WHERE id = ?1", &id)
            .await
            .as_deref(),
        Some("0.22.0"),
        "the rejected update must not change the stored version"
    );

    let reply = patch_json(
        &app,
        &format!("/api/collections/instances/records/{id}"),
        json!({"version": "0.23.0"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "valid version update: {}", reply.text());
    assert_eq!(reply.json()["version"], "0.23.0");

    // A patch that leaves the version alone skips the version check entirely.
    let reply = patch_json(
        &app,
        &format!("/api/collections/instances/records/{id}"),
        json!({"name": "green"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "name-only update: {}", reply.text());
    assert_eq!(reply.json()["name"], "green");
    assert_eq!(
        db_string(&app, "SELECT version FROM instances WHERE id = ?1", &id)
            .await
            .as_deref(),
        Some("0.23.0")
    );
}
