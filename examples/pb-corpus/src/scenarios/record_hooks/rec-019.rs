// id: rec-019
// source: rubenbe/opensoho
//   https://github.com/rubenbe/opensoho/blob/aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664/opensoho.go#L3925-L3942
//   (AGPL-3.0-only, aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664)
// go: behaviour summary (AGPL source: no code quoted). The extension binds
//     `OnRecordValidate` twice, once per collection tag: a `vlan` record must
//     carry a manageable 802.1Q id, and a `clients` record must carry a name.
//     A validation failure is returned as a hook error, so the create is
//     aborted. Source:
//     https://github.com/rubenbe/opensoho/blob/aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664/opensoho.go#L3925-L3942
//
// rust: `OnRecordValidate(tag)` → `hooks.on_record_validate.bind_tagged(name,
// ..)`; a returned plain `Error::Hook` is the request's
// `400 Failed to create record.` envelope, while the after-error event carries
// the raw text. The scenario covers both tags, the rejection path and the
// isolation of the tags (an untagged collection is not validated).

use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_core::Error;
use ferrobase_core::events::RecordErrorEvent;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// `OnRecordValidate("vlan")`: a manageable 802.1Q id.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct VlanValidateHook;

#[ferrobase_hook_derive::hook(
    module = "vlan",
    RecordValidate,
    tags = ["vlan"],
    default
)]
impl Hook<RecordEvent> for VlanValidateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let vlan_id = ctx.event().record.get_i64("vlan_id");
        if !(1..=4094).contains(&vlan_id) {
            return Err(Error::Hook(format!(
                "The VLAN id {vlan_id} is outside the 1-4094 range."
            )));
        }
        Ok(())
    }
}

/// `OnRecordValidate("clients")`: the client needs a name.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct ClientValidateHook;

#[ferrobase_hook_derive::hook(
    module = "clients",
    RecordValidate,
    tags = ["clients"],
    default
)]
impl Hook<RecordEvent> for ClientValidateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let name = ctx.event().record.get_str("name");
        if name.trim().is_empty() {
            return Err(Error::Hook("The client name is required.".to_owned()));
        }
        Ok(())
    }
}

/// Records the raw hook text the create error slots carry.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct CreateErrorLogHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(module = "create-errors", RecordCreateError)]
impl Hook<RecordErrorEvent> for CreateErrorLogHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordErrorEvent>) -> Result<(), Error> {
        let raw = ctx.event().error.clone();
        self.log.lock().expect("error log").push(raw);
        Ok(())
    }
}

#[tokio::test]
async fn rec_019_validate_vlan_and_client_records_by_tag() {
    let raw_errors: Log<String> = Arc::default();
    let create_errors = Arc::clone(&raw_errors);
    let app = boot_with_app(move |app| {
        app.install_hooks(
            &[
                &VLAN_VALIDATE_HOOK_RECORD_VALIDATE_DECL,
                &CLIENT_VALIDATE_HOOK_RECORD_VALIDATE_DECL,
            ],
            &Selector::module("vlan"),
        );
        app.install_hooks(
            &[&CLIENT_VALIDATE_HOOK_RECORD_VALIDATE_DECL],
            &Selector::module("clients"),
        );
        create_error_log_hook_with_instance_record_create_error(
            app.hooks_mut(),
            CreateErrorLogHook { log: create_errors },
        );
    })
    .await;
    create_base(&app, "vlan", vec![Field::number("vlan_id")]).await;
    create_base(&app, "clients", vec![Field::text("name")]).await;
    create_base(&app, "networks", vec![Field::text("name")]).await;

    // A valid VLAN is accepted.
    let reply = post_json(
        &app,
        "/api/collections/vlan/records",
        json!({"vlan_id": 42}),
    )
    .await;
    assert_eq!(reply.status, 200, "valid vlan: {}", reply.text());
    assert_eq!(reply.json()["vlan_id"], json!(42));

    // An out-of-range VLAN is a hook error -> the record-create envelope.
    let reply = post_json(
        &app,
        "/api/collections/vlan/records",
        json!({"vlan_id": 5000}),
    )
    .await;
    assert_eq!(reply.status, 400, "invalid vlan: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("Failed to create record."));
    assert_eq!(
        take(&raw_errors),
        vec!["The VLAN id 5000 is outside the 1-4094 range.".to_owned()],
        "the raw validation message stays on the error event"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM vlan").await,
        1,
        "the rejected VLAN must not persist"
    );

    // A nameless client is rejected by the other tag.
    let reply = post_json(
        &app,
        "/api/collections/clients/records",
        json!({"name": ""}),
    )
    .await;
    assert_eq!(reply.status, 400, "nameless client: {}", reply.text());
    // `take` reads the cumulative hook log (the helper does not drain it), so the
    // client failure sits after the earlier VLAN one.
    assert_eq!(
        take(&raw_errors),
        vec![
            "The VLAN id 5000 is outside the 1-4094 range.".to_owned(),
            "The client name is required.".to_owned(),
        ],
        "the clients tag runs its own validation and reports the raw text"
    );

    let reply = post_json(
        &app,
        "/api/collections/clients/records",
        json!({"name": "laptop"}),
    )
    .await;
    assert_eq!(reply.status, 200, "named client: {}", reply.text());
    assert_eq!(reply.json()["name"], json!("laptop"));

    // The tags isolate the handlers: `networks` has no validate hook.
    let reply = post_json(
        &app,
        "/api/collections/networks/records",
        json!({"name": ""}),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "an untagged collection is not validated: {}",
        reply.text()
    );
    assert_eq!(
        take(&raw_errors).len(),
        2,
        "only the two tagged collections produced errors"
    );
}
