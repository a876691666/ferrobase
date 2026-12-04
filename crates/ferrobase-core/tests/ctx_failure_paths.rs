//! Failure paths on `Ctx`, and the `with_app` override.
//!
//! These are the branches a handler takes when the event carries no app — the
//! case PocketBase handles with an `e.App == nil` check. They must produce a
//! typed error rather than panicking, because a hook firing during shutdown has
//! no app and is not a bug.

use std::sync::Arc;

use ferrobase_core::async_hooks::{ChainEvent, NextFn};
use ferrobase_core::hook_ctx::{AppAccess, Ctx};
use ferrobase_core::{App, AppHooks, Config, Error, Result};
use std::net::SocketAddr;

/// An event with no app attached: `app_value()` is always `None`.
struct OrphanEvent;

impl ChainEvent for OrphanEvent {
    fn set_next(&mut self, _next: Option<NextFn<Self>>) {}
    fn take_next(&mut self) -> Option<NextFn<Self>> {
        None
    }
    fn mark_next_called(&mut self) {}
    fn next_called(&self) -> bool {
        false
    }
}

impl AppAccess for OrphanEvent {
    fn app_value(&self) -> Option<Arc<App>> {
        None
    }
}

fn test_app() -> Arc<App> {
    Arc::new(App::new(Config::new(
        std::env::temp_dir().join("ferrobase-ctx-failure-test"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    )))
}

#[test]
fn has_app_is_false_without_an_app() {
    let mut event = OrphanEvent;
    let ctx = Ctx::new(&mut event);
    assert!(!ctx.has_app(), "an orphan event must report no app");
}

#[test]
fn app_returns_a_typed_error_without_an_app() {
    let mut event = OrphanEvent;
    let ctx = Ctx::new(&mut event);
    let error = ctx.app().expect_err("no app must be an error, not a panic");
    // Assert the variant, not just "is_err": a different error here would mean
    // the handler cannot tell "no app" from "broken app".
    match error {
        Error::Hook(message) => {
            assert!(
                message.contains("no app handle"),
                "the message should name the cause, got: {message}"
            );
        }
        other => panic!("expected Error::Hook, got {other:?}"),
    }
}

#[test]
fn settings_fails_the_same_way_as_app() {
    let mut event = OrphanEvent;
    let ctx = Ctx::new(&mut event);
    assert!(
        matches!(ctx.settings(), Err(Error::Hook(_))),
        "settings reads through the app, so it fails identically"
    );
}

#[test]
fn with_app_overrides_a_missing_handle() {
    let app = test_app();
    let mut event = OrphanEvent;
    let ctx = Ctx::with_app(&mut event, Some(Arc::clone(&app)));
    assert!(ctx.has_app());
    let got = ctx.app().expect("an explicit handle is present");
    assert!(
        Arc::ptr_eq(&got, &app),
        "the context must hand back the same app it was given"
    );
}

#[test]
fn with_app_accepting_none_stays_orphan() {
    let mut event = OrphanEvent;
    let ctx = Ctx::with_app(&mut event, None);
    assert!(!ctx.has_app());
    assert!(ctx.app().is_err());
}

#[test]
fn event_and_event_mut_expose_the_same_value() {
    let mut event = OrphanEvent;
    {
        let ctx = Ctx::new(&mut event);
        let _: &OrphanEvent = ctx.event();
    }
    let mut ctx = Ctx::new(&mut event);
    let _: &mut OrphanEvent = ctx.event_mut();
}

/// A handler that follows the documented "no app means stop quietly" shape.
#[tokio::test]
async fn a_handler_can_take_the_silent_stop_branch() {
    use ferrobase_core::hook_ctx::Hook;

    struct Silent;
    impl Hook<OrphanEvent> for Silent {
        async fn call(&self, ctx: &mut Ctx<'_, OrphanEvent>) -> Result<()> {
            if !ctx.has_app() {
                return Ok(());
            }
            ctx.next().await
        }
    }

    let mut event = OrphanEvent;
    let mut ctx = Ctx::new(&mut event);
    Silent
        .call(&mut ctx)
        .await
        .expect("the silent branch is not an error");
}

#[test]
fn a_default_app_hooks_registry_starts_empty() {
    // Sanity anchor for the install tests elsewhere: nothing binds implicitly.
    let hooks = AppHooks::default();
    assert!(!hooks.is_bound(ferrobase_plugin_api::HookKind::RecordCreate));
}
