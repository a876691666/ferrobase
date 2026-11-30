//! Process-wide in-memory key store with per-entry expiration.
//!
//! PocketBase exposes a generic `app.Store()` used by the auth handlers for
//! short-lived rate-limit keys (see `apis/record_auth_verification_request.go`
//! and `apis/record_auth_password_reset_request.go`, which arm a key and drop
//! it again from a `time.AfterFunc`). Ferrobase keeps the same observable
//! shape but lets the caller pass the lifetime to [`ExpiringStore::set`]
//! instead of scheduling a timer per key: deadlines are stored next to the
//! keys and expired entries are pruned opportunistically.
//!
//! The store is owned by [`crate::App`] and is safe to share across request
//! tasks. Keys are independent of the database, so they survive collection
//! reloads/settings saves but not a process restart, matching Go.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A thread-safe map of keys to expiration deadlines.
///
/// Entries expire lazily: [`ExpiringStore::has`] and [`ExpiringStore::ttl`]
/// treat a stale entry as absent (and remove it), while
/// [`ExpiringStore::set`] sweeps the whole map before inserting so it cannot
/// grow without bound when callers never read the keys back.
#[derive(Debug, Default)]
pub struct ExpiringStore {
    entries: Mutex<HashMap<String, Instant>>,
}

impl ExpiringStore {
    /// Creates an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts `key` expiring after `ttl`, overwriting any previous deadline.
    ///
    /// Already expired entries are pruned first, keeping the map proportional
    /// to the number of keys that are still live.
    pub fn set(&self, key: impl Into<String>, ttl: Duration) {
        let now = Instant::now();
        let mut entries = self.lock();
        entries.retain(|_, deadline| *deadline > now);
        entries.insert(key.into(), now.checked_add(ttl).unwrap_or(now));
    }

    /// Returns `true` when `key` exists and has not expired yet.
    ///
    /// An expired entry is removed as a side effect.
    pub fn has(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut entries = self.lock();
        match entries.get(key) {
            Some(deadline) if *deadline > now => true,
            Some(_) => {
                entries.remove(key);
                false
            }
            None => false,
        }
    }

    /// Removes `key`, returning whether it was present and unexpired.
    pub fn remove(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut entries = self.lock();
        match entries.remove(key) {
            Some(deadline) => deadline > now,
            None => false,
        }
    }

    /// Remaining lifetime of a live key, or `None` when absent/expired.
    ///
    /// An expired entry is removed as a side effect.
    pub fn ttl(&self, key: &str) -> Option<Duration> {
        let now = Instant::now();
        let mut entries = self.lock();
        match entries.get(key) {
            Some(deadline) if *deadline > now => Some(*deadline - now),
            Some(_) => {
                entries.remove(key);
                None
            }
            None => None,
        }
    }

    /// Number of live keys after pruning expired entries.
    #[must_use]
    pub fn len(&self) -> usize {
        let now = Instant::now();
        let mut entries = self.lock();
        entries.retain(|_, deadline| *deadline > now);
        entries.len()
    }

    /// Returns `true` when no live key remains.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops every key, live or not.
    pub fn clear(&self) {
        self.lock().clear();
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Instant>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_then_has_round_trip() {
        let store = ExpiringStore::new();
        assert!(store.is_empty());

        store.set("first", Duration::from_secs(60));
        assert!(store.has("first"));
        assert!(!store.has("second"));
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn expired_keys_are_treated_as_absent_and_removed() {
        let store = ExpiringStore::new();
        store.set("key", Duration::from_secs(60));

        // Move the deadline into the past instead of sleeping two minutes.
        store
            .lock()
            .insert("key".to_owned(), Instant::now() - Duration::from_millis(1));

        assert!(!store.has("key"));
        assert_eq!(store.ttl("key"), None);
        assert!(!store.remove("key"));
        assert!(store.is_empty());
    }

    #[test]
    fn set_prunes_expired_entries() {
        let store = ExpiringStore::new();
        store.set("stale", Duration::from_secs(60));
        store.lock().insert(
            "stale".to_owned(),
            Instant::now() - Duration::from_millis(1),
        );

        store.set("fresh", Duration::from_secs(60));

        assert_eq!(store.len(), 1);
        assert!(store.has("fresh"));
        assert!(!store.has("stale"));
    }

    #[test]
    fn ttl_reports_the_remaining_window() {
        let store = ExpiringStore::new();
        store.set("key", Duration::from_secs(120));

        let ttl = store.ttl("key").expect("live key");
        assert!(ttl <= Duration::from_secs(120));
        assert!(ttl > Duration::from_secs(110));
    }

    #[test]
    fn remove_reports_live_presence_and_clears_entries() {
        let store = ExpiringStore::new();
        store.set("key", Duration::from_secs(60));

        assert!(store.remove("key"));
        assert!(!store.remove("key"));
        assert!(!store.has("key"));

        store.set("another", Duration::from_secs(60));
        store.clear();
        assert!(store.is_empty());
    }

    #[test]
    fn overwriting_extends_the_window() {
        let store = ExpiringStore::new();
        store.set("key", Duration::from_secs(1));
        store.set("key", Duration::from_secs(120));

        let ttl = store.ttl("key").expect("live key");
        assert!(ttl > Duration::from_secs(110));
    }
}
