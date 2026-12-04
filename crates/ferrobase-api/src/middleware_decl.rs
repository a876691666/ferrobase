//! Declarative root middlewares, installable by [`Selector`].
//!
//! A middleware wraps every request: PocketBase's
//! `ServeEvent.Router.BindFunc` (`core/events.go:107`). The capability lives on
//! `RouteTable::bind_func`; this module adds the declaration so a middleware
//! groups and installs like a hook or a route, instead of being wired by hand
//! in `on_serve`.

use crate::hook_registry::Selector;
use crate::server::RouteTable;

/// One declared middleware.
pub struct MiddlewareDecl {
    /// Grouping name, same vocabulary as [`crate::hook_registry::HookDecl`].
    pub module: &'static str,
    /// The function name, for diagnostics.
    pub name: &'static str,
    /// Registers the middleware on the root table.
    pub install: fn(&mut RouteTable),
}

/// What an install run registered.
#[derive(Debug, Default)]
pub struct MiddlewareReport {
    /// Names of the middlewares that were registered, in order.
    pub registered: Vec<&'static str>,
}

impl MiddlewareReport {
    /// Whether nothing was registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.registered.is_empty()
    }
}

/// Registers every middleware `selector` accepts.
///
/// Unlike routes, middlewares are not checked for conflicts: two wrapping
/// middlewares compose by design (order matters, but that is the caller's
/// decision, not an error).
pub fn install_middlewares(
    table: &mut RouteTable,
    decls: &[&MiddlewareDecl],
    selector: &Selector,
) -> MiddlewareReport {
    let mut registered = Vec::new();
    for decl in decls {
        // Middlewares carry only a module, so a selector that constrains
        // another dimension cannot match: silently ignoring it would install
        // more than the caller asked for.
        if selector.constrains_non_module_dimensions() {
            continue;
        }
        if !module_matches(selector, decl.module) {
            continue;
        }
        (decl.install)(table);
        registered.push(decl.name);
    }
    MiddlewareReport { registered }
}

/// Whether `module` satisfies the selector's module dimension.
///
/// A selector with no module constraint accepts everything, which is what
/// [`Selector::all`] means.
fn module_matches(selector: &Selector, module: &'static str) -> bool {
    // `Selector` exposes matching through `matches`, which needs a `HookDecl`;
    // middlewares have no slot. Comparing the rendered form keeps the rule in
    // one place instead of duplicating the `::` boundary logic.
    let probe = crate::hook_registry::HookDecl {
        id: module,
        module,
        slot: crate::hook_registry::Slot::Bootstrap,
        tags: &[],
        priority: 0,
        install: None,
        build: None,
    };
    selector.matches(&probe)
}
