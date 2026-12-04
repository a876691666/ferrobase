// id: rec-018
// source: rubenbe/opensoho
//   https://github.com/rubenbe/opensoho/blob/aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664/opensoho.go#L3665-L3675
//   (AGPL-3.0-only, aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664)
// go: behaviour summary (AGPL source: no code quoted). The extension binds
//     `OnRecordCreateExecute` for the device collection: right before the device
//     row is inserted it derives the device's runtime configuration (the MQTT
//     connect string) from the submitted fields and writes it into the row. It
//     also binds `OnTerminate`, which shuts the in-process MQTT client down
//     during graceful shutdown. Source:
//     https://github.com/rubenbe/opensoho/blob/aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664/opensoho.go#L3665-L3675
//
// rust: `OnRecordCreateExecute` → `hooks.on_record_create_execute` (the
// pre-INSERT slot; its mutations are what the INSERT writes) and
// `OnTerminate` → `hooks.on_terminate` (a plain synchronous `Hook`, like
// PocketBase's `OnTerminate`). The scenario asserts the derived config is the
// stored column and that the terminate handler runs exactly once on shutdown.

use ferrobase_api::hook_registry::AppInstallExt;
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Derives the device's runtime config from the submitted fields.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct DeviceConfigHook;

#[ferrobase_hook_derive::hook(
    module = "devices",
    RecordCreateExecute,
    tags = ["devices"],
    default
)]
impl Hook<RecordEvent> for DeviceConfigHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        // Derive the runtime config from the submitted device name.
        let name = event.record.get_str("name");
        event
            .record
            .set("config", format!("mqtt://{name}.local:1883"));
        ctx.next().await
    }
}

#[tokio::test]
async fn rec_018_update_device_config_on_create_execute() {
    let stopped: Log<String> = Arc::default();
    let terminate = Arc::clone(&stopped);
    let app = boot_with_app(move |app| {
        // The declarative form replaces `bind_tagged`.
        app.install_hooks(
            &[&DEVICE_CONFIG_HOOK_RECORD_CREATE_EXECUTE_DECL],
            &ferrobase_api::hook_registry::Selector::module("devices"),
        );
        // `OnTerminate` is a plain synchronous `Hook` in PocketBase too, so the
        // raw binding stays.
        app.hooks_mut().on_terminate.bind(move |_event| {
            terminate
                .lock()
                .expect("terminate log")
                .push("mqtt:down".to_owned());
            Ok(())
        });
    })
    .await;
    create_base(
        &app,
        "devices",
        vec![Field::text("name"), Field::text("config")],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/devices/records",
        json!({"name": "lamp", "config": "submitted"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    assert_eq!(
        created["config"], "mqtt://lamp.local:1883",
        "the execute-slot mutation wins over the submitted value"
    );
    let id = created["id"].as_str().expect("created id").to_owned();
    assert_eq!(
        db_string(&app, "SELECT config FROM devices WHERE id = ?1", &id)
            .await
            .as_deref(),
        Some("mqtt://lamp.local:1883"),
        "the derived config must be the INSERTed column"
    );

    let reply = get(&app, &format!("/api/collections/devices/records/{id}")).await;
    assert_eq!(reply.json()["config"], "mqtt://lamp.local:1883");

    // Graceful shutdown fires `OnTerminate` exactly once.
    let mut app = app;
    assert!(app.shutdown().await, "the test app must shut down cleanly");
    assert_eq!(
        take(&stopped),
        vec!["mqtt:down".to_owned()],
        "the terminate handler stops the runtime client once",
    )
}
