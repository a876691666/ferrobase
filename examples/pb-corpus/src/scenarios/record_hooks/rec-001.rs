// id: rec-001
// source: seriousm4x/UpSnap
//   https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/pb.go#L194-L204
//   (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
// go:
//     app.OnRecordValidate("devices").BindFunc(func(e *core.RecordEvent) error {
//         if !networking.ValidateSubnetMask(e.Record.GetString("netmask")) {
//             logging.Logger(e.App).Warn("Device has invalid netmask; using broadcast default", "device", e.Record.GetString("name"), "netmask", "255.255.255.255")
//             e.Record.Set("netmask", "255.255.255.255")
//             saveErr := e.App.Save(e.Record)
//             if saveErr != nil {
//                 return saveErr
//             }
//         }
//         return e.Next()
//     })
//
// rust: `OnRecordValidate` → `hooks.on_record_validate`. The handler mutates
// `event.record` in place; Ferrobase's record pipeline applies the validate
// handler's fields to the values the INSERT writes (the same write-back
// PocketBase's `e.Record.Set` relies on), so the explicit `e.App.Save` inside
// the Go hook would re-enter the pipeline and is not repeated here. The
// scenario asserts the normalised mask is the stored column, not only the
// response body: this is the "repair a value before it is persisted" contract.

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Repairs an invalid subnet mask to the broadcast default and logs what it saw.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct NetmaskValidateHook {
    /// `(name, value the hook left on the record, whether the submitted value
    /// was already a valid mask)`.
    log: Log<(String, String, bool)>,
}

#[ferrobase_hook_derive::hook(
    module = "devices",
    RecordValidate,
    tags = ["devices"]
)]
impl Hook<RecordEvent> for NetmaskValidateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let name = event.record.get_str("name");
        let submitted = event.record.get_str("netmask");
        let valid = valid_subnet_mask(&submitted);
        if !valid {
            // The extension's broadcast fallback.
            event.record.set("netmask", "255.255.255.255");
        }
        let normalised = event.record.get_str("netmask");
        self.log
            .lock()
            .expect("validate log")
            .push((name, normalised, valid));
        Ok(())
    }
}

#[tokio::test]
async fn rec_001_normalise_an_invalid_subnet_mask_during_validation() {
    let observed: Log<(String, String, bool)> = Arc::default();
    let log = Arc::clone(&observed);
    let app = boot_with_app(move |app| {
        netmask_validate_hook_with_instance_record_validate(
            app.hooks_mut(),
            NetmaskValidateHook { log },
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
        json!({"name": "printer", "netmask": "banana"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    assert_eq!(
        created["netmask"], "255.255.255.255",
        "the response carries the normalised mask"
    );
    let id = created["id"].as_str().expect("created record id");
    assert_eq!(
        db_string(&app, "SELECT netmask FROM devices WHERE id = ?1", id)
            .await
            .as_deref(),
        Some("255.255.255.255"),
        "the normalised value must be the stored column"
    );

    let reply = get(&app, &format!("/api/collections/devices/records/{id}")).await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(reply.json()["netmask"], "255.255.255.255");

    // A valid mask is not rewritten.
    let reply = post_json(
        &app,
        "/api/collections/devices/records",
        json!({"name": "nas", "netmask": "255.255.255.0"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    assert_eq!(reply.json()["netmask"], "255.255.255.0");

    assert_eq!(
        take(&observed),
        vec![
            ("printer".to_owned(), "255.255.255.255".to_owned(), false),
            ("nas".to_owned(), "255.255.255.0".to_owned(), true),
        ],
        "the validate hook must see the submitted value and repair only the invalid one"
    );
}
