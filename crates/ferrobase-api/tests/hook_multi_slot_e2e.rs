//! One handler on several slots.
//!
//! `DESIGN.md` documents stacking three `#[hook]` attributes on one `impl`
//! block. That only compiles if each generated constant is named after its
//! slot; a bare `<TYPE>_DECL` collides with `E0428` on the second attribute.

use std::net::SocketAddr;

use ferrobase_api::hook_registry::{AppInstallExt, Selector, Slot};
use ferrobase_core::events::{ModelEvent, RecordEvent};
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{App, Config, Error};

#[derive(Default)]
pub struct AuditHook;

#[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, default)]
#[ferrobase_hook_derive::hook(module = "audit", RecordUpdateSuccess, default)]
impl Hook<RecordEvent> for AuditHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

#[ferrobase_hook_derive::hook(module = "audit", ModelCreate, default)]
impl Hook<ModelEvent> for AuditHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

fn test_app() -> App {
    App::new(Config::new(
        std::env::temp_dir().join(format!(
            "ferrobase-hook-multi-slot-e2e-{}",
            std::process::id()
        )),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ))
}

#[test]
fn three_slots_on_one_type_all_declare() {
    assert_eq!(
        AUDIT_HOOK_RECORD_CREATE_SUCCESS_DECL.slot,
        Slot::RecordCreateSuccess
    );
    assert_eq!(
        AUDIT_HOOK_RECORD_UPDATE_SUCCESS_DECL.slot,
        Slot::RecordUpdateSuccess
    );
    assert_eq!(AUDIT_HOOK_MODEL_CREATE_DECL.slot, Slot::ModelCreate);
}

#[test]
fn each_declaration_keeps_its_own_module() {
    for decl in [
        &AUDIT_HOOK_RECORD_CREATE_SUCCESS_DECL,
        &AUDIT_HOOK_RECORD_UPDATE_SUCCESS_DECL,
        &AUDIT_HOOK_MODEL_CREATE_DECL,
    ] {
        assert_eq!(decl.module, "audit");
        assert_eq!(decl.id, "AuditHook");
    }
}

/// `Selector::id` names the handler, not a declaration, so a stacked
/// declaration must bind **every** slot it declared.
///
/// `04-metadata-and-selector.md` and `03` both promise this. `selector_matrix.rs`
/// only checks that the declarations match, and the tests above only check the
/// constants — neither looks at the registry, so "matches all three but binds
/// one" would stay green. Assert the slot counts, not the report count.
#[test]
fn id_selector_binds_every_slot_of_a_stacked_declaration() {
    let mut app = test_app();
    let decls = [
        &AUDIT_HOOK_RECORD_CREATE_SUCCESS_DECL,
        &AUDIT_HOOK_RECORD_UPDATE_SUCCESS_DECL,
        &AUDIT_HOOK_MODEL_CREATE_DECL,
    ];

    let report = app.install_hooks(&decls, &Selector::id("AuditHook"));

    assert_eq!(
        report.installed.len(),
        3,
        "the id selector accepts every declaration of the handler: {:?}",
        report.installed_ids()
    );
    assert_eq!(
        app.hooks().on_record_create_success.len(),
        1,
        "RecordCreateSuccess must be bound"
    );
    assert_eq!(
        app.hooks().on_record_update_success.len(),
        1,
        "RecordUpdateSuccess must be bound"
    );
    assert_eq!(
        app.hooks().on_model_create.len(),
        1,
        "ModelCreate must be bound"
    );
}
