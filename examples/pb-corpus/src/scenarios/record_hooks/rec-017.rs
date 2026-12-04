// id: rec-017
// source: seriousm4x/UpSnap
//   https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/pb.go#L194-L204
//   (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
// go: the same `OnRecordValidate("devices")` handler as `rec-001`: an invalid
//     `netmask` is replaced with `255.255.255.255` and saved before
//     `e.Next()`.
//
// rust: `rec-001` covers the create leg; `OnRecordValidate` is not create-only
// in PocketBase (`App.Save` fires it for updates too), so this row drives the
// update leg: a `PATCH` that submits a malformed mask is repaired before the
// UPDATE. The hook records the lifecycle action it saw (`event.action`) to
// prove the same binding runs on both writes.

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

use ferrobase_core::RecordAction;

/// Repairs an invalid subnet mask and logs the lifecycle action it saw.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct NetmaskLifecycleHook {
    /// `(action, submitted mask, mask left on the record)`.
    log: Log<(String, String, String)>,
}

#[ferrobase_hook_derive::hook(
    module = "devices-update",
    RecordValidate,
    tags = ["devices"]
)]
impl Hook<RecordEvent> for NetmaskLifecycleHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let action = match event.action {
            RecordAction::Create => "create",
            RecordAction::Update => "update",
            RecordAction::Delete => "delete",
        }
        .to_owned();
        let submitted = event.record.get_str("netmask");
        if !valid_subnet_mask(&submitted) {
            event.record.set("netmask", "255.255.255.255");
        }
        let stored = event.record.get_str("netmask");
        self.log
            .lock()
            .expect("validate log")
            .push((action, submitted, stored));
        Ok(())
    }
}

#[tokio::test]
async fn rec_017_normalise_an_invalid_subnet_mask_on_update() {
    let observed: Log<(String, String, String)> = Arc::default();
    let log = Arc::clone(&observed);
    let app = boot_with_app(move |app| {
        netmask_lifecycle_hook_with_instance_record_validate(
            app.hooks_mut(),
            NetmaskLifecycleHook { log },
        );
    })
    .await;
    create_base(
        &app,
        "devices",
        vec![Field::text("name"), Field::text("netmask")],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/devices/records",
        json!({"name": "printer", "netmask": "255.255.255.0"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let id = reply.json()["id"].as_str().expect("created id").to_owned();

    let reply = patch_json(
        &app,
        &format!("/api/collections/devices/records/{id}"),
        json!({"netmask": "255.255.0.256"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(
        reply.json()["netmask"],
        "255.255.255.255",
        "the update response carries the repaired mask"
    );
    assert_eq!(
        db_string(&app, "SELECT netmask FROM devices WHERE id = ?1", &id)
            .await
            .as_deref(),
        Some("255.255.255.255"),
        "the repair must reach the UPDATE, not only the response"
    );

    let reply = patch_json(
        &app,
        &format!("/api/collections/devices/records/{id}"),
        json!({"netmask": "255.255.0.0"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(reply.json()["netmask"], "255.255.0.0");

    let reply = get(&app, &format!("/api/collections/devices/records/{id}")).await;
    assert_eq!(reply.json()["netmask"], "255.255.0.0");

    assert_eq!(
        take(&observed),
        vec![
            (
                "create".to_owned(),
                "255.255.255.0".to_owned(),
                "255.255.255.0".to_owned()
            ),
            (
                "update".to_owned(),
                "255.255.0.256".to_owned(),
                "255.255.255.255".to_owned()
            ),
            (
                "update".to_owned(),
                "255.255.0.0".to_owned(),
                "255.255.0.0".to_owned()
            ),
        ],
        "the same validate hook fires on create and update"
    );
}
