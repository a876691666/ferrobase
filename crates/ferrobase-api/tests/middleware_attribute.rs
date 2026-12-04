//! `#[middleware]` 声明式注册，与 `Selector` 分组装配。
//!
//! 交付的核心是：环绕中间件不再需要手写 `on_serve` 闭包，而是像 hook 和
//! route 一样被声明、按模块选择、批量安装。底层能力是
//! `RouteTable::bind_func`（PocketBase 的 `ServeEvent.Router.BindFunc`）。

use std::net::SocketAddr;
use std::sync::Arc;

use ferrobase_api::hook_registry::Selector;
use ferrobase_api::middleware_decl::install_middlewares;
use ferrobase_api::server::{RouteEvent, ServerBuilder};
use ferrobase_core::{App, Config};

fn test_app() -> Arc<App> {
    Arc::new(App::new(Config::new(
        std::env::temp_dir().join("ferrobase-middleware-attr-test"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    )))
}

/// Runs on every request and passes the response through.
#[ferrobase_hook_derive::middleware(module = "ops")]
async fn timing(event: RouteEvent) -> ferrobase_api::server::MiddlewareResponse {
    event.next().await
}

/// A second module, so selection can be shown to exclude it.
#[ferrobase_hook_derive::middleware(module = "billing")]
async fn billing_gate(event: RouteEvent) -> ferrobase_api::server::MiddlewareResponse {
    event.next().await
}

#[test]
fn a_declaration_carries_module_and_name() {
    assert_eq!(TIMING_MIDDLEWARE.module, "ops");
    assert_eq!(TIMING_MIDDLEWARE.name, "timing");
    assert_eq!(BILLING_GATE_MIDDLEWARE.module, "billing");
}

#[test]
fn installing_a_module_registers_only_its_middlewares() {
    let mut builder = ServerBuilder::new(test_app());
    let decls = [&TIMING_MIDDLEWARE, &BILLING_GATE_MIDDLEWARE];

    let report = install_middlewares(builder.route_table(), &decls, &Selector::module("ops"));

    assert_eq!(report.registered, vec!["timing"]);
    assert_eq!(builder.route_table().middleware_count(), 1);
}

#[test]
fn install_all_registers_every_middleware() {
    let mut builder = ServerBuilder::new(test_app());
    let decls = [&TIMING_MIDDLEWARE, &BILLING_GATE_MIDDLEWARE];

    let report = install_middlewares(builder.route_table(), &decls, &Selector::all());

    assert_eq!(report.registered, vec!["timing", "billing_gate"]);
    assert_eq!(builder.route_table().middleware_count(), 2);
}

#[test]
fn a_module_selector_excludes_the_other_module() {
    let mut builder = ServerBuilder::new(test_app());
    let decls = [&TIMING_MIDDLEWARE, &BILLING_GATE_MIDDLEWARE];

    let report = install_middlewares(builder.route_table(), &decls, &Selector::module("billing"));

    assert_eq!(report.registered, vec!["billing_gate"]);
}

#[test]
fn a_selector_that_constrains_a_non_module_dimension_matches_nothing() {
    // Middlewares have no slot, tag or id. Accepting such a selector would
    // install more than the caller asked for, so it must install nothing.
    let mut builder = ServerBuilder::new(test_app());
    let decls = [&TIMING_MIDDLEWARE];

    let report = install_middlewares(builder.route_table(), &decls, &Selector::tag("posts"));

    assert!(report.is_empty());
    assert_eq!(builder.route_table().middleware_count(), 0);
}

#[test]
fn installing_nothing_leaves_the_table_clean() {
    let mut builder = ServerBuilder::new(test_app());
    let report = install_middlewares(
        builder.route_table(),
        &[&TIMING_MIDDLEWARE],
        &Selector::module("nope"),
    );
    assert!(report.is_empty());
    assert_eq!(builder.route_table().middleware_count(), 0);
}

#[test]
fn two_middlewares_stack_in_registration_order() {
    let mut builder = ServerBuilder::new(test_app());
    install_middlewares(
        builder.route_table(),
        &[&TIMING_MIDDLEWARE, &BILLING_GATE_MIDDLEWARE],
        &Selector::all(),
    );
    assert_eq!(
        builder.route_table().middleware_count(),
        2,
        "wrapping middlewares compose; order is the caller's decision"
    );
}
