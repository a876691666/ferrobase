//! Typed, compile-time hooks.
//!
//! PocketBase chains handlers through a mutable event and `e.Next()`. Ferrobase
//! keeps the same ordering semantics (priority ascending, registration order
//! preserved) but makes the chain explicit: handlers run in order and the first
//! error stops the chain.

use std::sync::Arc;

use crate::error::{Error, Result};

/// Boxed hook handler body shared by [`Handler`] clones.
///
/// Named so the public field type stays readable and clippy does not flag the
/// nested generic.
pub type HandlerFn<E> = Arc<dyn Fn(&mut E) -> Result<()> + Send + Sync>;

/// A single hook handler.
pub struct Handler<E> {
    /// Optional collection/topic tag. `None` means "always".
    pub tag: Option<String>,
    /// Lower priorities run first.
    pub priority: i32,
    /// The handler body.
    pub func: HandlerFn<E>,
}

#[allow(clippy::derivable_impls)]
impl<E> Clone for Handler<E> {
    fn clone(&self) -> Self {
        Self {
            tag: self.tag.clone(),
            priority: self.priority,
            func: Arc::clone(&self.func),
        }
    }
}

/// An ordered list of handlers for one event type.
pub struct Hook<E> {
    handlers: Vec<Handler<E>>,
}

impl<E> Default for Hook<E> {
    fn default() -> Self {
        Self {
            handlers: Vec::new(),
        }
    }
}

impl<E> Hook<E> {
    /// Creates an empty hook.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a handler that runs for every trigger.
    pub fn bind<F>(&mut self, func: F)
    where
        F: Fn(&mut E) -> Result<()> + Send + Sync + 'static,
    {
        self.handlers.push(Handler {
            tag: None,
            priority: 0,
            func: Arc::new(func),
        });
    }

    /// Registers a handler for a specific collection/topic tag.
    pub fn bind_tagged<F>(&mut self, tag: impl Into<String>, priority: i32, func: F)
    where
        F: Fn(&mut E) -> Result<()> + Send + Sync + 'static,
    {
        self.handlers.push(Handler {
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
    pub fn trigger(&self, event: &mut E) -> Result<()> {
        let mut handlers: Vec<&Handler<E>> = self.handlers.iter().collect();
        handlers.sort_by_key(|handler| handler.priority);
        for handler in handlers {
            (handler.func)(event)?;
        }
        Ok(())
    }

    /// Triggers only handlers bound to `tag` (plus untagged handlers).
    pub fn trigger_tagged(&self, tag: &str, event: &mut E) -> Result<()> {
        let mut handlers: Vec<&Handler<E>> = self
            .handlers
            .iter()
            .filter(|handler| handler.tag.as_deref().is_none_or(|value| value == tag))
            .collect();
        handlers.sort_by_key(|handler| handler.priority);
        for handler in handlers {
            (handler.func)(event)?;
        }
        Ok(())
    }
}

/// Convenience helper for hook bodies that fail with a message.
pub fn hook_error(message: impl Into<String>) -> Error {
    Error::Hook(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn runs_in_priority_then_registration_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hook: Hook<u32> = Hook::new();

        let first = Arc::clone(&order);
        hook.bind_tagged("posts", 10, move |_| {
            first.lock().unwrap().push("late");
            Ok(())
        });
        let second = Arc::clone(&order);
        hook.bind_tagged("posts", -5, move |_| {
            second.lock().unwrap().push("early");
            Ok(())
        });
        let third = Arc::clone(&order);
        hook.bind(move |_| {
            third.lock().unwrap().push("default");
            Ok(())
        });

        hook.trigger_tagged("posts", &mut 1).unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["early", "default", "late"]);
    }

    #[test]
    fn tag_filter_skips_other_collections() {
        let mut hook: Hook<u32> = Hook::new();
        hook.bind_tagged("posts", 0, |event| {
            *event += 10;
            Ok(())
        });
        hook.bind_tagged("users", 0, |event| {
            *event += 100;
            Ok(())
        });

        let mut value = 0;
        hook.trigger_tagged("posts", &mut value).unwrap();
        assert_eq!(value, 10);
    }

    #[test]
    fn first_error_stops_the_chain() {
        let mut hook: Hook<u32> = Hook::new();
        hook.bind(|_| Err(hook_error("boom")));
        hook.bind(|event| {
            *event += 1;
            Ok(())
        });

        let mut value = 0;
        assert!(hook.trigger(&mut value).is_err());
        assert_eq!(value, 0);
    }
}
