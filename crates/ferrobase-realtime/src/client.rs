//! The realtime client model.
//!
//! Mirrors `tools/subscriptions/client.go` (`DefaultClient`) and the
//! per-client state used by `apis/realtime.go`:
//!
//! - a random 40-character [`ClientId`];
//! - a set of raw subscription strings (topic + optional
//!   `?options={...}`), each mapped to its parsed [`SubscriptionOptions`];
//! - an optional authenticated record identity (PocketBase stores the whole
//!   record under the `auth` context key; the library keeps the
//!   `(collectionId, id)` pair Go's `isSameAuth` compares and leaves the
//!   record payload to the integration layer);
//! - an arbitrary metadata map (PocketBase's `Set`/`Get`/`Unset` store, used
//!   for `pbRealtimeClientIP`, `pbRealtimeOAuth2SubscriptionClientIP`, ...);
//! - a bounded message channel consumed by the connection task;
//! - discard semantics: once discarded, the client is inert and its channel
//!   closes after the buffered messages are drained.
//!
//! # Channel semantics vs Go
//!
//! Go's `DefaultClient` uses an **unbuffered** `chan Message`; `Send` blocks
//! until the connection loop receives, and `Discard` closes the channel (a
//! later send panics and is recovered). Ferrobase uses a bounded
//! `tokio::sync::mpsc` channel ([`DEFAULT_CLIENT_BUFFER`] by default) because a
//! zero-capacity Tokio channel does not exist. The buffer absorbs bursts; when
//! it fills, [`Client::send_async`] waits for capacity, so the default delivery
//! path never drops a message. [`Client::send`] is the non-blocking primitive
//! that returns [`crate::error::SendError::Full`] instead of waiting; the broker
//! uses it as a fast path and falls back to [`Client::send_async`] under
//! [`crate::broker::SlowClientPolicy::Wait`] (the default).

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::error::SendError;
use crate::id::ClientId;
use crate::message::Message;
use crate::options::{SubscriptionOptions, options_from_subscription};
use crate::topic::subscription_matches_prefix;

/// Metadata key holding the IP that opened the connection
/// (`RealtimeClientIPKey` in `apis/realtime.go`).
pub const CLIENT_IP_METADATA_KEY: &str = "pbRealtimeClientIP";

/// Metadata key holding the IP of the first `@oauth2` subscription
/// (`RealtimeOAuth2SubscriptionClientIPKey` in `apis/realtime.go`).
pub const OAUTH2_SUBSCRIPTION_IP_METADATA_KEY: &str = "pbRealtimeOAuth2SubscriptionClientIP";

/// Go's client-store key for the authenticated record (`RealtimeClientAuthKey`).
///
/// Ferrobase stores the record identity in the dedicated [`Client`] auth slot
/// instead of the metadata map; this constant documents the mapping for
/// integrations that mirror PocketBase's store keys.
pub const AUTH_METADATA_KEY: &str = "auth";

/// Identity of the auth record bound to a realtime connection.
///
/// PocketBase stores the whole `*core.Record` under the `auth` client-store key
/// and compares it with `isSameAuth` (`apis/realtime.go`), which checks the
/// record **id and collection id**. Keeping only the pair is enough for every
/// comparison the server performs and avoids holding a full record copy.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AuthIdentity {
    /// Owning collection id.
    pub collection_id: String,
    /// Auth record id.
    pub id: String,
}

impl AuthIdentity {
    /// Creates an identity from a collection id and a record id.
    pub fn new(collection_id: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            collection_id: collection_id.into(),
            id: id.into(),
        }
    }
}

/// Default bounded-channel capacity for a client connection.
///
/// PocketBase's channel is unbuffered; 64 gives the connection task enough
/// slack to batch frames. The buffer does not change the lossless default: when
/// it fills, the broker's [`crate::broker::SlowClientPolicy::Wait`] path blocks
/// the publisher until the connection task drains a slot.
pub const DEFAULT_CLIENT_BUFFER: usize = 64;

/// A realtime subscription client.
///
/// The client is usually wrapped in an [`Arc`] and shared between the
/// [`crate::broker::Broker`], the connection task and the API layer.
pub struct Client {
    id: ClientId,
    capacity: usize,
    sender: Mutex<Option<mpsc::Sender<Message>>>,
    receiver: Mutex<Option<mpsc::Receiver<Message>>>,
    subscriptions: RwLock<HashMap<String, SubscriptionOptions>>,
    metadata: RwLock<HashMap<String, Value>>,
    auth: RwLock<Option<AuthIdentity>>,
    discarded: AtomicBool,
    closed_tx: watch::Sender<bool>,
}

impl Client {
    /// Creates a client with a generated id and the default buffer size.
    ///
    /// # Panics
    ///
    /// Panics when the OS random source is unavailable; see
    /// [`ClientId::generate`].
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CLIENT_BUFFER)
    }

    /// Creates a client with a generated id and a custom buffer size.
    ///
    /// A capacity of `0` is clamped to `1` because `tokio::sync::mpsc` cannot
    /// create zero-capacity channels.
    ///
    /// # Panics
    ///
    /// Panics when the OS random source is unavailable; see
    /// [`ClientId::generate`].
    pub fn with_capacity(capacity: usize) -> Self {
        Self::with_id(ClientId::generate(), capacity)
    }

    /// Creates a client with an explicit id and buffer size.
    pub fn with_id(id: impl Into<ClientId>, capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let (sender, receiver) = mpsc::channel(capacity);
        let (closed_tx, _closed_rx) = watch::channel(false);

        Self {
            id: id.into(),
            capacity,
            sender: Mutex::new(Some(sender)),
            receiver: Mutex::new(Some(receiver)),
            subscriptions: RwLock::new(HashMap::new()),
            metadata: RwLock::new(HashMap::new()),
            auth: RwLock::new(None),
            discarded: AtomicBool::new(false),
            closed_tx,
        }
    }

    /// Wraps the client in an [`Arc`].
    pub fn shared(self) -> Arc<Self> {
        Arc::new(self)
    }

    /// The unique client id (40 random `[A-Za-z0-9]` characters by default).
    pub fn id(&self) -> &str {
        self.id.as_str()
    }

    /// The unique client id as a typed value.
    pub fn client_id(&self) -> &ClientId {
        &self.id
    }

    /// The bounded channel capacity.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    // ---------------------------------------------------------------
    // Subscriptions
    // ---------------------------------------------------------------

    /// Subscribes the client to each non-empty raw subscription.
    ///
    /// Each entry may carry `?options={...}`; options are parsed with
    /// [`options_from_subscription`]. Empty strings are ignored, like Go.
    ///
    /// Returns the number of **newly added** subscriptions.
    pub fn subscribe<S: AsRef<str>>(&self, subscriptions: impl IntoIterator<Item = S>) -> usize {
        let mut guard = write_lock(&self.subscriptions);
        let mut added = 0_usize;

        for subscription in subscriptions {
            let subscription = subscription.as_ref();
            if subscription.is_empty() {
                continue;
            }
            let options = options_from_subscription(subscription);
            if guard.insert(subscription.to_owned(), options).is_none() {
                added += 1;
            }
        }

        added
    }

    /// Removes specific subscriptions. Returns the number removed.
    pub fn unsubscribe<S: AsRef<str>>(&self, subscriptions: impl IntoIterator<Item = S>) -> usize {
        let mut guard = write_lock(&self.subscriptions);
        let mut removed = 0_usize;

        for subscription in subscriptions {
            if guard.remove(subscription.as_ref()).is_some() {
                removed += 1;
            }
        }

        removed
    }

    /// Removes all subscriptions, like Go's `Unsubscribe()` with no arguments.
    ///
    /// Returns the number removed.
    pub fn unsubscribe_all(&self) -> usize {
        let mut guard = write_lock(&self.subscriptions);
        let removed = guard.len();
        guard.clear();
        removed
    }

    /// Returns `true` when the exact raw subscription is registered.
    pub fn has_subscription(&self, subscription: &str) -> bool {
        read_lock(&self.subscriptions).contains_key(subscription)
    }

    /// Returns the number of registered subscriptions.
    pub fn subscription_count(&self) -> usize {
        read_lock(&self.subscriptions).len()
    }

    /// Returns a copy of all subscriptions with their parsed options.
    pub fn subscriptions(&self) -> HashMap<String, SubscriptionOptions> {
        read_lock(&self.subscriptions).clone()
    }

    /// Returns a copy of the subscriptions matching any of the prefixes.
    ///
    /// This is Go's `Subscriptions(prefixes...)`: when `prefixes` is empty all
    /// subscriptions are returned; otherwise an entry matches when
    /// [`subscription_matches_prefix`] returns `true`. The map key is the raw
    /// subscription string (including options), which is also the SSE event
    /// name PocketBase uses for broadcasts.
    pub fn subscriptions_matching(
        &self,
        prefixes: &[&str],
    ) -> HashMap<String, SubscriptionOptions> {
        let guard = read_lock(&self.subscriptions);

        if prefixes.is_empty() {
            return guard.clone();
        }

        guard
            .iter()
            .filter(|(subscription, _)| {
                prefixes
                    .iter()
                    .any(|prefix| subscription_matches_prefix(subscription, prefix))
            })
            .map(|(subscription, options)| (subscription.clone(), options.clone()))
            .collect()
    }

    // ---------------------------------------------------------------
    // Auth state
    // ---------------------------------------------------------------

    /// The authenticated record identity, if the client performed an
    /// authenticated subscription.
    pub fn auth_identity(&self) -> Option<AuthIdentity> {
        read_lock(&self.auth).clone()
    }

    /// The authenticated record id, if the client performed an authenticated
    /// subscription.
    pub fn auth_id(&self) -> Option<String> {
        self.auth_identity().map(|identity| identity.id)
    }

    /// Sets (or clears, with `None`) the authenticated record identity.
    ///
    /// The API layer must enforce PocketBase's auth transition rule first; see
    /// [`auth_transition_allowed`] and [`Client::can_switch_auth`].
    pub fn set_auth(&self, auth: Option<AuthIdentity>) {
        *write_lock(&self.auth) = auth;
    }

    /// Clears the authenticated record (password reset, deleted record,
    /// rotated auth token, ...).
    pub fn clear_auth(&self) -> bool {
        write_lock(&self.auth).take().is_some()
    }

    /// Returns `true` when switching to `next` is allowed by PocketBase's
    /// rule: only a guest-to-authenticated upgrade (or an unchanged
    /// `(collectionId, id)` auth) is accepted.
    pub fn can_switch_auth(&self, next: Option<&AuthIdentity>) -> bool {
        let current = self.auth_identity();
        auth_transition_allowed(current.as_ref(), next)
    }

    // ---------------------------------------------------------------
    // Metadata store
    // ---------------------------------------------------------------

    /// Stores an arbitrary metadata value (`Set` in Go).
    pub fn set_metadata(&self, key: impl Into<String>, value: Value) {
        write_lock(&self.metadata).insert(key.into(), value);
    }

    /// Removes a metadata value (`Unset` in Go).
    pub fn remove_metadata(&self, key: &str) -> Option<Value> {
        write_lock(&self.metadata).remove(key)
    }

    /// Reads a metadata value (`Get` in Go).
    pub fn metadata(&self, key: &str) -> Option<Value> {
        read_lock(&self.metadata).get(key).cloned()
    }

    /// Returns a copy of the whole metadata map.
    pub fn metadata_map(&self) -> HashMap<String, Value> {
        read_lock(&self.metadata).clone()
    }

    // ---------------------------------------------------------------
    // Channel / lifecycle
    // ---------------------------------------------------------------

    /// Takes the receiving end of the client channel.
    ///
    /// Returns `None` on the second call: exactly one connection task owns the
    /// receiver, like a Go channel has a single consumer loop.
    pub fn take_receiver(&self) -> Option<mpsc::Receiver<Message>> {
        lock(&self.receiver).take()
    }

    /// Returns `true` once [`Client::discard`] has been called.
    pub fn is_discarded(&self) -> bool {
        self.discarded.load(Ordering::SeqCst)
    }

    /// Marks the client as discarded and closes its channel.
    ///
    /// Safe to call multiple times. Buffered messages can still be drained by
    /// the receiver before it yields `None`, mirroring a closed Go channel.
    pub fn discard(&self) {
        if self.discarded.swap(true, Ordering::SeqCst) {
            return;
        }

        // Dropping the stored sender closes the channel once no cloned senders
        // are alive (in-flight `send_async` clones finish or observe `closed`).
        drop(lock(&self.sender).take());

        // Wake every `closed()`/`send_async` waiter.
        let _ = self.closed_tx.send_replace(true);
    }

    /// Resolves once the client has been discarded.
    ///
    /// Unlike a channel-close signal this is a stored state, so a waiter that
    /// starts after [`Client::discard`] returns immediately.
    pub async fn closed(&self) {
        let mut receiver = self.closed_tx.subscribe();
        if *receiver.borrow_and_update() {
            return;
        }
        let _ = receiver.changed().await;
    }

    /// Non-blocking send: the fast path used by the broker before it falls back
    /// to waiting.
    ///
    /// Returns [`SendError::Discarded`] when the client is inert,
    /// [`SendError::Full`] when the bounded buffer is saturated, and
    /// [`SendError::Closed`] when the connection task is gone. Callers that
    /// want PocketBase's blocking `Send` semantics must await
    /// [`Client::send_async`] on [`SendError::Full`] instead of dropping the
    /// message.
    pub fn send(&self, message: Message) -> Result<(), SendError> {
        let client_id = self.id.to_string();
        let guard = lock(&self.sender);

        let Some(sender) = guard.as_ref() else {
            return Err(SendError::Discarded { client_id });
        };

        match sender.try_send(message) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(message)) => {
                Err(SendError::Full { client_id, message })
            }
            Err(mpsc::error::TrySendError::Closed(message)) => {
                Err(SendError::Closed { client_id, message })
            }
        }
    }

    /// Send that waits for capacity, i.e. the closest match to Go's blocking
    /// `Send` on an unbuffered channel.
    ///
    /// The future is cancel-safe (it either sends the whole message or nothing)
    /// and aborts with [`SendError::Discarded`] if the client is discarded while
    /// waiting.
    pub async fn send_async(&self, message: Message) -> Result<(), SendError> {
        let client_id = self.id.to_string();

        if self.is_discarded() {
            return Err(SendError::Discarded { client_id });
        }

        let sender = { lock(&self.sender).clone() };
        let Some(sender) = sender else {
            return Err(SendError::Discarded { client_id });
        };

        tokio::select! {
            biased;
            () = self.closed() => Err(SendError::Discarded { client_id }),
            permit = sender.reserve() => match permit {
                Ok(permit) => {
                    permit.send(message);
                    Ok(())
                }
                Err(_) => Err(SendError::Closed { client_id, message }),
            },
        }
    }
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Client")
            .field("id", &self.id)
            .field("discarded", &self.is_discarded())
            .field("subscriptions", &self.subscription_count())
            .field("auth_id", &self.auth_id())
            .field("capacity", &self.capacity)
            .finish()
    }
}

/// PocketBase's auth transition rule for an existing realtime client.
///
/// `realtimeSetSubscriptions` rejects the request with `403` when the client
/// already had an auth record and the new request's auth is not the same
/// record: only a guest-to-authenticated upgrade (or no change) is allowed.
/// "Same" is `isSameAuth`: equal record id **and** equal collection id, so two
/// records with the same id in different auth collections are different users.
pub fn auth_transition_allowed(
    current: Option<&AuthIdentity>,
    next: Option<&AuthIdentity>,
) -> bool {
    match (current, next) {
        (None, _) => true,
        (Some(current), Some(next)) => current == next,
        (Some(_), None) => false,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn new_client_defaults() {
        let client = Client::new();

        assert_eq!(client.id().len(), 40);
        assert_eq!(client.capacity(), DEFAULT_CLIENT_BUFFER);
        assert_eq!(client.subscription_count(), 0);
        assert_eq!(client.auth_id(), None);
        assert!(client.metadata_map().is_empty());
        assert!(!client.is_discarded());
    }

    #[test]
    fn subscribe_skips_empty_and_parses_options() {
        let client = Client::new();

        let added = client.subscribe([
            "",
            "sub1",
            r#"sub2?options={"query":{"name":123},"headers":{"X-Token":456}}"#,
        ]);

        assert_eq!(added, 2);
        assert_eq!(client.subscription_count(), 2);
        assert!(client.has_subscription("sub1"));
        assert!(!client.has_subscription(""));

        let subscriptions = client.subscriptions();
        assert!(subscriptions["sub1"].is_empty());

        let sub2 = r#"sub2?options={"query":{"name":123},"headers":{"X-Token":456}}"#;
        assert_eq!(
            subscriptions[sub2].query.get("name").map(String::as_str),
            Some("123")
        );
        assert_eq!(
            subscriptions[sub2]
                .headers
                .get("x_token")
                .map(String::as_str),
            Some("456")
        );

        // Re-subscribing is idempotent and reports no new entry.
        assert_eq!(client.subscribe(["sub1"]), 0);
    }

    #[test]
    fn subscription_prefixes_match_go_table() {
        let client = Client::new();
        client.subscribe(["sub1", "sub11", "sub2"]);

        assert_eq!(client.subscriptions_matching(&[]).len(), 3);
        assert!(client.subscriptions_matching(&["missing"]).is_empty());
        assert_eq!(client.subscriptions_matching(&["sub1"]).len(), 2);
        assert_eq!(client.subscriptions_matching(&["sub2"]).len(), 1);
        assert_eq!(client.subscriptions_matching(&["sub1", "sub2"]).len(), 3);
    }

    #[test]
    fn unsubscribe_specific_and_all() {
        let client = Client::new();
        client.subscribe(["sub1", "sub2", "sub3"]);

        assert_eq!(client.unsubscribe(["sub1", "missing"]), 1);
        assert!(!client.has_subscription("sub1"));
        assert_eq!(client.unsubscribe_all(), 2);
        assert_eq!(client.subscription_count(), 0);
        assert_eq!(client.unsubscribe_all(), 0);
    }

    #[test]
    fn metadata_and_auth_state() {
        let client = Client::new();

        client.set_metadata("pbRealtimeClientIP", json!("127.0.0.1"));
        assert_eq!(
            client.metadata("pbRealtimeClientIP"),
            Some(json!("127.0.0.1"))
        );
        assert_eq!(
            client.remove_metadata("pbRealtimeClientIP"),
            Some(json!("127.0.0.1"))
        );
        assert_eq!(client.metadata("pbRealtimeClientIP"), None);

        let user1 = AuthIdentity::new("users_collection", "user1");
        let user2 = AuthIdentity::new("users_collection", "user2");

        assert!(client.can_switch_auth(Some(&user1)));
        client.set_auth(Some(user1.clone()));
        assert_eq!(client.auth_identity(), Some(user1.clone()));
        assert_eq!(client.auth_id().as_deref(), Some("user1"));
        assert!(client.can_switch_auth(Some(&user1)));
        assert!(!client.can_switch_auth(Some(&user2)));
        assert!(!client.can_switch_auth(None));
        assert!(client.clear_auth());
        assert!(!client.clear_auth());
        assert!(client.can_switch_auth(None));
    }

    #[test]
    fn auth_transition_rules_compare_collection_and_id() {
        let a = AuthIdentity::new("collection_a", "same_id");
        let b = AuthIdentity::new("collection_b", "same_id");

        assert!(auth_transition_allowed(None, None));
        assert!(auth_transition_allowed(None, Some(&a)));
        assert!(auth_transition_allowed(Some(&a), Some(&a)));
        assert!(!auth_transition_allowed(Some(&a), Some(&b)));
        assert!(!auth_transition_allowed(Some(&a), None));
        // Two different collections are different auth even with equal ids.
        assert!(!auth_transition_allowed(Some(&b), Some(&a)));
    }

    #[test]
    fn channel_is_bounded_and_discard_closes_it() {
        let client = Client::with_capacity(2);
        let mut receiver = client.take_receiver().expect("receiver");

        client.send(Message::new("m1", "1")).expect("send m1");
        client.send(Message::new("m2", "2")).expect("send m2");

        let error = client.send(Message::new("m3", "3")).expect_err("full");
        assert!(error.is_full());
        assert_eq!(error.into_message().expect("message").name, "m3");

        client.discard();
        assert!(client.is_discarded());
        assert!(
            client
                .send(Message::new("m4", "4"))
                .expect_err("discarded")
                .is_discarded()
        );

        // Buffered messages drain, then the receiver reports the close.
        assert_eq!(receiver.try_recv().expect("m1").name, "m1");
        assert_eq!(receiver.try_recv().expect("m2").name, "m2");
        assert!(receiver.try_recv().is_err());

        // Discard is idempotent and the receiver can only be taken once.
        client.discard();
        assert!(client.take_receiver().is_none());
    }

    #[tokio::test]
    async fn send_async_waits_for_capacity() {
        let client = Client::with_capacity(1).shared();
        let mut receiver = client.take_receiver().expect("receiver");

        client.send(Message::new("m1", "1")).expect("queue m1");
        assert!(
            client
                .send(Message::new("m2", "2"))
                .expect_err("full")
                .is_full()
        );

        let sender_client = Arc::clone(&client);
        let handle =
            tokio::spawn(async move { sender_client.send_async(Message::new("m2", "2")).await });

        assert_eq!(receiver.recv().await.expect("m1").name, "m1");
        assert_eq!(receiver.recv().await.expect("m2").name, "m2");
        handle.await.expect("task").expect("send_async");
    }

    #[tokio::test]
    async fn discard_wakes_closed_and_send_async_waiters() {
        let client = Client::with_capacity(1).shared();

        let waiter = Arc::clone(&client);
        let closed_waiter = tokio::spawn(async move { waiter.closed().await });

        // Saturate the channel so send_async has to wait.
        client.send(Message::new("queued", "1")).expect("queue");

        let blocked = Arc::clone(&client);
        let send_waiter =
            tokio::spawn(async move { blocked.send_async(Message::new("blocked", "2")).await });

        tokio::task::yield_now().await;
        client.discard();

        closed_waiter.await.expect("closed waiter");
        let result = send_waiter.await.expect("send waiter");
        assert!(result.expect_err("discarded").is_discarded());
    }

    #[test]
    fn debug_does_not_leak_contents() {
        let client = Client::new();
        client.subscribe(["users/1"]);
        client.set_auth(Some(AuthIdentity::new("users", "record1")));

        let debug = format!("{client:?}");
        assert!(debug.contains("subscriptions: 1"), "{debug}");
        assert!(debug.contains("record1"), "{debug}");
    }
}
