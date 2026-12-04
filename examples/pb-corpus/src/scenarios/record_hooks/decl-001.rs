// id: decl-001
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
// rust: the same UpSnap scenario written in the declarative hook form
// (`ferrobase_api::decl`, D1) instead of a hand-written `bind_tagged` closure.
// `#[on_record_create(collection = "devices", priority = -1)]` expands to the
// untouched `async fn` plus an `inventory` registration; `install_all` (run by
// `boot_with`) binds it onto the app, and the handler still runs through the
// native `AsyncHook` chain. The declaration fires at the record stage whose
// `event.record` mutations are folded into the INSERT, so the observable
// contract is the one rec-001 asserts: an invalid mask is repaired to
// `255.255.255.255` in the response *and* the stored column, and a valid mask
// is left alone. The declared `priority = -1` corresponds to the Go hook
// running before the default handlers.
//
// Unlike rec-001 there is no in-handler log: the declarative form has no
// closure to capture an `Arc`, and the assertions below only need the three
// observable results (response, stored row, view).

use super::*;

use ferrobase_api::decl::{install_all, on_record_create};
use ferrobase_core::{RecordEvent, Result};

/// The UpSnap broadcast fallback, declared instead of hand-bound.
#[on_record_create(collection = "devices", priority = -1)]
async fn normalise_invalid_netmask(event: &mut RecordEvent) -> Result<()> {
    let submitted = event.record.get_str("netmask");
    if !valid_subnet_mask(&submitted) {
        // The extension's `e.Record.Set("netmask", "255.255.255.255")`; the
        // record pipeline writes the mutation back, so the explicit
        // `e.App.Save` from the Go hook is not repeated.
        event.record.set("netmask", "255.255.255.255");
    }
    Ok(())
}

#[tokio::test]
async fn decl_001_upsnap_normalises_an_invalid_subnet_mask() {
    // `boot_with` runs before `bootstrap`, exactly where a PocketBase `main.go`
    // binds its hooks; `install_all` installs every declarative hook the
    // binary collected.
    let app = boot_with(install_all).await;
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
}
