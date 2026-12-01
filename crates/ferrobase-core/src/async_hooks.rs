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

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::error::Result;

/// A boxed hook future borrowing the event for `'a`.
pub type BoxHookFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Boxed async handler body shared by [`AsyncHandler`] clones.
///
/// The higher-ranked `for<'a>` bound ties the returned future's borrow to the
/// event reference passed to the handler, so the handler cannot outlive the
/// event it mutates.
pub type AsyncHandlerFn<E> = Arc<dyn for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync>;

/// A single async hook handler.
pub struct AsyncHandler<E> {
    /// Optional collection/topic tag. `None` means "always".
    pub tag: Option<String>,
    /// Lower priorities run first.
    pub priority: i32,
    /// The handler body.
    pub func: AsyncHandlerFn<E>,
}

impl<E> Clone for AsyncHandler<E> {
    fn clone(&self) -> Self {
        Self {
            tag: self.tag.clone(),
            priority: self.priority,
            func: Arc::clone(&self.func),
        }
    }
}

/// An ordered list of async handlers for one event type.
pub struct AsyncHook<E> {
    handlers: Vec<AsyncHandler<E>>,
}

impl<E> Default for AsyncHook<E> {
    fn default() -> Self {
        Self {
            handlers: Vec::new(),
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
    pub fn bind<F>(&mut self, func: F)
    where
        F: for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        self.handlers.push(AsyncHandler {
            tag: None,
            priority: 0,
            func: Arc::new(func),
        });
    }

    /// Registers a handler for a specific collection/topic tag.
    pub fn bind_tagged<F>(&mut self, tag: impl Into<String>, priority: i32, func: F)
    where
        F: for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        self.handlers.push(AsyncHandler {
            tag: Some(tag.into()),
            priority,
            func: Arc::new(func),
        });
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
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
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
}
