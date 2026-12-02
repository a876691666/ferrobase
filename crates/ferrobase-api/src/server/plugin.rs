//! Compile-time route plugin extension point.
//!
//! The core [`ferrobase_core::Plugin`] trait only registers state on
//! [`ferrobase_core::App`]; it has no HTTP types. [`RoutePlugin`] lives in the
//! API crate so a compiled extension can declare routes **and** participate in
//! `OnServe` without a core -> axum dependency. A plugin may implement both
//! traits: register its state with `App::use_plugin` and its HTTP surface with
//! [`crate::server::ServerBuilder::route_plugin`].

use crate::error::ApiError;
use crate::server::{RouteSpec, ServeEvent};

/// A compile-time plugin that contributes HTTP routes and an `OnServe` hook.
///
/// `routes()` is called once when the plugin is installed on a
/// [`crate::server::ServerBuilder`]; returned specs go through the same
/// validation, middleware and manifest path as direct registrations.
/// `on_serve()` then runs after the real listener is bound and before the
/// router is frozen, so it can inspect the bound address and add routes that
/// depend on runtime configuration.
///
/// This is intentionally not Go's dynamic plugin ABI and not a JavaScript
/// runtime: the plugin is linked into the binary.
pub trait RoutePlugin: Send + Sync + 'static {
    /// Human-readable name used by logs and diagnostics.
    fn name(&self) -> &str;

    /// Routes installed before bind/freeze.
    ///
    /// The default is empty; a plugin can use only [`Self::on_serve`] or only
    /// this method.
    fn routes(&self) -> Vec<RouteSpec> {
        Vec::new()
    }

    /// Priority for [`Self::on_serve`] (lower runs first, ties keep
    /// registration order), mirroring PocketBase's `Handler.Priority`.
    fn on_serve_priority(&self) -> i32 {
        0
    }

    /// Startup hook run after bind and before the route table freezes.
    ///
    /// Returning an error aborts startup exactly like a direct `OnServe` hook.
    fn on_serve(&self, _event: &mut ServeEvent<'_>) -> Result<(), ApiError> {
        Ok(())
    }
}
