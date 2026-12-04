//! `#[route]` and `#[controller]` end to end.
//!
//! Both shapes produce `RouteEntry` values, so one selector and one installer
//! serve them. `#[controller]` is a prefix, not an instance: the methods stay
//! ordinary associated functions and the app is reached through the request
//! context (PocketBase reaches it through `e.App`, `apis/record_crud.go:36`).

use std::net::SocketAddr;
use std::sync::Arc;

use ferrobase_api::hook_registry::Selector;
use ferrobase_api::route_decl::{RouteEntry, install_routes};
use ferrobase_api::server::{ServerBuilder, join_paths};
use ferrobase_core::{App, Config};

fn test_app() -> App {
    App::new(Config::new(
        std::env::temp_dir().join("ferrobase-route-attribute-e2e"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ))
}

#[ferrobase_hook_derive::route(module = "ops", GET, "/health")]
async fn health() -> &'static str {
    "ok"
}

/// `name = "..."` is the optional diagnostic name the design lists beside
/// `module`, method and path. Nothing else in the repo uses it, so this is the
/// only place the override is exercised.
#[ferrobase_hook_derive::route(module = "ops", GET, "/named", name = "OpsHealth")]
async fn named_health() -> &'static str {
    "ok"
}

struct BillingRoutes;

#[ferrobase_hook_derive::controller(module = "billing", prefix = "/api/billing")]
impl BillingRoutes {
    #[get("/charges")]
    async fn list() -> &'static str {
        "list"
    }

    #[post("/charges")]
    async fn create() -> &'static str {
        "create"
    }
}

/// The hand-registered half of the `RouteGroup` comparison below.
async fn edge_item() -> &'static str {
    "items"
}

/// A controller whose prefix deliberately ends in `/`, so the trailing-slash
/// normalisation is what makes the two registration shapes agree.
struct EdgeRoutes;

#[ferrobase_hook_derive::controller(module = "edge", prefix = "/api/edge/")]
impl EdgeRoutes {
    #[get("/items")]
    async fn list() -> &'static str {
        "items"
    }
}

#[test]
fn single_route_entry_carries_its_metadata() {
    let entry = HEALTH_ROUTE();
    assert_eq!(entry.module, "ops");
    assert_eq!(entry.method, "GET");
    assert_eq!(entry.path, "/health");
    assert_eq!(entry.handler, "health");
}

#[test]
fn route_name_becomes_the_diagnostic_handler_name() {
    let entry = NAMED_HEALTH_ROUTE();
    // The default handler name is the Rust function name; `name = "OpsHealth"`
    // replaces it in the entry, which is where a caller reads the diagnostic.
    assert_eq!(entry.handler, "OpsHealth");
    // `name` is metadata only: it must not move the path, method or module.
    assert_eq!(entry.path, "/named");
    assert_eq!(entry.method, "GET");
    assert_eq!(entry.module, "ops");
}

#[test]
fn controller_joins_the_prefix() {
    let entries = BillingRoutes::routes();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].path, "/api/billing/charges");
    assert_eq!(entries[0].handler, "BillingRoutes::list");
    assert_eq!(entries[1].method, "POST");
    assert_eq!(entries[1].handler, "BillingRoutes::create");
}

#[test]
fn controller_methods_stay_associated_functions() {
    // No instance is needed: that is what "a group is a prefix" means.
    let _ = BillingRoutes::list;
    let _ = BillingRoutes::create;
}

#[test]
fn both_shapes_share_one_declaration_type() {
    // The single-route macro and the group macro produce the same type, so a
    // caller can collect them into one list and install them together.
    let mut entries: Vec<RouteEntry> = BillingRoutes::routes();
    entries.push(HEALTH_ROUTE());
    assert_eq!(entries.len(), 3);
}

#[test]
fn controller_prefix_and_route_group_join_the_same_path() {
    let mut builder = ServerBuilder::new(Arc::new(test_app()));

    // The declared half: `#[controller(prefix)]` computes the full path at
    // expansion time and the entry carries it into the table.
    let report = install_routes(
        &mut builder,
        EdgeRoutes::routes(),
        &Selector::module("edge"),
    );
    assert_eq!(report.registered.len(), 1);
    let declared = report.registered[0].path.clone();

    // The hand-registered half: `RouteGroup::group(prefix)` computes the same
    // path at registration time.
    let grouped = {
        let mut group = builder.route_table().group("/api/edge/");
        group.get("/items", edge_item).path().to_owned()
    };

    assert_eq!(declared, "/api/edge/items");
    assert_eq!(
        declared, grouped,
        "`RouteGroup::group` and `#[controller(prefix)]` must join identically"
    );
    // Both spellings normalise through `join_paths`; plain concatenation would
    // leave `/api/edge//items` here.
    assert_eq!(declared, join_paths("/api/edge/", "/items"));

    // Identical path *strings* is the stronger claim: the table keys routes by
    // path, so the two registrations collapse into one entry instead of two.
    let manifest = builder.route_table().manifest();
    assert_eq!(manifest.len(), 1, "the two shapes registered two paths");
    assert_eq!(manifest.entries()[0].path, declared);
}

#[test]
fn module_selector_tells_the_two_groups_apart() {
    let entries: Vec<RouteEntry> = BillingRoutes::routes();
    let decl = |entry: &RouteEntry| ferrobase_api::hook_registry::HookDecl {
        id: entry.handler,
        module: entry.module,
        slot: ferrobase_api::hook_registry::Slot::Bootstrap,
        tags: &[],
        priority: 0,
        install: None,
        build: None,
    };

    let billing = Selector::module("billing");
    assert!(entries.iter().all(|entry| billing.matches(&decl(entry))));

    let ops = Selector::module("ops");
    assert!(entries.iter().all(|entry| !ops.matches(&decl(entry))));
    assert!(ops.matches(&decl(&HEALTH_ROUTE())));
}
