//! Unified handler context for declarative hooks.
//!
//! This is the `ctx` in the `#[hook]` / `impl Hook<E>` surface: a single
//! façade over the event plus the infrastructure the handler needs. It exists
//! so users write one signature:
//!
//! ```ignore
//! impl Hook<RecordEvent> for Slugify {
//!     async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<()> {
//!         let title = ctx.event().record.get_str("title");
//!         ctx.event_mut().record.set("slug", to_slug(&title));
//!         ctx.next().await
//!     }
//! }
//! ```
//!
//! without lifetimes, `Pin`, `Box` or `Arc::clone` punctuation.
//!
//! # Why infrastructure lives on `Ctx`
//!
//! PocketBase's handlers reach the app through `e.App`. Ferrobase's events
//! carry an `Option<AppHandle>` (`crate::app`), and `Ctx` exposes it as typed
//! accessors ([`Ctx::app`], [`Ctx::settings`]).
//! Those are compile-time known methods on a concrete type, so nothing here
//! needs `Any`/`downcast` — the runtime type check that would otherwise make a
//! wrong type compile fine and fail at runtime.
//!
//! Business state does *not* live here. It belongs in the handler struct's own
//! fields (`self.sink`, `self.counter`), which keeps it compile-time typed and
//! directly assertable from a test.

use std::sync::Arc;

use crate::app::App;
use crate::async_hooks::{BoxHookFuture, ChainEvent};
use crate::error::Error;
use crate::settings::SharedSettings;

/// The façade a declarative handler receives as its first parameter.
///
/// Borrows the event for `'a`; every accessor is on that borrow, so a handler
/// cannot outlive the event it mutates.
pub struct Ctx<'a, E> {
    event: &'a mut E,
    /// Captured once at construction so [`Ctx::app`] does not re-upgrade on
    /// every call, and so a handler that drops the app mid-run still sees a
    /// consistent answer within one call.
    app: Option<Arc<App>>,
    /// Which declaration bound this handler.
    ///
    /// Carried so [`Ctx::logger`] can stamp every record with the module and
    /// handler that produced it — the design's promise that "the module name
    /// shows up in the log, so you can tell which group installed it".
    origin: HookOrigin,
}

/// The declaration that bound the running handler.
///
/// Populated by the generated binder. Hand-built `Ctx` values leave it at the
/// default, which the logger prints as `-`, so a missing origin is visible
/// rather than silently blank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookOrigin {
    /// The `module = "..."` string from `#[hook]`, or `"-"` when unknown.
    pub module: &'static str,
    /// The slot the declaration bound to, e.g. `"record_create_success"`.
    ///
    /// Needed because one `impl` may stack several `#[hook]` attributes, so
    /// `handler` alone cannot tell the three bindings apart in a log line.
    pub slot: &'static str,
    /// The handler type name; several slots may share one name.
    pub handler: &'static str,
}

impl Default for HookOrigin {
    /// Hand-written so the "unknown" origin is spelled one way only: the
    /// derived version would yield `("", "", "")` while [`HookOrigin::UNKNOWN`]
    /// is `("-", "-", "-")`, and the logger prints whichever it was given.
    fn default() -> Self {
        Self::UNKNOWN
    }
}

impl HookOrigin {
    /// Unknown origin, used by hand-built contexts.
    pub const UNKNOWN: Self = Self {
        module: "-",
        slot: "-",
        handler: "-",
    };
}

/// A [`Ctx`]-scoped logger.
///
/// Wraps the `tracing` macros so every record carries `module`, `slot` and
/// `handler` without the caller repeating them. The design writes this as
/// `ctx.logger().info(...)`; the fields are what make the output attributable.
#[derive(Debug, Clone, Copy)]
pub struct HookLogger {
    origin: HookOrigin,
}

impl HookLogger {
    /// The origin stamped on this logger's records.
    pub fn origin(&self) -> HookOrigin {
        self.origin
    }

    /// Records at `INFO`.
    pub fn info(&self, message: impl std::fmt::Display) {
        tracing::info!(
            module = self.origin.module,
            slot = self.origin.slot,
            handler = self.origin.handler,
            "{message}"
        );
    }

    /// Records at `WARN`.
    pub fn warn(&self, message: impl std::fmt::Display) {
        tracing::warn!(
            module = self.origin.module,
            slot = self.origin.slot,
            handler = self.origin.handler,
            "{message}"
        );
    }

    /// Records at `ERROR`.
    pub fn error(&self, message: impl std::fmt::Display) {
        tracing::error!(
            module = self.origin.module,
            slot = self.origin.slot,
            handler = self.origin.handler,
            "{message}"
        );
    }

    /// Records at `DEBUG`.
    pub fn debug(&self, message: impl std::fmt::Display) {
        tracing::debug!(
            module = self.origin.module,
            slot = self.origin.slot,
            handler = self.origin.handler,
            "{message}"
        );
    }
}

/// An event that can hand out the running app.
///
/// Every core event already has `app() -> Option<Arc<App>>` through the
/// `event_app_accessor!` macro; this trait lets [`Ctx::new`] use it generically
/// so the generated handler code never names the concrete event type.
pub trait AppAccess {
    /// The running app, or `None` when the event carries no handle.
    fn app_value(&self) -> Option<Arc<App>>;
}

impl<'a, E> Ctx<'a, E> {
    /// Builds a context around `event`, upgrading the app handle once.
    ///
    /// Used by the trigger paths that hold `Arc<App>` directly; avoids the
    /// weak-reference round trip.
    pub fn with_app(event: &'a mut E, app: Option<Arc<App>>) -> Self {
        Self {
            event,
            app,
            origin: HookOrigin::UNKNOWN,
        }
    }

    /// The event under mutation.
    pub fn event(&self) -> &E {
        self.event
    }

    /// The event under mutation, mutably.
    pub fn event_mut(&mut self) -> &mut E {
        self.event
    }
}

impl<E> Ctx<'_, E> {
    /// The live app, or [`Error::Hook`] when the event carries no handle.
    ///
    /// Mirrors PocketBase's `e.App`, except that Ferrobase keeps the handle
    /// weak so an event cannot keep the database alive; a handler that needs
    /// the app must obtain it here for the duration of the call.
    pub fn app(&self) -> Result<Arc<App>, Error> {
        self.app
            .clone()
            .ok_or_else(|| Error::Hook("the hook event carries no app handle".to_owned()))
    }

    /// The current settings snapshot.
    ///
    /// The snapshot is an `Arc`, so holding it across an `await` is free.
    pub fn settings(&self) -> Result<SharedSettings, Error> {
        Ok(self.app()?.settings())
    }

    /// Whether an app handle is available without trying to obtain it.
    ///
    /// Equivalent to PocketBase's "is `e.App` nil" check; lets a handler take
    /// the silent-stop branch (`return Ok(())`) instead of erroring.
    #[must_use]
    pub fn has_app(&self) -> bool {
        self.app.is_some()
    }

    /// The app's database handle, or [`Error::Hook`] without an app.
    ///
    /// The design lists this as one of the "infrastructure parameters" a
    /// handler reads off `ctx` instead of taking as arguments, so a handler
    /// never has to reach through two layers to run a query. It forwards to
    /// [`App::db`], hence the `Result`: the app handle itself is optional.
    pub fn db(&self) -> Result<&ferrobase_db::Database, Error> {
        // Borrow through `self.app` rather than `self.app()`: the latter hands
        // back an owned `Arc`, so a `&Database` taken from it would outlive its
        // temporary. The handle in `self` lives as long as the context.
        self.app
            .as_ref()
            .map(|app| app.db())
            .ok_or_else(|| Error::Hook("the hook event carries no app handle".to_owned()))
    }

    /// A logger that stamps this handler's `module`, `slot` and type on every record.
    ///
    /// Cheap to construct (three `&'static str`), so it is returned by value
    /// rather than cached. Never fails: a context without an origin still
    /// logs, with `-` standing in for the unknown fields.
    #[must_use]
    pub fn logger(&self) -> HookLogger {
        HookLogger {
            origin: self.origin,
        }
    }

    /// The declaration that bound this handler.
    #[must_use]
    pub fn origin(&self) -> HookOrigin {
        self.origin
    }
}

impl<'a, E: AppAccess> Ctx<'a, E> {
    /// Builds a context, taking the app from the event itself.
    ///
    /// This is the constructor the generated handler uses: the event already
    /// carries the weak handle (`event.app()`), so no trigger path has to pass
    /// one in.
    pub fn new(event: &'a mut E) -> Self {
        let app = event.app_value();
        Self {
            event,
            app,
            origin: HookOrigin::UNKNOWN,
        }
    }

    /// Builds a context that knows which declaration bound the handler.
    ///
    /// This is what the generated binder uses, so [`Ctx::logger`] can attribute
    /// every record to its `module`, `slot` and handler type. The slot is not
    /// redundant: one `impl` may stack several `#[hook]` attributes, and then the
    /// handler name alone cannot tell the bindings apart.
    pub fn with_origin(
        event: &'a mut E,
        module: &'static str,
        slot: &'static str,
        handler: &'static str,
    ) -> Self {
        let app = event.app_value();
        Self {
            event,
            app,
            origin: HookOrigin {
                module,
                slot,
                handler,
            },
        }
    }
}

impl<E: ChainEvent> Ctx<'_, E> {
    /// Runs the rest of the chain exactly once — PocketBase's `e.Next()`.
    ///
    /// Delegates to [`ChainEvent::next`], which owns the "exactly once" rule:
    /// a second call after the remainder already ran is a documented no-op.
    ///
    /// The name is deliberate: it is PocketBase's `e.Next()`, and every
    /// documented example reads `ctx.next().await`. Renaming it to satisfy the
    /// iterator lint would break that correspondence.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> BoxHookFuture<'_> {
        self.event.next()
    }
}

/// A declarative chain handler.
///
/// Implemented on a user struct via the `#[hook]` attribute; the struct's
/// fields are its business state. `Output` is `Result<()>` for ordinary chain
/// handlers and is generalised by [`Middleware`] for wrap-around ones, so both
/// shapes share the registry.
pub trait Hook<E>: Send + Sync {
    /// Handles one event, optionally driving the rest of the chain.
    fn call(&self, ctx: &mut Ctx<'_, E>) -> impl Future<Output = Result<(), Error>> + Send;
}

/// A wrap-around handler whose output is not `Result<()>`.
///
/// Route middlewares return the downstream [`axum::response::Response`]; a
/// `Hook` cannot express that because its `call` returns `Result<()>`. Keeping
/// this as a sibling trait (rather than a second registry) lets the same
/// declaration and selector handle both.
pub trait Middleware<E>: Send + Sync {
    /// What the handler ultimately yields to the caller.
    type Output;

    /// Handles one event, typically calling `ctx.next()` and inspecting the
    /// downstream result before returning it.
    fn call(&self, ctx: &mut Ctx<'_, E>) -> impl Future<Output = Self::Output> + Send;
}

#[cfg(test)]
mod tests {
    /// The design's argument for a required `module = "..."` is that
    /// `module_path!()` expands differently per compilation target. The
    /// integration-test half of that is asserted in
    /// `ferrobase-api/tests/design_surface.rs`; this is the library half: inside
    /// the library the path is rooted at the crate, not at the test target.
    #[test]
    fn module_path_is_rooted_at_the_library_crate() {
        let here = module_path!();
        assert!(
            here.starts_with("ferrobase_core"),
            "inside the library the path is rooted at the crate: {here}"
        );
        assert!(
            here.contains("hook_ctx"),
            "the module is part of the path, which is what makes `module_path!()` tempting: {here}"
        );
    }
}
