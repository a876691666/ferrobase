//! One object installs a module's hooks and its routes.
//!
//! A module ships both, and `DESIGN.md`'s `main` example installs them
//! together. Keeping them on separate objects would make every caller
//! remember two unrelated APIs for one concept.

use ferrobase_api::hook_registry::{InstallCtx, Selector};
use ferrobase_api::route_decl::RouteEntry;
use ferrobase_api::server::ServerBuilder;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{App, Config, Error};
use std::net::SocketAddr;
use std::sync::Arc;

#[derive(Default)]
pub struct BillingHook;

#[ferrobase_hook_derive::hook(module = "billing", RecordCreateSuccess, default)]
impl Hook<RecordEvent> for BillingHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

struct BillingRoutes;

#[ferrobase_hook_derive::controller(module = "billing", prefix = "/api/billing")]
impl BillingRoutes {
    #[get("/charges")]
    async fn list() -> &'static str {
        "list"
    }
}

fn test_app() -> App {
    App::new(Config::new(
        std::env::temp_dir().join("ferrobase-install-ctx-test"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ))
}

#[test]
fn one_ctx_installs_hooks_and_routes() {
    let mut app = test_app();
    let mut builder = ServerBuilder::new(Arc::new(test_app()));

    let decls = [&BILLING_HOOK_RECORD_CREATE_SUCCESS_DECL];
    let entries: Vec<RouteEntry> = BillingRoutes::routes();

    let selector = Selector::module("billing");
    let mut ctx = InstallCtx::new(&mut app);
    let hooks = ctx.install(&decls, &selector);
    let routes = ctx.install_routes(&mut builder, entries, &selector);
    let (hook_report, route_report) = ctx.finish_routes();

    assert_eq!(hooks, 1, "the billing hook binds");
    assert_eq!(routes, 1, "the billing route registers");
    assert_eq!(hook_report.installed_ids(), vec!["BillingHook"]);
    assert_eq!(route_report.registered.len(), 1);
    assert_eq!(route_report.registered[0].path, "/api/billing/charges");
    assert!(hook_report.conflicts.is_empty());
    assert!(route_report.conflicts.is_empty());
}

#[test]
fn the_module_selector_excludes_other_modules() {
    let mut app = test_app();
    let mut builder = ServerBuilder::new(Arc::new(test_app()));

    let decls = [&BILLING_HOOK_RECORD_CREATE_SUCCESS_DECL];
    let mut ctx = InstallCtx::new(&mut app);
    let other = Selector::module("ops");
    assert_eq!(ctx.install(&decls, &other), 0);
    assert_eq!(
        ctx.install_routes_module(&mut builder, "ops", BillingRoutes::routes()),
        0
    );
}
