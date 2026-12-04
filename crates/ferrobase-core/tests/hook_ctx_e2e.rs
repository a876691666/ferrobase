//! End-to-end check of the declarative handler surface.
//!
//! A fake event implements [`AppAccess`] and [`ChainEvent`], so the test can
//! assert the three things the `#[hook]` surface relies on without building a
//! real app: business state lives in the handler struct, the event is mutable
//! through [`Ctx`], and a missing app handle is a recoverable `Err` rather than
//! a panic.
use ferrobase_core::App;
use ferrobase_core::async_hooks::{ChainEvent, NextFn};
use ferrobase_core::error::Error;
use ferrobase_core::hook_ctx::{AppAccess, Ctx, Hook};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default, Clone)]
struct FakeEvent {
    pub n: i32,
    next: Option<NextFn<Self>>,
    next_called: bool,
}

impl ChainEvent for FakeEvent {
    fn set_next(&mut self, next: Option<NextFn<Self>>) {
        self.next = next;
    }
    fn take_next(&mut self) -> Option<NextFn<Self>> {
        self.next.take()
    }
    fn mark_next_called(&mut self) {
        self.next_called = true;
    }
    fn next_called(&self) -> bool {
        self.next_called
    }
}

impl AppAccess for FakeEvent {
    fn app_value(&self) -> Option<Arc<App>> {
        None
    }
}

struct Counter {
    hits: Arc<AtomicU64>,
}

impl Hook<FakeEvent> for Counter {
    async fn call(&self, ctx: &mut Ctx<'_, FakeEvent>) -> Result<(), Error> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        ctx.event_mut().n += 1;
        assert!(!ctx.has_app());
        assert!(ctx.app().is_err());
        ctx.next().await
    }
}

/// `Ctx::with_origin` must be what makes a log record attributable.
///
/// The design's promise (`DESIGN.md:404-410`) is that the module name shows up
/// in the log so you can tell which group installed a handler. That only works
/// if the origin travels with the context, which is what this pins.
#[test]
fn ctx_logger_carries_the_origin() {
    use ferrobase_core::hook_ctx::{Ctx, HookOrigin};

    let mut event = FakeEvent::default();
    let ctx = Ctx::with_origin(
        &mut event,
        "audit::smtp",
        "record_create_success",
        "SmtpAudit",
    );

    let origin = ctx.logger().origin();
    assert_eq!(origin.module, "audit::smtp");
    assert_eq!(origin.slot, "record_create_success");
    assert_eq!(origin.handler, "SmtpAudit");
    assert_eq!(ctx.origin(), origin);

    // A hand-built context has no origin, and says so rather than lying blank.
    let mut bare_event = FakeEvent::default();
    let bare = Ctx::new(&mut bare_event);
    assert_eq!(bare.origin(), HookOrigin::UNKNOWN);
    assert_eq!(bare.logger().origin().module, "-");
}

#[tokio::test]
async fn ctx_and_hook_end_to_end() {
    let hits = Arc::new(AtomicU64::new(0));
    let hook = Counter {
        hits: Arc::clone(&hits),
    };
    let mut event = FakeEvent::default();
    let mut ctx = Ctx::new(&mut event);

    hook.call(&mut ctx).await.unwrap();

    // One dispatch: the handler ran once, observed no app, and event mutation
    // from inside `call` reached the caller's event.
    assert_eq!(hits.load(Ordering::Relaxed), 1);
    assert_eq!(ctx.event().n, 1);
}
