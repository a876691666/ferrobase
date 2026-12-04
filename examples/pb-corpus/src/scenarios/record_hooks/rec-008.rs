// id: rec-008
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_instance_rules.go#L19-L26
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     func registerInstanceRules(app core.App) {
//         app.OnRecordCreate("instances").BindFunc(func(e *core.RecordEvent) error {
//             e.Record.Set("autoVacuum", true) // PocketBase's bool zero value is false
//             if msg := selectableVersionError(e.Record.GetString("version"), listVersions(e.App)); msg != "" {
//                 return apis.NewBadRequestError(msg, nil)
//             }
//             return e.Next()
//         })
//
// rust: `OnRecordCreate` → `hooks.on_record_create`. PocketBase hands the hook
// the record the save inserts, so the `Set` is part of the row; Ferrobase's
// record-before event has the same contract (the pipeline applies the handler's
// fields to the values it writes), so no `*_execute` slot is involved. The
// version check returns `Error::api(400, ..)` — Go's
// `apis.NewBadRequestError` — which the hook-error mapping renders verbatim
// instead of the operation's generic `400 Failed to create record.`.

use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Versions the extension's `listVersions` would select.
const SELECTABLE_VERSIONS: [&str; 3] = ["0.22.0", "0.23.0", "0.24.0"];

fn selectable_version_error(version: &str) -> Option<String> {
    if SELECTABLE_VERSIONS.contains(&version) {
        None
    } else {
        Some(format!("Version {version} is not selectable."))
    }
}

/// Forces `autoVacuum` and rejects a version the mothership does not ship.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct InstanceCreateRulesHook;

#[ferrobase_hook_derive::hook(
    module = "instances",
    RecordCreate,
    tags = ["instances"],
    default
)]
impl Hook<RecordEvent> for InstanceCreateRulesHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        // `e.Record.Set("autoVacuum", true)` — the submitted `false`
        // must never win.
        event.record.set("autoVacuum", true);
        let version = event.record.get_str("version");
        match selectable_version_error(&version) {
            Some(message) => Err(Error::api(400, message, json!({}))),
            None => Ok(()),
        }
    }
}

#[tokio::test]
async fn rec_008_force_autovacuum_on_instance_create() {
    let app = boot_with_app(move |app| {
        app.install_hooks(
            &[&INSTANCE_CREATE_RULES_HOOK_RECORD_CREATE_DECL],
            &Selector::module("instances"),
        );
    })
    .await;
    create_base(
        &app,
        "instances",
        vec![Field::text("version"), Field::bool("autoVacuum")],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/instances/records",
        json!({"version": "0.22.0", "autoVacuum": false}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    assert_eq!(
        created["autoVacuum"], true,
        "the before-slot mutation must be the returned value"
    );
    let id = created["id"].as_str().expect("created record id");
    assert_eq!(
        db_i64(&app, "SELECT autoVacuum FROM instances WHERE id = ?1", id).await,
        1,
        "the forced bool must be the stored column"
    );

    // `selectableVersionError` rejects a version the mothership does not ship.
    let reply = post_json(
        &app,
        "/api/collections/instances/records",
        json!({"version": "9.9.9", "autoVacuum": true}),
    )
    .await;
    assert_eq!(reply.status, 400, "bad version: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["status"], json!(400));
    assert_eq!(
        body["message"],
        json!("Version 9.9.9 is not selectable."),
        "Go's NewBadRequestError keeps its own message, not the record envelope"
    );
    assert_eq!(body["data"], json!({}));
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM instances").await,
        1,
        "the rejected create must not persist"
    );
}
