//! Installing declarations straight onto an `App`.
//!
//! `InstallCtx` requires a `ServerBuilder` because it installs routes too. A
//! caller that only has an app — a test, a plugin's `register`, an embedder
//! wiring its own modules — must not be forced to build one.

use std::net::SocketAddr;

use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{App, Config, Error};

#[derive(Default)]
pub struct AuditHook;

#[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, default)]
impl Hook<RecordEvent> for AuditHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

#[derive(Default)]
pub struct SmtpHook;

#[ferrobase_hook_derive::hook(module = "audit::smtp", RecordCreateSuccess, default)]
impl Hook<RecordEvent> for SmtpHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

#[derive(Default)]
pub struct BillingHook;

#[ferrobase_hook_derive::hook(module = "billing", RecordUpdateSuccess, default)]
impl Hook<RecordEvent> for BillingHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

fn test_app() -> App {
    App::new(Config::new(
        std::env::temp_dir().join("ferrobase-app-install-test"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ))
}

fn all_decls() -> [&'static ferrobase_api::hook_registry::HookDecl; 3] {
    [
        &AUDIT_HOOK_RECORD_CREATE_SUCCESS_DECL,
        &SMTP_HOOK_RECORD_CREATE_SUCCESS_DECL,
        &BILLING_HOOK_RECORD_UPDATE_SUCCESS_DECL,
    ]
}

#[test]
fn install_hooks_binds_matching_declarations() {
    let mut app = test_app();
    let report = app.install_hooks(&all_decls(), &Selector::module("audit"));

    assert_eq!(report.installed_ids(), vec!["AuditHook"]);
    assert!(!app.hooks().on_record_create_success.is_empty());
    // The billing hook targets a different slot and a different module.
    assert!(app.hooks().on_record_update_success.is_empty());
}

#[test]
fn install_hooks_module_under_includes_descendants() {
    let mut app = test_app();
    let report = app.install_hooks_module_under("audit", &all_decls());

    assert_eq!(report.installed_ids(), vec!["AuditHook", "SmtpHook"]);
    assert!(!app.hooks().on_record_create_success.is_empty());
}

#[test]
fn install_hooks_module_is_exact() {
    let mut app = test_app();
    let report = app.install_hooks_module("audit", &all_decls());

    // `audit::smtp` must not come along: that is what `_under` is for.
    assert_eq!(report.installed_ids(), vec!["AuditHook"]);
}

#[test]
fn a_module_with_no_declarations_installs_nothing() {
    let mut app = test_app();
    let report = app.install_hooks(&all_decls(), &Selector::module("nope"));

    assert!(report.installed.is_empty());
    assert!(report.conflicts.is_empty());
    assert!(app.hooks().on_record_create_success.is_empty());
}

#[test]
fn installing_the_same_module_twice_binds_twice() {
    // Documented PocketBase behaviour (`decl.rs`: "Installing the same hooks
    // twice binds them twice"), pinned here so nobody "fixes" it into an
    // idempotent no-op and silently changes the observable contract.
    let mut app = test_app();
    let first = app.install_hooks_module("audit", &all_decls());
    let second = app.install_hooks_module("audit", &all_decls());

    assert_eq!(first.installed.len(), 1);
    assert_eq!(second.installed.len(), 1);
    // The report is not the contract: "binds twice" has to be visible on the
    // slot. Asserting the counts alone would stay green if a later change made
    // the install report the same handler twice while binding it once.
    assert_eq!(
        app.hooks().on_record_create_success.len(),
        2,
        "the slot itself must hold both bindings"
    );
}

#[test]
fn an_explicit_selector_beats_the_module_helpers() {
    let mut app = test_app();
    let report = app.install_hooks(&all_decls(), &Selector::tag("anything"));

    // No declaration carries that tag, so nothing binds — the selector is
    // authoritative, not a hint.
    assert!(report.installed.is_empty());
}
