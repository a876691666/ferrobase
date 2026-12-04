//! Typed, asynchronous hooks.
//!
//! [`AsyncHook`] is the async counterpart of [`crate::hooks::Hook`]. It keeps
//! the same ordering contract (priority ascending, registration order preserved
//! for equal priorities, optional tag filtering) and the same failure
//! semantics: handlers run sequentially and the first error stops the chain.
//!
//! Handlers return boxed futures so a hook body may `await` database, storage or
//! mailer work without forcing every event type to be generic over a future.
//! The future borrows the event for its whole lifetime, which makes it
//! impossible for an `await` point to leave a dangling `&mut E`.
//!
//! The no-op fast path is intentional: [`AsyncHook::trigger`] checks
//! [`AsyncHook::is_empty`] before sorting/allocating, so the lifecycle trigger
//! points cost one branch when no plugin registered a handler.
//!
//! [`AsyncHook::trigger_chain`] adds PocketBase's other trigger shape: the
//! endpoint's default work becomes the last element of the chain and each
//! handler decides whether to continue through [`ChainEvent::next`]
//! (`e.Next()`). That is what lets a handler replace the default pipeline
//! instead of only observing it. [`AsyncHook::trigger_chain_tagged`] and
//! [`AsyncHook::trigger_chain_tagged_any`] are the same shape with the tag
//! filters of [`AsyncHook::trigger_tagged`] and
//! [`AsyncHook::trigger_tagged_any`].
//!
//! Handler lifetime is the async twin of [`crate::hooks::Hook`]: `bind` and
//! `bind_tagged` return a [`HandlerId`] suitable for [`AsyncHook::unbind`], and
//! [`AsyncHook::clear`] removes every handler. That mirrors PocketBase's
//! `Handler.Id` plus `Hook.Unbind`/`Hook.UnbindAll`; as there, there is no
//! `bind_once`.
//!
//! PocketBase's registration shapes are available too:
//!
//! * [`AsyncHook::bind_handler`] takes a [`Handler`] — the Rust spelling of
//!   `hook.Handler[T]` (`id`/`priority`/`func`) — and replaces a handler bound
//!   with the same string id, like `Hook.Bind`;
//! * [`AsyncHook::tagged`] returns a [`TaggedView`], PocketBase's
//!   `TaggedHook`: `hook.tagged("posts").bind(func)` is
//!   `bind_tagged("posts", 0, func)`;
//! * [`AsyncHook::trigger_oneoff`] is `Hook.Trigger(event, oneOff...)`: extra
//!   handlers run once, appended after the registered ones, and are never
//!   registered.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::error::Result;
use crate::hooks::{HandlerId, PRIORITY_DEFAULT};

/// A boxed hook future borrowing the event for `'a`.
pub type BoxHookFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Wraps a hook body into the closure [`AsyncHook::bind`] expects.
///
/// PocketBase registers a handler as `func(e *core.RecordEvent) error { … }`;
/// Ferrobase's native shape adds the boxed future the engine needs:
///
/// ```text
/// hooks.on_record_create.bind_tagged("posts", 0, |event| {
///     Box::pin(async move {
///         event.record.set("title", "x");
///         event.next().await
///     })
/// });
/// ```
///
/// `hook!` removes that shell without changing any semantics — the body still
/// runs inside [`AsyncHook`]'s chain, still decides whether to continue through
/// [`ChainEvent::next`], and the first `Err` still stops the chain:
///
/// ```text
/// use ferrobase_core::hook;
///
/// hooks.on_record_create.bind_tagged("posts", 0, hook!(|event| {
///     event.record.set("title", "x");
///     event.next().await
/// }));
/// ```
///
/// `bind` requires a `Fn` handler, so a body that moves a captured value into
/// its future would make the closure `FnOnce`. Name those values in the
/// bracket list and the macro clones them once per call before the body runs
/// (the same `Arc::clone` line PocketBase extensions write by hand):
///
/// ```text
/// let log = Arc::clone(&events);
/// hooks.on_record_create.bind_tagged("posts", 0, hook!(|event| [log] {
///     log.lock().unwrap().push("create");
///     event.next().await
/// }));
/// ```
///
/// Without captures the bracket list is omitted. The macro is a syntax aid, not
/// a separate registration path: the expanded closure is exactly what
/// [`AsyncHook::bind`] always accepted, so `tagged().bind(...)`,
/// `bind_handler(...)` and the declarative `#[on_*]` attributes all keep
/// working unchanged.
#[macro_export]
macro_rules! hook {
    (|$event:ident| [$($capture:ident),* $(,)?] $body:block) => {
        move |$event| {
            $(let $capture = ::std::clone::Clone::clone(&$capture);)*
            ::std::boxed::Box::pin(async move $body)
        }
    };
    (|$event:ident| $body:block) => {
        move |$event| ::std::boxed::Box::pin(async move $body)
    };
    (|_| [$($capture:ident),* $(,)?] $body:block) => {
        move |_| {
            $(let $capture = ::std::clone::Clone::clone(&$capture);)*
            ::std::boxed::Box::pin(async move $body)
        }
    };
    (|_| $body:block) => {
        move |_| ::std::boxed::Box::pin(async move $body)
    };
}

/// One link of a chain trigger: the remainder of the handler list.
///
/// PocketBase keeps the cursor as a plain `func() error` on `hook.Event`
/// (`tools/hook/event.go:24`); Ferrobase has to name the mutable event, so the
/// link is a higher-ranked closure over `&mut E` returning the same boxed
/// future a handler returns. The event owns an [`Option`] of this, which is why
/// it is an [`Arc`]: cloning an armed event copies the cursor instead of
/// forking the chain into a second, incompatible type.
pub type NextFn<E> = Arc<dyn for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync>;

/// The event side of a PocketBase-style hook chain.
///
/// PocketBase embeds `hook.Event` in every event struct, so any handler can
/// call `e.Next()` to run the remaining handlers (and the endpoint default
/// appended by `Trigger`). Ferrobase cannot embed a struct, so the cursor is
/// two fields on the event (`next`, `next_called`) and this trait is the one
/// way to move them. It is implemented by the request-level core events; the
/// impls are macro-generated (see [`crate::events`]) so the plumbing exists
/// once per event without hand-written copies.
///
/// [`AsyncHook::trigger_chain`] arms the cursor one step ahead of each handler.
/// A handler that calls [`next`](ChainEvent::next) runs every later handler and
/// finally the default; one that returns without calling it ends the chain, so
/// the default never runs. The second call to `next()` is a no-op, which keeps
/// a handler that loops or retries from running the remainder twice.
pub trait ChainEvent: Sized + Send {
    /// Arms the event with the remainder of the chain (`None` ends it).
    fn set_next(&mut self, next: Option<NextFn<Self>>);

    /// Takes the remainder out of the event, leaving the cursor empty.
    ///
    /// The trigger builds the links lazily and [`next`](ChainEvent::next) takes
    /// the current one, so a handler that never calls `next()` never reaches
    /// the later links.
    fn take_next(&mut self) -> Option<NextFn<Self>>;

    /// Records that the handler ran the remainder of the chain.
    fn mark_next_called(&mut self);

    /// Returns whether [`next`](ChainEvent::next) already ran the remainder.
    #[must_use]
    fn next_called(&self) -> bool;

    /// PocketBase's `e.Next()`: runs the rest of the chain exactly once.
    ///
    /// The call takes the cursor and awaits the remainder; the terminal link
    /// (the default passed to [`AsyncHook::trigger_chain`]) has no cursor, so
    /// it returns `Ok(())` after the default body. Every handler in the chain
    /// may call it in turn, exactly as each Go handler calls `e.Next()` once.
    ///
    /// The cursor is cleared again after the remainder returns, so a handler
    /// that calls `next()` a second time does not skip ahead even when a later
    /// handler stopped the chain with its own cursor still armed: the second
    /// call is a documented no-op (`Ok(())`). The future borrows the event for
    /// its whole lifetime, so the handler can keep mutating the event after it
    /// returns.
    fn next(&mut self) -> BoxHookFuture<'_> {
        Box::pin(async move {
            self.mark_next_called();
            if let Some(next) = self.take_next() {
                let result = next(self).await;
                // A handler deeper in the chain may have returned without
                // consuming its own cursor, which leaves the following link
                // armed on the event. Clear it before handing control back so
                // this handler's second `next()` cannot resume a chain it
                // already ran.
                self.set_next(None);
                result?;
            }
            Ok(())
        })
    }
}

/// Boxed async handler body shared by [`AsyncHandler`] clones.
///
/// The higher-ranked `for<'a>` bound ties the returned future's borrow to the
/// event reference passed to the handler, so the handler cannot outlive the
/// event it mutates.
pub type AsyncHandlerFn<E> = Arc<dyn for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync>;

/// A single async hook handler.
pub struct AsyncHandler<E> {
    /// Identity assigned by [`AsyncHook::bind`]/[`AsyncHook::bind_tagged`]/
    /// [`AsyncHook::bind_handler`]; pass it to [`AsyncHook::unbind`].
    /// PocketBase names this `Handler.Id`.
    pub id: HandlerId,
    /// Optional collection/topic tag. `None` means "always".
    pub tag: Option<String>,
    /// Lower priorities run first.
    pub priority: i32,
    /// The handler body.
    pub func: AsyncHandlerFn<E>,
    /// PocketBase's string `hook.Handler.Id` (`tools/hook/hook.go:27`), when the
    /// handler was bound through [`AsyncHook::bind_handler`].
    ///
    /// Ferrobase's own identity is the numeric [`AsyncHandler::id`]; this field
    /// keeps the PocketBase id so `bind_handler` can replace a handler that was
    /// bound with the same string id, exactly like `Hook.Bind`. `bind` and
    /// `bind_tagged` leave it `None`.
    pub external_id: Option<String>,
}

impl<E> Clone for AsyncHandler<E> {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            tag: self.tag.clone(),
            priority: self.priority,
            func: Arc::clone(&self.func),
            external_id: self.external_id.clone(),
        }
    }
}

/// PocketBase's `hook.Handler[T]` registration struct
/// (`tools/hook/hook.go:13`), the argument of [`AsyncHook::bind_handler`].
///
/// The Rust spelling of the Go struct: `Id` becomes [`Handler::id`] (`None` and
/// `Some("")` both mean "no id", Go's zero value), `Priority` stays an `i32`
/// and `Func` is the boxed async handler body.
///
/// Build one with [`Handler::new`] and the `with_*` builders:
///
/// ```
/// # use ferrobase_core::async_hooks::{AsyncHook, Handler};
/// # async fn bind(hook: &mut AsyncHook<u32>) {
/// hook.bind_handler(
///     Handler::new(|event| {
///         Box::pin(async move {
///             *event += 1;
///             Ok(())
///         })
///     })
///     .with_id("audit")
///     .with_priority(-10),
/// );
/// # }
/// ```
///
/// Binding with an id that is already in use replaces the previous handler
/// (PocketBase `Hook.Bind`); the numeric [`HandlerId`] the bind call returns is
/// still what [`AsyncHook::unbind`] takes.
pub struct Handler<E> {
    /// PocketBase's `Handler.Id`; a non-empty value replaces the existing
    /// handler with the same id.
    pub id: Option<String>,
    /// Lower priorities run first (PocketBase's `Handler.Priority`).
    pub priority: i32,
    /// The handler body (PocketBase's `Handler.Func`).
    pub func: AsyncHandlerFn<E>,
}

impl<E> Handler<E> {
    /// Creates a handler with no id and the default priority.
    pub fn new<F>(func: F) -> Self
    where
        F: for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        Self {
            id: None,
            priority: PRIORITY_DEFAULT,
            func: Arc::new(func),
        }
    }

    /// Sets PocketBase's `Handler.Id` (used for replace-on-bind).
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Sets PocketBase's `Handler.Priority` (lower runs first).
    #[must_use]
    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }
}

impl<E> Clone for Handler<E> {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            priority: self.priority,
            func: Arc::clone(&self.func),
        }
    }
}

/// An ordered list of async handlers for one event type.
pub struct AsyncHook<E> {
    handlers: Vec<AsyncHandler<E>>,
    /// Monotonic source for [`HandlerId`]s. Never reused, not even after
    /// [`AsyncHook::clear`], so a stale id cannot match a later handler.
    next_id: HandlerId,
}

impl<E> Clone for AsyncHook<E> {
    /// Shallow-clones the registry: the handler list is copied, but every
    /// handler body stays the same `Arc` (PocketBase's shallow app clone shares
    /// the same `*hook.Hook` pointer, `core/db_tx.go:52`). Used by
    /// [`crate::App::scoped`] so a transaction-bound app view runs the same
    /// handlers as the pooled app.
    fn clone(&self) -> Self {
        Self {
            handlers: self.handlers.clone(),
            next_id: self.next_id,
        }
    }
}

impl<E> Default for AsyncHook<E> {
    fn default() -> Self {
        Self {
            handlers: Vec::new(),
            next_id: 0,
        }
    }
}

impl<E> AsyncHook<E> {
    /// Creates an empty hook.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a handler that runs for every trigger.
    ///
    /// Returns the new [`HandlerId`]; ignore it to keep the handler for the
    /// hook's lifetime, or keep it for [`AsyncHook::unbind`].
    pub fn bind<F>(&mut self, func: F) -> HandlerId
    where
        F: for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        let id = self.next_id;
        self.next_id += 1;
        self.handlers.push(AsyncHandler {
            id,
            tag: None,
            priority: PRIORITY_DEFAULT,
            func: Arc::new(func),
            external_id: None,
        });
        id
    }

    /// Registers a handler for a specific collection/topic tag.
    ///
    /// Returns the new [`HandlerId`] for a later [`AsyncHook::unbind`].
    pub fn bind_tagged<F>(&mut self, tag: impl Into<String>, priority: i32, func: F) -> HandlerId
    where
        F: for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        let id = self.next_id;
        self.next_id += 1;
        self.handlers.push(AsyncHandler {
            id,
            tag: Some(tag.into()),
            priority,
            func: Arc::new(func),
            external_id: None,
        });
        id
    }

    /// Registers a PocketBase-style [`Handler`].
    ///
    /// Equivalent to PocketBase `Hook.Bind` (`tools/hook/hook.go:74`): the
    /// handler's [`priority`](Handler::priority) decides its trigger position
    /// and its [`id`](Handler::id) replaces an existing handler with the same
    /// non-empty id instead of appending a second one. As in Go, an empty or
    /// missing id never replaces anything; the registry supplies a fresh
    /// numeric [`HandlerId`], which is the value [`AsyncHook::unbind`] takes.
    ///
    /// Iteration order ([`AsyncHook::handlers`]) keeps the replacement in the
    /// original position; the trigger re-sorts by priority, so the new priority
    /// applies immediately.
    pub fn bind_handler(&mut self, handler: Handler<E>) -> HandlerId {
        self.bind_handler_tagged(None, handler)
    }

    /// PocketBase's `TaggedHook`: a view that binds handlers for one tag.
    ///
    /// `hook.tagged("posts").bind(func)` is exactly
    /// `hook.bind_tagged("posts", PRIORITY_DEFAULT, func)` and returns the same
    /// [`HandlerId`]; a handler bound through the view only observes triggers
    /// whose tag equals `tag` (plus untagged handlers, which the trigger always
    /// runs). The view borrows the hook, so it cannot outlive the bind call.
    pub fn tagged(&mut self, tag: impl Into<String>) -> TaggedView<'_, E> {
        TaggedView {
            hook: self,
            tag: tag.into(),
        }
    }

    /// Shared binder behind [`AsyncHook::bind_handler`] and
    /// [`TaggedView::bind_handler`]: `tag` is the tagged view's tag, `None` for
    /// the plain hook.
    fn bind_handler_tagged(&mut self, tag: Option<String>, handler: Handler<E>) -> HandlerId {
        let Handler { id, priority, func } = handler;
        let external_id = id.filter(|id| !id.is_empty());
        if let Some(external_id) = external_id.as_deref()
            && let Some(existing) = self
                .handlers
                .iter_mut()
                .find(|handler| handler.external_id.as_deref() == Some(external_id))
        {
            // PocketBase replaces the handler in place, keeping its position;
            // priority is re-applied by the trigger's sort.
            existing.priority = priority;
            existing.func = func;
            existing.tag = tag;
            existing.external_id = Some(external_id.to_owned());
            return existing.id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.handlers.push(AsyncHandler {
            id,
            tag,
            priority,
            func,
            external_id,
        });
        id
    }

    /// Removes the handler with `id`, returning whether it was found.
    ///
    /// The relative order of the remaining handlers is preserved and an
    /// already-removed id returns `false`. Equivalent to PocketBase
    /// `Hook.Unbind`.
    pub fn unbind(&mut self, id: HandlerId) -> bool {
        if let Some(index) = self.handlers.iter().position(|handler| handler.id == id) {
            self.handlers.remove(index);
            true
        } else {
            false
        }
    }

    /// Removes every registered handler.
    ///
    /// Issued [`HandlerId`]s stay used: handlers bound afterwards get fresh
    /// ids. Equivalent to PocketBase `Hook.UnbindAll`.
    pub fn clear(&mut self) {
        self.handlers.clear();
    }

    /// Iterates the registered handlers in registration order.
    ///
    /// Read-only diagnostics, not trigger order (priority decides that; equal
    /// priorities keep registration order).
    pub fn handlers(&self) -> impl Iterator<Item = &AsyncHandler<E>> + '_ {
        self.handlers.iter()
    }

    /// Number of registered handlers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.handlers.len()
    }

    /// Returns `true` when no handlers are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    /// Triggers all handlers in priority order.
    ///
    /// The first error stops the chain: later handlers do not run and the error
    /// is returned to the caller. A hook with no handlers is a no-op.
    pub async fn trigger(&self, event: &mut E) -> Result<()> {
        if self.handlers.is_empty() {
            return Ok(());
        }

        let mut handlers: Vec<&AsyncHandler<E>> = self.handlers.iter().collect();
        handlers.sort_by_key(|handler| handler.priority);
        for handler in handlers {
            (handler.func)(event).await?;
        }
        Ok(())
    }

    /// Triggers only handlers bound to `tag` (plus untagged handlers).
    ///
    /// Collection events use the collection name as the tag, so
    /// `bind_tagged("posts", ..)` observes only posts while an untagged handler
    /// observes every collection.
    pub async fn trigger_tagged(&self, tag: &str, event: &mut E) -> Result<()> {
        if self.handlers.is_empty() {
            return Ok(());
        }

        let mut handlers: Vec<&AsyncHandler<E>> = self
            .handlers
            .iter()
            .filter(|handler| handler.tag.as_deref().is_none_or(|value| value == tag))
            .collect();
        handlers.sort_by_key(|handler| handler.priority);
        for handler in handlers {
            (handler.func)(event).await?;
        }
        Ok(())
    }

    /// Triggers only handlers bound to any of `tags` (plus untagged handlers).
    ///
    /// See [`crate::hooks::Hook::trigger_tagged_any`] for why more than one tag
    /// is needed: a record/collection hook may be addressable by both name and
    /// id, and every acceptable tag must observe the same event without running
    /// a handler twice. Priority/registration order is preserved and the first
    /// error stops the chain.
    pub async fn trigger_tagged_any(&self, tags: &[&str], event: &mut E) -> Result<()> {
        if self.handlers.is_empty() {
            return Ok(());
        }

        let mut handlers: Vec<&AsyncHandler<E>> = self
            .handlers
            .iter()
            .filter(|handler| match handler.tag.as_deref() {
                None => true,
                Some(tag) => tags.contains(&tag),
            })
            .collect();
        handlers.sort_by_key(|handler| handler.priority);
        for handler in handlers {
            (handler.func)(event).await?;
        }
        Ok(())
    }

    /// Triggers the registered handlers plus the one-off `handlers`, which run
    /// exactly once and are never registered.
    ///
    /// PocketBase `Hook.Trigger(event, oneOffHandlerFuncs...)`
    /// (`tools/hook/hook.go:153`) appends the extra funcs **after** the
    /// registered handlers and triggers the resulting list. Ferrobase does the
    /// same: the registered handlers run first in trigger order (priority
    /// ascending, registration order for equal priorities) and then the one-off
    /// handlers run in argument order. Like Go's extra funcs, the one-offs are
    /// appended without being sorted by [`Handler::priority`] and their
    /// [`Handler::id`] is not used: they cannot be unbound and a later
    /// [`AsyncHook::trigger`] does not run them.
    ///
    /// This is the **sequential** trigger. PocketBase's `Trigger` is the chain
    /// trigger (each handler calls `e.Next()`); the chain spelling in Ferrobase
    /// is [`AsyncHook::trigger_chain`], whose `default` terminal plays the role
    /// of Go's appended funcs. Use `trigger_oneoff` when the extra handlers only
    /// observe/finish the event, and `trigger_chain` when a handler decides
    /// whether the endpoint's default work runs.
    pub async fn trigger_oneoff(&self, event: &mut E, one_off: Vec<Handler<E>>) -> Result<()> {
        if self.handlers.is_empty() && one_off.is_empty() {
            return Ok(());
        }

        let mut handlers: Vec<&AsyncHandler<E>> = self.handlers.iter().collect();
        handlers.sort_by_key(|handler| handler.priority);
        for handler in handlers {
            (handler.func)(event).await?;
        }
        for handler in &one_off {
            (handler.func)(event).await?;
        }
        Ok(())
    }
}

/// PocketBase's `TaggedHook` view (`tools/hook/hook.go`), returned by
/// [`AsyncHook::tagged`].
///
/// The view is the ergonomic form of [`AsyncHook::bind_tagged`]: it remembers
/// one tag and binds with the default priority, so
/// `hook.tagged("posts").bind(func)` is `hook.bind_tagged("posts", 0, func)`.
/// It borrows the hook mutably, so it cannot outlive the bind call and two
/// views cannot hold the same hook at once.
pub struct TaggedView<'a, E> {
    hook: &'a mut AsyncHook<E>,
    tag: String,
}

impl<'a, E> TaggedView<'a, E> {
    /// The tag every handler bound through this view is filtered by.
    #[must_use]
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// Binds `func` for this view's tag at [`PRIORITY_DEFAULT`].
    ///
    /// Equivalent to [`AsyncHook::bind_tagged`] with this view's tag and
    /// [`PRIORITY_DEFAULT`], and returns the same [`HandlerId`].
    pub fn bind<F>(self, func: F) -> HandlerId
    where
        F: for<'b> Fn(&'b mut E) -> BoxHookFuture<'b> + Send + Sync + 'static,
    {
        self.hook.bind_tagged(self.tag, PRIORITY_DEFAULT, func)
    }

    /// Binds a PocketBase-style [`Handler`] for this view's tag, like
    /// `TaggedHook.Bind`.
    ///
    /// The handler's [`priority`](Handler::priority) and
    /// [`id`](Handler::id) follow [`AsyncHook::bind_handler`]; the view's tag
    /// replaces the handler's implicit "always" tag, so a handler bound here
    /// only observes this tag's triggers.
    pub fn bind_handler(self, handler: Handler<E>) -> HandlerId {
        self.hook.bind_handler_tagged(Some(self.tag), handler)
    }
}

impl<E: ChainEvent + 'static> AsyncHook<E> {
    /// Triggers the hook as a chain whose final element is `default`.
    ///
    /// Equivalent to PocketBase `Hook.Trigger(event, oneOffHandlerFuncs...)`
    /// (`tools/hook/hook.go:153`): the registered handlers run in trigger order
    /// (priority ascending, registration order for equal priorities, no tag
    /// filtering) and `default` — the endpoint's default work — is appended as
    /// the terminal handler. A handler continues the chain with
    /// [`ChainEvent::next`] (`e.Next()`); one that returns without calling it
    /// stops the chain, so neither the later handlers nor `default` run.
    ///
    /// Ordering is identical to [`AsyncHook::trigger`] plus the trailing
    /// default, and the first error stops the chain and is returned: a handler
    /// that fails before calling `next()` prevents the default from running,
    /// and one that fails after it has already run it (the error still wins,
    /// matching Go where the remainder was awaited before the handler returned).
    ///
    /// The cursor is reset before the chain starts so a reused event cannot
    /// retain a stale link (PocketBase's `event.setNextFunc(nil)`). Unlike
    /// [`ChainEvent::next`], entering the chain does **not** mark the cursor as
    /// called: `next_called` records what the handler did, not what the trigger
    /// did.
    pub async fn trigger_chain<F>(&self, event: &mut E, default: F) -> Result<()>
    where
        F: for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        self.trigger_chain_selected(event, self.handlers.iter(), default)
            .await
    }

    /// Triggers the matching handlers as a chain, like
    /// [`AsyncHook::trigger_tagged`].
    ///
    /// Filtering is exactly [`AsyncHook::trigger_tagged`]'s: a handler matches
    /// when it is untagged or its tag equals `tag`, and matches keep
    /// priority/registration order. `default` is still the terminal element, so
    /// a trigger where nothing matched (or nothing is bound) still runs the
    /// caller's default work. A matching handler continues with
    /// [`ChainEvent::next`] and gets the same once-per-handler semantics as
    /// [`AsyncHook::trigger_chain`]; one that returns without calling it stops
    /// the chain, skipping the later matches and the default.
    ///
    /// The `is_empty` fast path matches [`AsyncHook::trigger_tagged`]'s: with no
    /// handler bound there is nothing to filter or sort. Unlike `trigger_tagged`,
    /// which is a no-op in that case, the default still runs because it is the
    /// chain's terminal element.
    pub async fn trigger_chain_tagged<F>(&self, tag: &str, event: &mut E, default: F) -> Result<()>
    where
        F: for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        let handlers = self
            .handlers
            .iter()
            .filter(|handler| handler.tag.as_deref().is_none_or(|value| value == tag));
        self.trigger_chain_selected(event, handlers, default).await
    }

    /// Triggers the handlers matching any of `tags` as a chain.
    ///
    /// Same multi-tag semantics as [`AsyncHook::trigger_tagged_any`]: a handler
    /// matches when it is untagged or its tag is in `tags`, and it runs **once**
    /// even when several given tags would match (the filter is a single
    /// `contains`, not a per-tag loop). That covers the record/collection case
    /// where an event is addressable by both name and id. Priority/registration
    /// order is preserved, `default` stays terminal and runs even when nothing
    /// matched, and [`ChainEvent::next`] behaves exactly as in
    /// [`AsyncHook::trigger_chain`].
    pub async fn trigger_chain_tagged_any<F>(
        &self,
        tags: &[&str],
        event: &mut E,
        default: F,
    ) -> Result<()>
    where
        F: for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        let handlers = self
            .handlers
            .iter()
            .filter(|handler| match handler.tag.as_deref() {
                None => true,
                Some(tag) => tags.contains(&tag),
            });
        self.trigger_chain_selected(event, handlers, default).await
    }

    /// Shared body of every chain trigger: sorts the already-filtered handlers
    /// by priority, appends `default` and runs the linked chain.
    async fn trigger_chain_selected<'a, F, I>(
        &'a self,
        event: &mut E,
        handlers: I,
        default: F,
    ) -> Result<()>
    where
        F: for<'b> Fn(&'b mut E) -> BoxHookFuture<'b> + Send + Sync + 'static,
        I: Iterator<Item = &'a AsyncHandler<E>>,
    {
        // No handler bound at all: the default is the whole chain. This is the
        // allocation-free shape of `trigger_tagged`'s empty fast path, except
        // the default still runs (the one thing `trigger_tagged` has no concept
        // of). A tag filter that matches nothing falls through to the general
        // path, which builds the same one-element chain.
        if self.handlers.is_empty() {
            event.set_next(None);
            let result = default(event).await;
            event.set_next(None);
            return result;
        }

        let mut handlers: Vec<&AsyncHandler<E>> = handlers.collect();
        handlers.sort_by_key(|handler| handler.priority);
        let mut steps: Vec<AsyncHandlerFn<E>> = handlers
            .into_iter()
            .map(|handler| Arc::clone(&handler.func))
            .collect();
        steps.push(Arc::new(default));

        event.set_next(None);
        let first = chain_link(Arc::new(steps), 0);
        let result = first(event).await;
        // PocketBase passes the event by value, so its cursor never outlives the
        // trigger on the caller's copy. With `&mut` the field would survive, so
        // clear it explicitly: after the trigger returns, a handler that stopped
        // the chain must not leave the remainder reachable through a stray
        // `event.next()`.
        event.set_next(None);
        result
    }
}

/// Builds the link for step `index`: it arms the event with the following link
/// and then runs that step's handler.
///
/// PocketBase builds the links eagerly from the end of the handler list
/// (`tools/hook/hook.go:166`); building them lazily here is equivalent because
/// every link restores the next step before the handler runs, and it means a
/// handler that never calls [`ChainEvent::next`] never allocates the rest of
/// the chain.
fn chain_link<E: ChainEvent + 'static>(
    steps: Arc<Vec<AsyncHandlerFn<E>>>,
    index: usize,
) -> NextFn<E> {
    Arc::new(move |event: &mut E| -> BoxHookFuture<'_> {
        let next_index = index + 1;
        let next = if next_index < steps.len() {
            Some(chain_link(Arc::clone(&steps), next_index))
        } else {
            None
        };
        event.set_next(next);
        (steps[index])(event)
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::error::Error;
    use crate::hooks::hook_error;

    #[tokio::test]
    async fn runs_in_priority_then_registration_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<u32> = AsyncHook::new();

        let first = Arc::clone(&order);
        hook.bind_tagged("posts", 10, move |_| {
            let first = Arc::clone(&first);
            Box::pin(async move {
                first.lock().unwrap().push("late");
                Ok(())
            })
        });
        let second = Arc::clone(&order);
        hook.bind_tagged("posts", -5, move |_| {
            let second = Arc::clone(&second);
            Box::pin(async move {
                second.lock().unwrap().push("early");
                Ok(())
            })
        });
        let third = Arc::clone(&order);
        hook.bind(move |_| {
            let third = Arc::clone(&third);
            Box::pin(async move {
                third.lock().unwrap().push("default");
                Ok(())
            })
        });

        hook.trigger_tagged("posts", &mut 1).await.unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["early", "default", "late"]);
    }

    #[tokio::test]
    async fn tag_filter_skips_other_collections() {
        let mut hook: AsyncHook<u32> = AsyncHook::new();
        hook.bind_tagged("posts", 0, |event| {
            Box::pin(async move {
                *event += 10;
                Ok(())
            })
        });
        hook.bind_tagged("users", 0, |event| {
            Box::pin(async move {
                *event += 100;
                Ok(())
            })
        });

        let mut value = 0;
        hook.trigger_tagged("posts", &mut value).await.unwrap();
        assert_eq!(value, 10);
    }

    #[tokio::test]
    async fn trigger_tagged_any_matches_every_given_tag() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<u32> = AsyncHook::new();

        for tag in ["posts", "abc123", "users"] {
            let seen = Arc::clone(&seen);
            hook.bind_tagged(tag, 0, move |event| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    seen.lock().unwrap().push(tag);
                    *event += 1;
                    Ok(())
                })
            });
        }
        let seen_default = Arc::clone(&seen);
        hook.bind(move |event| {
            let seen = Arc::clone(&seen_default);
            Box::pin(async move {
                seen.lock().unwrap().push("default");
                *event += 1000;
                Ok(())
            })
        });

        let mut value = 0;
        hook.trigger_tagged_any(&["posts", "abc123"], &mut value)
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec!["posts", "abc123", "default"]);
        assert_eq!(value, 1002);
    }

    #[tokio::test]
    async fn first_error_stops_the_chain() {
        let mut hook: AsyncHook<u32> = AsyncHook::new();
        hook.bind(|_| Box::pin(async { Err(hook_error("boom")) }));
        hook.bind(|event| {
            Box::pin(async move {
                *event += 1;
                Ok(())
            })
        });

        let mut value = 0;
        assert!(hook.trigger(&mut value).await.is_err());
        assert_eq!(value, 0);
    }

    #[tokio::test]
    async fn empty_hook_is_a_noop() {
        let hook: AsyncHook<u32> = AsyncHook::new();
        assert!(hook.is_empty());
        let mut value = 7;
        hook.trigger(&mut value).await.unwrap();
        hook.trigger_tagged("posts", &mut value).await.unwrap();
        assert_eq!(value, 7);
    }

    #[tokio::test]
    async fn awaits_between_handlers_in_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<u32> = AsyncHook::new();

        let first = Arc::clone(&order);
        hook.bind(move |_| {
            let first = Arc::clone(&first);
            Box::pin(async move {
                tokio::task::yield_now().await;
                first.lock().unwrap().push(1);
                Ok(())
            })
        });
        let second = Arc::clone(&order);
        hook.bind(move |_| {
            let second = Arc::clone(&second);
            Box::pin(async move {
                second.lock().unwrap().push(2);
                Ok(())
            })
        });

        hook.trigger(&mut 0).await.unwrap();
        assert_eq!(*order.lock().unwrap(), vec![1, 2]);
    }

    #[tokio::test]
    async fn bind_returns_unique_increasing_ids() {
        let mut hook: AsyncHook<u32> = AsyncHook::new();
        let untagged = hook.bind(|_| Box::pin(async { Ok(()) }));
        let tagged = hook.bind_tagged("posts", 10, |_| Box::pin(async { Ok(()) }));
        let other = hook.bind_tagged("users", -5, |_| Box::pin(async { Ok(()) }));

        assert!(untagged < tagged);
        assert!(tagged < other);
        assert_eq!(
            hook.handlers()
                .map(|handler| handler.id)
                .collect::<Vec<_>>(),
            vec![untagged, tagged, other]
        );
    }

    #[tokio::test]
    async fn unbind_removes_the_middle_handler_and_keeps_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<u32> = AsyncHook::new();

        let first = Arc::clone(&order);
        let first_id = hook.bind_tagged("posts", 0, move |_| {
            let first = Arc::clone(&first);
            Box::pin(async move {
                first.lock().unwrap().push("first");
                Ok(())
            })
        });
        let middle = Arc::clone(&order);
        let middle_id = hook.bind_tagged("posts", 0, move |_| {
            let middle = Arc::clone(&middle);
            Box::pin(async move {
                middle.lock().unwrap().push("middle");
                Ok(())
            })
        });
        let last = Arc::clone(&order);
        let last_id = hook.bind_tagged("posts", 0, move |_| {
            let last = Arc::clone(&last);
            Box::pin(async move {
                last.lock().unwrap().push("last");
                Ok(())
            })
        });

        assert_eq!(hook.len(), 3);
        assert!(hook.unbind(middle_id));
        assert_eq!(hook.len(), 2);
        assert_eq!(
            hook.handlers()
                .map(|handler| handler.id)
                .collect::<Vec<_>>(),
            vec![first_id, last_id]
        );
        assert!(!hook.unbind(middle_id), "a second unbind must report false");

        hook.trigger_tagged("posts", &mut 0).await.unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["first", "last"]);
    }

    #[tokio::test]
    async fn unbind_unknown_id_returns_false() {
        let mut hook: AsyncHook<u32> = AsyncHook::new();
        let id = hook.bind(|event| {
            Box::pin(async move {
                *event += 1;
                Ok(())
            })
        });

        assert!(!hook.unbind(id + 1));
        assert!(!hook.unbind(HandlerId::MAX));
        assert_eq!(hook.len(), 1);

        let mut value = 0;
        hook.trigger(&mut value).await.unwrap();
        assert_eq!(value, 1, "the surviving handler still runs");
    }

    #[tokio::test]
    async fn clear_removes_every_handler_and_does_not_reuse_ids() {
        let mut hook: AsyncHook<u32> = AsyncHook::new();
        let first = hook.bind(|event| {
            Box::pin(async move {
                *event += 1;
                Ok(())
            })
        });
        let second = hook.bind_tagged("posts", 0, |event| {
            Box::pin(async move {
                *event += 10;
                Ok(())
            })
        });

        hook.clear();
        assert!(hook.is_empty());
        assert_eq!(hook.len(), 0);
        assert_eq!(hook.handlers().count(), 0);

        let mut value = 0;
        hook.trigger(&mut value).await.unwrap();
        hook.trigger_tagged("posts", &mut value).await.unwrap();
        assert_eq!(value, 0);

        let fresh = hook.bind(|_| Box::pin(async { Ok(()) }));
        assert!(fresh > first && fresh > second);
    }

    /// Minimal [`ChainEvent`] implementation: enough state to observe ordering
    /// and the cursor without depending on an API request event.
    #[derive(Default)]
    struct ChainTestEvent {
        value: i32,
        next: Option<NextFn<Self>>,
        next_called: bool,
    }

    impl ChainEvent for ChainTestEvent {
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

    #[tokio::test]
    async fn next_runs_the_default_and_the_handler_can_mutate_after_it() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();

        let handler_order = Arc::clone(&order);
        hook.bind(move |event| {
            let handler_order = Arc::clone(&handler_order);
            Box::pin(async move {
                handler_order.lock().unwrap().push("handler-before");
                event.next().await?;
                handler_order.lock().unwrap().push("handler-after");
                event.value += 1;
                Ok(())
            })
        });

        let mut event = ChainTestEvent::default();
        let default_order = Arc::clone(&order);
        hook.trigger_chain(&mut event, move |event| {
            let default_order = Arc::clone(&default_order);
            Box::pin(async move {
                event.value += 10;
                default_order.lock().unwrap().push("default");
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(
            *order.lock().unwrap(),
            vec!["handler-before", "default", "handler-after"]
        );
        assert_eq!(
            event.value, 11,
            "the handler's post-default mutation must survive"
        );
        assert!(event.next_called());
    }

    #[tokio::test]
    async fn not_calling_next_skips_the_default() {
        let defaults = Arc::new(AtomicUsize::new(0));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();
        hook.bind(|event| {
            Box::pin(async move {
                event.value += 1;
                Ok(())
            })
        });

        let mut event = ChainTestEvent::default();
        let default_runs = Arc::clone(&defaults);
        hook.trigger_chain(&mut event, move |_| {
            let default_runs = Arc::clone(&default_runs);
            Box::pin(async move {
                default_runs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(event.value, 1);
        assert_eq!(
            defaults.load(Ordering::SeqCst),
            0,
            "a handler that never calls next() must skip the default"
        );
        assert!(!event.next_called());
    }

    #[tokio::test]
    async fn an_error_before_next_propagates_and_skips_the_default() {
        let defaults = Arc::new(AtomicUsize::new(0));
        let later_handlers = Arc::new(AtomicUsize::new(0));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();

        hook.bind(|_| Box::pin(async { Err(hook_error("boom")) }));
        let later = Arc::clone(&later_handlers);
        hook.bind(move |_| {
            let later = Arc::clone(&later);
            Box::pin(async move {
                later.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });

        let mut event = ChainTestEvent::default();
        let default_runs = Arc::clone(&defaults);
        let error = hook
            .trigger_chain(&mut event, move |_| {
                let default_runs = Arc::clone(&default_runs);
                Box::pin(async move {
                    default_runs.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })
            .await
            .unwrap_err();

        assert!(
            matches!(error, Error::Hook(ref message) if message == "boom"),
            "the handler error must reach the caller, got {error:?}"
        );
        assert_eq!(defaults.load(Ordering::SeqCst), 0);
        assert_eq!(later_handlers.load(Ordering::SeqCst), 0);
        assert_eq!(event.value, 0);
    }

    #[tokio::test]
    async fn a_second_next_call_is_a_no_op() {
        let defaults = Arc::new(AtomicUsize::new(0));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();
        hook.bind(|event| {
            Box::pin(async move {
                event.next().await?;
                event.next().await?;
                event.value += 1;
                Ok(())
            })
        });

        let mut event = ChainTestEvent::default();
        let default_runs = Arc::clone(&defaults);
        hook.trigger_chain(&mut event, move |event| {
            let default_runs = Arc::clone(&default_runs);
            Box::pin(async move {
                event.value += 10;
                default_runs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(
            defaults.load(Ordering::SeqCst),
            1,
            "next() must run the remainder exactly once"
        );
        assert_eq!(event.value, 11);
    }

    #[tokio::test]
    async fn a_second_next_call_does_not_resume_a_chain_stopped_halfway() {
        let defaults = Arc::new(AtomicUsize::new(0));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();

        // The first handler calls next() twice; the second handler stops the
        // chain, leaving its own cursor armed until the first handler closes it.
        hook.bind(|event| {
            Box::pin(async move {
                event.next().await?;
                event.next().await?;
                Ok(())
            })
        });
        hook.bind(|event| {
            Box::pin(async move {
                event.value += 1;
                Ok(())
            })
        });

        let mut event = ChainTestEvent::default();
        let default_runs = Arc::clone(&defaults);
        hook.trigger_chain(&mut event, move |_| {
            let default_runs = Arc::clone(&default_runs);
            Box::pin(async move {
                default_runs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(event.value, 1);
        assert_eq!(
            defaults.load(Ordering::SeqCst),
            0,
            "the second next() must not run a default the stopped chain skipped"
        );
    }

    #[tokio::test]
    async fn chain_runs_handlers_in_priority_order_then_the_default() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();

        let late = Arc::clone(&order);
        hook.bind_tagged("posts", 10, move |event| {
            let late = Arc::clone(&late);
            Box::pin(async move {
                late.lock().unwrap().push("late");
                event.next().await
            })
        });
        let early = Arc::clone(&order);
        hook.bind_tagged("posts", -5, move |event| {
            let early = Arc::clone(&early);
            Box::pin(async move {
                early.lock().unwrap().push("early");
                event.next().await
            })
        });

        let mut event = ChainTestEvent::default();
        let default_order = Arc::clone(&order);
        hook.trigger_chain(&mut event, move |_| {
            let default_order = Arc::clone(&default_order);
            Box::pin(async move {
                default_order.lock().unwrap().push("default");
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(
            *order.lock().unwrap(),
            vec!["early", "late", "default"],
            "registered handlers keep trigger order and the default is terminal"
        );
    }

    #[tokio::test]
    async fn next_without_an_armed_chain_is_ok_and_marks_the_cursor() {
        let mut event = ChainTestEvent::default();
        event.next().await.unwrap();
        assert!(event.next_called());
        event.next().await.unwrap();
        assert!(event.next_called());
    }

    #[tokio::test]
    async fn tagged_chain_skips_other_tags_but_still_runs_the_default() {
        let defaults = Arc::new(AtomicUsize::new(0));
        let other_tag = Arc::new(AtomicUsize::new(0));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();

        let unmatched = Arc::clone(&other_tag);
        hook.bind_tagged("users", 0, move |_| {
            let unmatched = Arc::clone(&unmatched);
            Box::pin(async move {
                unmatched.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });
        hook.bind_tagged("posts", 0, |event| {
            Box::pin(async move {
                event.value += 1;
                event.next().await
            })
        });

        let mut event = ChainTestEvent::default();
        let default_runs = Arc::clone(&defaults);
        hook.trigger_chain_tagged("posts", &mut event, move |event| {
            let default_runs = Arc::clone(&default_runs);
            Box::pin(async move {
                event.value += 10;
                default_runs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(
            other_tag.load(Ordering::SeqCst),
            0,
            "a handler tagged users must not observe a posts-only chain"
        );
        assert_eq!(
            event.value, 11,
            "the posts handler's next() ran the default"
        );
        assert_eq!(defaults.load(Ordering::SeqCst), 1);
        assert!(event.next_called());
    }

    #[tokio::test]
    async fn tagged_any_chain_runs_every_matching_handler_then_the_default() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();

        for (tag, priority) in [("posts", 10), ("abc123", -5), ("users", 0)] {
            let order = Arc::clone(&order);
            hook.bind_tagged(tag, priority, move |event| {
                let order = Arc::clone(&order);
                Box::pin(async move {
                    order.lock().unwrap().push(tag);
                    event.next().await
                })
            });
        }

        let mut event = ChainTestEvent::default();
        let default_order = Arc::clone(&order);
        hook.trigger_chain_tagged_any(&["posts", "abc123"], &mut event, move |_| {
            let default_order = Arc::clone(&default_order);
            Box::pin(async move {
                default_order.lock().unwrap().push("default");
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(
            *order.lock().unwrap(),
            vec!["abc123", "posts", "default"],
            "both matching tags run in priority order, the users handler does not, and the default is terminal"
        );
        assert!(event.next_called());
    }

    #[tokio::test]
    async fn an_empty_hook_still_runs_the_chain_default() {
        let defaults = Arc::new(AtomicUsize::new(0));
        let hook: AsyncHook<ChainTestEvent> = AsyncHook::new();
        let mut event = ChainTestEvent::default();

        let counter = Arc::clone(&defaults);
        hook.trigger_chain(&mut event, move |_| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
        .await
        .unwrap();

        let counter = Arc::clone(&defaults);
        hook.trigger_chain_tagged("posts", &mut event, move |_| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
        .await
        .unwrap();

        let counter = Arc::clone(&defaults);
        hook.trigger_chain_tagged_any(&["posts", "abc123"], &mut event, move |_| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(
            defaults.load(Ordering::SeqCst),
            3,
            "the default is the whole chain when no handler is bound"
        );
        assert!(
            !event.next_called(),
            "the trigger must not mark the cursor on the handler's behalf"
        );
    }

    /// PocketBase `Hook.Bind`: the [`Handler`]'s priority decides the trigger
    /// position (not the registration order) and the returned [`HandlerId`]
    /// unbinds it.
    #[tokio::test]
    async fn bind_handler_honours_priority_and_returns_an_unbindable_id() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<u32> = AsyncHook::new();

        let late = Arc::clone(&order);
        let late_id = hook.bind_handler(
            Handler::new(move |_| {
                let late = Arc::clone(&late);
                Box::pin(async move {
                    late.lock().unwrap().push("late");
                    Ok(())
                })
            })
            .with_id("late")
            .with_priority(10),
        );
        let early = Arc::clone(&order);
        let early_id = hook.bind_handler(
            Handler::new(move |_| {
                let early = Arc::clone(&early);
                Box::pin(async move {
                    early.lock().unwrap().push("early");
                    Ok(())
                })
            })
            .with_priority(-5),
        );

        assert!(
            late_id < early_id,
            "the ids follow the bind order, not the priority"
        );
        hook.trigger(&mut 0).await.unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            vec!["early", "late"],
            "priority, not the bind order, decides the trigger position"
        );

        assert!(hook.unbind(late_id));
        assert_eq!(hook.len(), 1);
        assert!(
            !hook.unbind(late_id),
            "a second unbind must report false, like the plain bind path"
        );
        order.lock().unwrap().clear();
        hook.trigger(&mut 0).await.unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["early"]);
    }

    /// PocketBase `Hook.Bind` replaces a handler with the same non-empty
    /// `Handler.Id` instead of appending a second one
    /// (`tools/hook/hook.go:74-98`).
    #[tokio::test]
    async fn bind_handler_replaces_the_handler_with_the_same_pocketbase_id() {
        let mut hook: AsyncHook<u32> = AsyncHook::new();
        let first = hook.bind_handler(
            Handler::new(|event| {
                Box::pin(async move {
                    *event += 1;
                    Ok(())
                })
            })
            .with_id("audit")
            .with_priority(10),
        );

        let second = hook.bind_handler(
            Handler::new(|event| {
                Box::pin(async move {
                    *event += 100;
                    Ok(())
                })
            })
            .with_id("audit")
            .with_priority(-10),
        );

        assert_eq!(second, first, "the replacement keeps the numeric id");
        assert_eq!(
            hook.len(),
            1,
            "the same id must not append a second handler"
        );
        assert_eq!(
            hook.handlers()
                .map(|handler| handler.external_id.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("audit")],
            "the PocketBase id stays attached to the replacement"
        );

        let mut value = 0;
        hook.trigger(&mut value).await.unwrap();
        assert_eq!(
            value, 100,
            "the replacement body and its new priority are what runs"
        );
    }

    /// PocketBase `TaggedHook`: `tagged(tag).bind(func)` is the same as
    /// `bind_tagged(tag, 0, func)`, so only that tag observes the handler.
    #[tokio::test]
    async fn tagged_view_binds_for_one_tag_only() {
        let mut hook: AsyncHook<u32> = AsyncHook::new();
        let posts = hook.tagged("posts").bind(|event| {
            Box::pin(async move {
                *event += 10;
                Ok(())
            })
        });
        hook.tagged("users").bind(|event| {
            Box::pin(async move {
                *event += 100;
                Ok(())
            })
        });
        assert_eq!(hook.len(), 2);
        assert_eq!(
            hook.handlers().next().unwrap().tag.as_deref(),
            Some("posts")
        );

        let mut value = 0;
        hook.trigger_tagged("posts", &mut value).await.unwrap();
        assert_eq!(value, 10, "only the matching tag's handler may run");

        assert!(
            hook.unbind(posts),
            "the id returned by the tagged view unbinds like bind_tagged's"
        );
        let mut value = 0;
        hook.trigger_tagged("posts", &mut value).await.unwrap();
        assert_eq!(value, 0);
    }

    /// PocketBase `Hook.Trigger(event, oneOff...)`: the extra handlers run once,
    /// after the registered ones, in argument order and are not registered.
    #[tokio::test]
    async fn trigger_oneoff_appends_handlers_without_registering_them() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<u32> = AsyncHook::new();
        let registered = Arc::clone(&order);
        hook.bind(move |_| {
            let registered = Arc::clone(&registered);
            Box::pin(async move {
                registered.lock().unwrap().push("registered");
                Ok(())
            })
        });

        let first = Arc::clone(&order);
        let second = Arc::clone(&order);
        let one_off = vec![
            Handler::new(move |_| {
                let first = Arc::clone(&first);
                Box::pin(async move {
                    first.lock().unwrap().push("one-off-1");
                    Ok(())
                })
            }),
            // A one-off's priority is ignored: Go appends plain funcs in call
            // order (`tools/hook/hook.go:160`).
            Handler::new(move |_| {
                let second = Arc::clone(&second);
                Box::pin(async move {
                    second.lock().unwrap().push("one-off-2");
                    Ok(())
                })
            })
            .with_priority(-1000),
        ];

        hook.trigger_oneoff(&mut 0, one_off).await.unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            vec!["registered", "one-off-1", "one-off-2"],
            "one-off handlers run after the registered ones in argument order"
        );
        assert_eq!(hook.len(), 1, "one-off handlers are not registered");

        hook.trigger(&mut 0).await.unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            vec!["registered", "one-off-1", "one-off-2", "registered"],
            "a later trigger must not run the one-off handlers again"
        );
    }

    /// A hook with no registered handlers still runs the one-off handlers.
    #[tokio::test]
    async fn trigger_oneoff_runs_on_an_empty_hook() {
        let hook: AsyncHook<u32> = AsyncHook::new();
        let one_off = vec![Handler::new(|event| {
            Box::pin(async move {
                *event += 1;
                Ok(())
            })
        })];

        let mut value = 0;
        hook.trigger_oneoff(&mut value, one_off).await.unwrap();
        assert_eq!(value, 1);
        assert!(hook.is_empty());
    }

    /// `hook!` without captures is the plain closure the engine always took.
    #[tokio::test]
    async fn hook_macro_runs_a_capture_free_body() {
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();
        hook.bind(crate::hook!(|event| {
            event.value += 1;
            Ok(())
        }));

        let mut event = ChainTestEvent::default();
        hook.trigger(&mut event).await.unwrap();
        assert_eq!(event.value, 1);
    }

    /// `hook!` with the bracket list clones captures before the body runs, so
    /// the handler stays a `Fn` (the shape `bind` requires).
    #[tokio::test]
    async fn hook_macro_clones_bracketed_captures() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();
        let log = Arc::clone(&order);
        hook.bind(crate::hook!(|event| [log] {
            log.lock().unwrap().push("before");
            event.next().await?;
            log.lock().unwrap().push("after");
            event.value += 1;
            Ok(())
        }));

        let mut event = ChainTestEvent::default();
        let default_log = Arc::clone(&order);
        hook.trigger_chain(&mut event, move |event| {
            let default_log = Arc::clone(&default_log);
            Box::pin(async move {
                event.value += 10;
                default_log.lock().unwrap().push("default");
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(*order.lock().unwrap(), vec!["before", "default", "after"]);
        assert_eq!(
            event.value, 11,
            "the handler's post-default mutation must survive"
        );
        assert!(event.next_called());
    }

    /// An `Err` from a `hook!` body stops the chain like any other handler.
    #[tokio::test]
    async fn hook_macro_error_stops_the_chain() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();
        let log = Arc::clone(&order);
        hook.bind(crate::hook!(|_event| [log] {
            log.lock().unwrap().push("first");
            Err(hook_error("boom"))
        }));
        let second = Arc::clone(&order);
        hook.bind(crate::hook!(|event| [second] {
            second.lock().unwrap().push("second");
            event.next().await
        }));

        let mut event = ChainTestEvent::default();
        let error = hook
            .trigger_chain(&mut event, |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap_err();

        assert!(matches!(error, Error::Hook(_)), "got {error:?}");
        assert_eq!(
            *order.lock().unwrap(),
            vec!["first"],
            "the second handler must not run after the error"
        );
    }

    /// A `hook!` body that returns without `next()` skips the remaining
    /// handlers and the chain's terminal default (PocketBase's `return nil`).
    #[tokio::test]
    async fn hook_macro_without_next_skips_the_rest_of_the_chain() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: AsyncHook<ChainTestEvent> = AsyncHook::new();
        let first = Arc::clone(&order);
        hook.bind(crate::hook!(|_| [first] {
            first.lock().unwrap().push("first");
            Ok(())
        }));
        let second = Arc::clone(&order);
        hook.bind(crate::hook!(|event| [second] {
            second.lock().unwrap().push("second");
            event.next().await
        }));

        let mut event = ChainTestEvent::default();
        let default_log = Arc::clone(&order);
        hook.trigger_chain(&mut event, move |event| {
            let default_log = Arc::clone(&default_log);
            Box::pin(async move {
                event.value += 1;
                default_log.lock().unwrap().push("default");
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(*order.lock().unwrap(), vec!["first"]);
        assert_eq!(event.value, 0, "the terminal default must not run");
    }
}
