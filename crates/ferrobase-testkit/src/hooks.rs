//! Hook recording helpers.
//!
//! The core hook engine ([`ferrobase_core::Hook`]) is typed and ordered:
//! handlers run by ascending priority and preserve registration order for equal
//! priorities. [`RecordingHooks`] binds lightweight handlers that append their
//! event name to an [`EventLog`], making that ordering observable in tests.
//!
//! # Record/model hooks (integration point)
//!
//! [`ferrobase_core::AppHooks`] currently exposes only `on_bootstrap` and
//! `on_terminate`. The record/model event surface tracked in
//! `docs/tickets/dbx-runtime-alignment/T08-wire-or-remove-declared-record-hooks.md`
//! is not merged yet. When it is, bind the new hooks in
//! [`RecordingHooks::bind_record_hooks`] and use the same append-only log; the
//! expected names are documented on that method. Until then tests that need a
//! record-ordering checkpoint can call [`RecordingHooks::record`] manually from
//! a route/plugin shim, without changing this type's storage model.

use std::sync::{Arc, Mutex};

use ferrobase_core::AppHooks;

/// Append-only, thread-safe event recorder used by [`RecordingHooks`].
///
/// Clones share the same buffer, so the log can be read after the app (or a
/// server) consumed its own clone. Lock poisoning is recovered from instead of
/// panicking: a failed assertion should still show the events recorded so far.
#[derive(Clone, Debug, Default)]
pub struct EventLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl EventLog {
    /// Creates an empty log.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one event name.
    pub fn push(&self, event: impl Into<String>) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event.into());
    }

    /// All recorded events in insertion order.
    #[must_use]
    pub fn snapshot(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Number of recorded events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Whether nothing has been recorded yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes every recorded event (useful between request phases).
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// Whether `event` was recorded at least once.
    #[must_use]
    pub fn contains(&self, event: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|recorded| recorded == event)
    }

    /// Asserts that `event` was recorded at least once.
    pub fn assert_contains(&self, event: &str) {
        assert!(
            self.contains(event),
            "expected hook event {event:?} in {:?}",
            self.snapshot()
        );
    }

    /// Asserts the exact recorded sequence (no extra/missing/reordered events).
    ///
    /// Use [`EventLog::assert_contains`] when other hooks may also record.
    pub fn assert_order(&self, expected: &[&str]) {
        let actual = self.snapshot();
        assert_eq!(
            actual,
            expected
                .iter()
                .map(|event| (*event).to_owned())
                .collect::<Vec<_>>(),
            "unexpected hook order"
        );
    }
}

/// Binds recording handlers to app hooks.
///
/// # Example
///
/// ```
/// use ferrobase_testkit::RecordingHooks;
///
/// let recorder = RecordingHooks::new();
/// let events = recorder.log().clone();
/// // `TestApp::builder` binds this automatically; direct use:
/// // recorder.bind_lifecycle(app.hooks_mut());
/// assert!(events.is_empty());
/// ```
#[derive(Clone, Debug, Default)]
pub struct RecordingHooks {
    log: EventLog,
}

impl RecordingHooks {
    /// Creates a recorder with an empty log.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps an existing log (for example one owned by [`crate::TestApp`]).
    #[must_use]
    pub fn from_log(log: EventLog) -> Self {
        Self { log }
    }

    /// The shared append-only log.
    #[must_use]
    pub fn log(&self) -> &EventLog {
        &self.log
    }

    /// Records `event` directly. Intended for the record-hook shim described in
    /// the module docs.
    pub fn record(&self, event: impl Into<String>) {
        self.log.push(event);
    }

    /// Binds an arbitrary named handler to any typed core hook.
    ///
    /// This is the generic building block used by [`RecordingHooks::bind_lifecycle`]
    /// and is the intended way to record future record/model hooks without
    /// changing the storage model:
    ///
    /// ```
    /// use ferrobase_core::Hook;
    /// use ferrobase_testkit::RecordingHooks;
    ///
    /// let recorder = RecordingHooks::new();
    /// let mut hook: Hook<u32> = Hook::new();
    /// recorder.bind_named(&mut hook, "on_custom_event");
    /// hook.trigger(&mut 1).unwrap();
    /// recorder.log().assert_order(&["on_custom_event"]);
    /// ```
    pub fn bind_named<E>(
        &self,
        hook: &mut ferrobase_core::Hook<E>,
        name: impl Into<String> + Send + 'static,
    ) {
        let log = self.log.clone();
        let name = name.into();
        hook.bind(move |_| {
            log.push(name.clone());
            Ok(())
        });
    }

    /// Binds `on_bootstrap` and `on_terminate` to this recorder.
    ///
    /// Must run before [`ferrobase_core::App::bootstrap`]; bindings added after
    /// bootstrap only observe a later [`ferrobase_core::App::shutdown`].
    pub fn bind_lifecycle(&self, hooks: &mut AppHooks) {
        self.bind_named(&mut hooks.on_bootstrap, "on_bootstrap");
        self.bind_named(&mut hooks.on_terminate, "on_terminate");
    }

    /// Integration point for record/model hooks.
    ///
    /// TODO(core-hooks): `AppHooks` has no record field yet. When the T08 work
    /// lands, bind handlers here with [`RecordingHooks::bind_named`] and append
    /// names such as:
    ///
    /// * `on_record_create:before:<collection>`
    /// * `on_record_create:after:<collection>`
    /// * `on_record_update:before:<collection>`
    /// * `on_record_update:after:<collection>`
    /// * `on_record_delete:before:<collection>`
    /// * `on_record_delete:after:<collection>`
    ///
    /// Keeping the storage as `Mutex<Vec<String>>` means the future binding
    /// only adds closures; assertions do not change.
    pub fn bind_record_hooks(&self, _hooks: &mut AppHooks) {
        // Intentionally empty until the typed record hooks are merged.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_is_append_only_and_shared() {
        let recorder = RecordingHooks::new();
        let clone = recorder.log().clone();
        recorder.record("first");
        clone.push("second");
        clone.assert_order(&["first", "second"]);
        clone.assert_contains("first");
    }
}
