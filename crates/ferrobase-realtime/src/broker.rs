//! The realtime broker: client registry, topic fan-out and slow-client policy.
//!
//! Mirrors `tools/subscriptions/broker.go` (`Register`, `Unregister`,
//! `ClientById`, `Clients`, `ChunkedClients`, `TotalClients`) plus the fan-out
//! that `apis/realtime.go` performs on top of it (`realtimeBroadcastRecord`).
//!
//! # Fan-out semantics
//!
//! PocketBase broadcasts by iterating a fixed list of **prefixes** (collection
//! id/name × record / wildcard / deprecated collection form) and sending one
//! message per subscription that matches the prefix. The SSE event name is the
//! client's **raw subscription string** (including `?options=...`), not the
//! topic, and the same client receives one message per matching subscription
//! (for example both `users/1` and `users/*`).
//!
//! Access rules, `filter`/`expand`/`fields` option handling and record
//! enrichment are API-layer concerns and are intentionally not part of this
//! crate. The API layer decides *whether* a client may receive a record, then
//! calls [`Broker::broadcast`] with the matching prefix.
//!
//! # Slow clients
//!
//! Go uses an unbuffered channel: a stalled client blocks the per-message
//! goroutine spawned by `routine.FireAndForget`, so no message is lost but
//! memory can grow unboundedly. Ferrobase bounds the per-client buffer and makes
//! the policy explicit via [`SlowClientPolicy`]:
//!
//! - [`SlowClientPolicy::Drop`] (default): drop the message for that client,
//!   keep the connection alive, and count it as dropped;
//! - [`SlowClientPolicy::Disconnect`]: unregister and discard the slow client
//!   (the connection task observes the closed channel and ends);
//! - [`SlowClientPolicy::Wait`]: await capacity per client, which is lossless
//!   but blocks the broadcast (documented deviation from Go's fire-and-forget).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use bytes::Bytes;

use crate::client::{AuthIdentity, Client};
use crate::error::{BrokerError, SendError};
use crate::message::Message;
use crate::topic::Topic;

/// What to do when a client's bounded channel is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SlowClientPolicy {
    /// Drop the message for that client and keep it connected.
    #[default]
    Drop,
    /// Unregister and discard the slow client.
    Disconnect,
    /// Wait for capacity (lossless, but blocks the broadcaster).
    Wait,
}

impl SlowClientPolicy {
    /// Stable lowercase name, useful for logs and tests.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Drop => "drop",
            Self::Disconnect => "disconnect",
            Self::Wait => "wait",
        }
    }
}

/// Outcome of one [`Broker::broadcast`] call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BroadcastReport {
    /// Clients that had at least one matching subscription.
    pub matched_clients: usize,
    /// Messages successfully enqueued.
    pub delivered: usize,
    /// Messages dropped because the client buffer was full
    /// ([`SlowClientPolicy::Drop`] or a lost [`SlowClientPolicy::Disconnect`]
    /// race).
    pub dropped: usize,
    /// Clients unregistered because they were too slow
    /// ([`SlowClientPolicy::Disconnect`]).
    pub disconnected: usize,
    /// Messages that could not be enqueued because the client was discarded or
    /// its receiver is gone.
    pub failed: usize,
}

impl BroadcastReport {
    /// Total number of delivery attempts
    /// (`delivered + dropped + failed`).
    pub fn attempted(&self) -> usize {
        self.delivered + self.dropped + self.failed
    }

    /// Returns `true` when no client matched the prefix.
    pub fn is_empty(&self) -> bool {
        self.matched_clients == 0
    }
}

/// Point-in-time broker counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BrokerMetricsSnapshot {
    /// Currently registered clients.
    pub active_clients: usize,
    /// Clients registered since broker creation (including replacements).
    pub registered_total: u64,
    /// Clients unregistered since broker creation.
    pub unregistered_total: u64,
    /// Broadcast calls.
    pub broadcast_total: u64,
    /// Messages successfully enqueued.
    pub messages_delivered: u64,
    /// Messages dropped because of a full client buffer.
    pub messages_dropped: u64,
    /// Clients disconnected for being too slow.
    pub clients_disconnected: u64,
    /// Messages that could not be enqueued (discarded/closed client).
    pub messages_failed: u64,
}

#[derive(Debug, Default)]
struct BrokerMetrics {
    registered: AtomicU64,
    unregistered: AtomicU64,
    broadcasts: AtomicU64,
    delivered: AtomicU64,
    dropped: AtomicU64,
    disconnected: AtomicU64,
    failed: AtomicU64,
}

/// Registry and fan-out hub for realtime clients.
///
/// The broker is cheap to share: wrap it in an [`Arc`] and clone the `Arc`
/// between the API handler, hooks and background tasks.
#[derive(Debug, Default)]
pub struct Broker {
    clients: RwLock<HashMap<String, Arc<Client>>>,
    metrics: BrokerMetrics,
}

impl Broker {
    /// Creates an empty broker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a client, replacing any client with the same id.
    ///
    /// Returns the previous client, if there was one (Go's `store.Set` overwrite
    /// semantics). The new client is **not** discarded automatically, unlike
    /// [`Broker::unregister`].
    pub fn register(&self, client: Arc<Client>) -> Option<Arc<Client>> {
        let previous = write_lock(&self.clients).insert(client.id().to_owned(), client);
        self.metrics.registered.fetch_add(1, Ordering::Relaxed);
        previous
    }

    /// Removes a client by id and discards it (closes its channel).
    ///
    /// Returns `false` and does nothing when the id is unknown, like Go's
    /// `Unregister`. Safe to call multiple times.
    pub fn unregister(&self, client_id: &str) -> bool {
        let removed = { write_lock(&self.clients).remove(client_id) };

        match removed {
            Some(client) => {
                client.discard();
                self.metrics.unregistered.fetch_add(1, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// Looks up a registered client by id.
    pub fn get(&self, client_id: &str) -> Option<Arc<Client>> {
        read_lock(&self.clients).get(client_id).cloned()
    }

    /// Looks up a registered client by id, returning [`BrokerError`] when it is
    /// unknown (Go's `ClientById`).
    pub fn client_by_id(&self, client_id: &str) -> Result<Arc<Client>, BrokerError> {
        self.get(client_id)
            .ok_or_else(|| BrokerError::ClientNotFound {
                client_id: client_id.to_owned(),
            })
    }

    /// Returns `true` when a client with this id is registered.
    pub fn contains(&self, client_id: &str) -> bool {
        read_lock(&self.clients).contains_key(client_id)
    }

    /// Number of registered clients.
    pub fn total_clients(&self) -> usize {
        read_lock(&self.clients).len()
    }

    /// Shallow copy of the registry keyed by client id (Go's `Clients`).
    pub fn clients(&self) -> HashMap<String, Arc<Client>> {
        read_lock(&self.clients).clone()
    }

    /// Registered clients sorted by id, for deterministic iteration.
    pub fn clients_vec(&self) -> Vec<Arc<Client>> {
        let mut clients: Vec<Arc<Client>> = read_lock(&self.clients).values().cloned().collect();
        clients.sort_by(|left, right| left.id().cmp(right.id()));
        clients
    }

    /// Splits the registered clients into chunks of at most `chunk_size`
    /// (Go's `ChunkedClients`).
    ///
    /// `chunk_size` values below `1` behave like `1`, matching Go's
    /// `list.ToChunks`.
    pub fn chunked_clients(&self, chunk_size: usize) -> Vec<Vec<Arc<Client>>> {
        let chunk_size = chunk_size.max(1);
        let clients = self.clients_vec();

        clients
            .chunks(chunk_size)
            .map(<[Arc<Client>]>::to_vec)
            .collect()
    }

    /// Broadcasts `data` to every client subscription matching `prefix`.
    ///
    /// `prefix` is one of the values produced by [`Topic::prefix`] or
    /// [`crate::topic::record_broadcast_prefixes`]. For each matching
    /// subscription the event name is the raw subscription string, matching
    /// PocketBase.
    ///
    /// # Cancel safety
    ///
    /// The future is cancel-safe: messages already enqueued stay enqueued, and
    /// dropping it early simply stops the fan-out. Use [`SlowClientPolicy::Wait`]
    /// for lossless delivery.
    pub async fn broadcast(
        &self,
        prefix: &str,
        data: impl Into<Bytes>,
        policy: SlowClientPolicy,
    ) -> BroadcastReport {
        self.metrics.broadcasts.fetch_add(1, Ordering::Relaxed);
        let data: Bytes = data.into();
        let mut report = BroadcastReport::default();

        for client in self.clients_vec() {
            let mut subscriptions: Vec<String> = client
                .subscriptions_matching(&[prefix])
                .into_keys()
                .collect();

            if subscriptions.is_empty() {
                continue;
            }

            // Go map iteration order is unspecified; sort to keep reports and
            // tests deterministic.
            subscriptions.sort();
            report.matched_clients += 1;

            for subscription in subscriptions {
                let message = Message {
                    name: subscription,
                    data: data.clone(),
                };

                match client.send(message) {
                    Ok(()) => {
                        report.delivered += 1;
                        self.metrics.delivered.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(SendError::Full { message, .. }) => match policy {
                        SlowClientPolicy::Drop => {
                            report.dropped += 1;
                            self.metrics.dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        SlowClientPolicy::Disconnect => {
                            if self.unregister(client.id()) {
                                report.disconnected += 1;
                                self.metrics.disconnected.fetch_add(1, Ordering::Relaxed);
                            } else {
                                report.dropped += 1;
                                self.metrics.dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            break;
                        }
                        SlowClientPolicy::Wait => match client.send_async(message).await {
                            Ok(()) => {
                                report.delivered += 1;
                                self.metrics.delivered.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(_) => {
                                report.failed += 1;
                                self.metrics.failed.fetch_add(1, Ordering::Relaxed);
                            }
                        },
                    },
                    Err(SendError::Discarded { .. } | SendError::Closed { .. }) => {
                        report.failed += 1;
                        self.metrics.failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }

        report
    }

    /// Broadcasts `data` to the subscribers of `topic`.
    ///
    /// Convenience wrapper around [`Broker::broadcast`] using
    /// [`Topic::prefix`].
    pub async fn broadcast_topic(
        &self,
        topic: &Topic,
        data: impl Into<Bytes>,
        policy: SlowClientPolicy,
    ) -> BroadcastReport {
        self.broadcast(&topic.prefix(), data, policy).await
    }

    /// Broadcasts a fixed-name message to every subscription matching `prefix`.
    ///
    /// Unlike [`Broker::broadcast`], the event name is `message.name` for all
    /// recipients. Useful for custom/administrative events; PocketBase record
    /// broadcasts should use [`Broker::broadcast`] so the event name stays the
    /// raw subscription.
    pub async fn broadcast_message(
        &self,
        prefix: &str,
        message: Message,
        policy: SlowClientPolicy,
    ) -> BroadcastReport {
        self.metrics.broadcasts.fetch_add(1, Ordering::Relaxed);
        let mut report = BroadcastReport::default();

        for client in self.clients_vec() {
            if client.subscriptions_matching(&[prefix]).is_empty() {
                continue;
            }

            report.matched_clients += 1;

            match client.send(message.clone()) {
                Ok(()) => {
                    report.delivered += 1;
                    self.metrics.delivered.fetch_add(1, Ordering::Relaxed);
                }
                Err(SendError::Full { message, .. }) => match policy {
                    SlowClientPolicy::Drop => {
                        report.dropped += 1;
                        self.metrics.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    SlowClientPolicy::Disconnect => {
                        if self.unregister(client.id()) {
                            report.disconnected += 1;
                            self.metrics.disconnected.fetch_add(1, Ordering::Relaxed);
                        } else {
                            report.dropped += 1;
                            self.metrics.dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    SlowClientPolicy::Wait => match client.send_async(message).await {
                        Ok(()) => {
                            report.delivered += 1;
                            self.metrics.delivered.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            report.failed += 1;
                            self.metrics.failed.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                },
                Err(SendError::Discarded { .. } | SendError::Closed { .. }) => {
                    report.failed += 1;
                    self.metrics.failed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        report
    }

    /// Sends a message to a single client by id.
    ///
    /// Used for `PB_CONNECT` and `@oauth2` redirect results.
    pub fn send_to(&self, client_id: &str, message: Message) -> Result<(), BrokerError> {
        self.client_by_id(client_id)?.send(message)?;
        Ok(())
    }

    /// Applies a `POST /api/realtime` subscription update, mirroring
    /// `realtimeSetSubscriptions`:
    ///
    /// 1. resolve the client (`404` when missing);
    /// 2. reject auth changes other than guest→authenticated or no change
    ///    (`403`), comparing `(collectionId, id)` like Go's `isSameAuth`;
    /// 3. store the new auth identity;
    /// 4. replace **all** previous subscriptions with the new list.
    ///
    /// Validation of the form itself is [`crate::form::SubscribeForm::validate`].
    /// The OAuth2 first-subscription IP marker and hooks remain API-layer work.
    pub fn update_subscriptions(
        &self,
        client_id: &str,
        subscriptions: &[String],
        auth: Option<AuthIdentity>,
    ) -> Result<(), BrokerError> {
        let client = self.client_by_id(client_id)?;

        if !client.can_switch_auth(auth.as_ref()) {
            return Err(BrokerError::AuthMismatch);
        }

        client.set_auth(auth);
        client.unsubscribe_all();
        client.subscribe(subscriptions.iter().map(String::as_str));

        Ok(())
    }

    /// Clears the auth state of every client matching `predicate`.
    ///
    /// Returns the number of clients whose auth was cleared. Used by the API
    /// layer for password resets / token-key changes / deleted auth records.
    pub fn unset_auth_where<F>(&self, predicate: F) -> usize
    where
        F: Fn(&Client) -> bool,
    {
        let mut cleared = 0_usize;

        for client in self.clients_vec() {
            if client.auth_identity().is_some() && predicate(&client) && client.clear_auth() {
                cleared += 1;
            }
        }

        cleared
    }

    /// Clears the auth state of every client authenticated as `auth_id`.
    ///
    /// Only the record id is compared; use [`Broker::unset_auth_by_record`]
    /// when the collection matters (Go's auth hooks compare both).
    pub fn unset_auth_by_id(&self, auth_id: &str) -> usize {
        self.unset_auth_where(|client| client.auth_id().as_deref() == Some(auth_id))
    }

    /// Clears the auth state of every client authenticated as the exact
    /// `(collectionId, id)` record, like Go's `realtimeUnsetClientsAuthByRecordModelOrProxy`.
    pub fn unset_auth_by_record(&self, collection_id: &str, id: &str) -> usize {
        self.unset_auth_where(|client| {
            client.auth_identity().is_some_and(|identity| {
                identity.collection_id == collection_id && identity.id == id
            })
        })
    }

    /// Clears the auth state of every client authenticated as a record of the
    /// given collection, like Go's `realtimeUnsetClientsAuthByCollection`
    /// (called when an auth collection's `authToken.secret` is rotated or the
    /// collection is deleted).
    pub fn unset_auth_by_collection(&self, collection_id: &str) -> usize {
        self.unset_auth_where(|client| {
            client
                .auth_identity()
                .is_some_and(|identity| identity.collection_id == collection_id)
        })
    }

    /// Clears the auth state of every authenticated client.
    pub fn unset_auth_all(&self) -> usize {
        self.unset_auth_where(|_| true)
    }

    /// Returns the current counters plus the live client count.
    pub fn metrics(&self) -> BrokerMetricsSnapshot {
        BrokerMetricsSnapshot {
            active_clients: self.total_clients(),
            registered_total: self.metrics.registered.load(Ordering::Relaxed),
            unregistered_total: self.metrics.unregistered.load(Ordering::Relaxed),
            broadcast_total: self.metrics.broadcasts.load(Ordering::Relaxed),
            messages_delivered: self.metrics.delivered.load(Ordering::Relaxed),
            messages_dropped: self.metrics.dropped.load(Ordering::Relaxed),
            clients_disconnected: self.metrics.disconnected.load(Ordering::Relaxed),
            messages_failed: self.metrics.failed.load(Ordering::Relaxed),
        }
    }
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
    use std::collections::HashSet;

    use super::*;
    use crate::form::SubscribeForm;
    use crate::topic::record_broadcast_prefixes;

    fn registered(broker: &Broker, capacity: usize, subscriptions: &[&str]) -> Arc<Client> {
        let client = Client::with_capacity(capacity).shared();
        client.subscribe(subscriptions.iter().copied());
        broker.register(Arc::clone(&client));
        client
    }

    #[test]
    fn register_get_unregister() {
        let broker = Broker::new();
        let client = Client::new().shared();

        assert_eq!(broker.total_clients(), 0);
        assert!(broker.register(Arc::clone(&client)).is_none());
        assert_eq!(broker.total_clients(), 1);
        assert!(broker.contains(client.id()));
        assert_eq!(
            broker.client_by_id(client.id()).expect("registered").id(),
            client.id()
        );

        let error = broker.client_by_id("missing").expect_err("unknown");
        assert_eq!(
            error.to_string(),
            "no client associated with connection ID \"missing\""
        );
        assert_eq!(error.status(), 404);
        assert!(!broker.unregister("missing"));
        assert!(broker.unregister(client.id()));
        assert_eq!(broker.total_clients(), 0);
        assert!(client.is_discarded());
    }

    #[test]
    fn register_replaces_same_id_without_discarding_new_client() {
        let broker = Broker::new();
        let first = Client::with_id("same", 4).shared();
        let second = Client::with_id("same", 4).shared();

        broker.register(Arc::clone(&first));
        let previous = broker.register(Arc::clone(&second)).expect("previous");

        assert_eq!(previous.id(), "same");
        assert_eq!(broker.total_clients(), 1);
        assert!(!second.is_discarded());
        assert_eq!(
            broker.client_by_id("same").expect("registered").capacity(),
            4
        );
    }

    #[test]
    fn clients_copy_chunks_and_metrics() {
        let broker = Broker::new();
        let clients: Vec<Arc<Client>> = (0..3)
            .map(|_| registered(&broker, 4, &["users/1"]))
            .collect();

        let copy = broker.clients();
        assert_eq!(copy.len(), 3);
        let chunks = broker.chunked_clients(2);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 2);
        assert_eq!(chunks[1].len(), 1);
        assert_eq!(broker.chunked_clients(0).len(), 3);
        assert_eq!(broker.chunked_clients(10).len(), 1);
        assert_eq!(broker.clients_vec().len(), 3);

        let metrics = broker.metrics();
        assert_eq!(metrics.active_clients, 3);
        assert_eq!(metrics.registered_total, 3);

        for client in clients {
            assert!(broker.unregister(client.id()));
        }
        assert_eq!(broker.metrics().active_clients, 0);
        assert_eq!(broker.metrics().unregistered_total, 3);
    }

    #[tokio::test]
    async fn broadcast_fans_out_to_matching_clients_only() {
        let broker = Broker::new();
        let alice = registered(&broker, 8, &["users/rec1"]);
        let bob = registered(&broker, 8, &["users/rec1", "users/*"]);
        let carol = registered(&broker, 8, &["posts/rec1"]);

        let mut alice_rx = alice.take_receiver().expect("alice receiver");
        let mut bob_rx = bob.take_receiver().expect("bob receiver");
        let mut carol_rx = carol.take_receiver().expect("carol receiver");

        let report = broker
            .broadcast(
                &crate::topic::record_topic_prefix("users", "rec1"),
                "payload",
                SlowClientPolicy::Drop,
            )
            .await;

        assert_eq!(report.matched_clients, 2);
        assert_eq!(report.delivered, 2); // alice (1 sub) + bob (1 matching sub)
        assert_eq!(report.dropped, 0);
        assert_eq!(report.failed, 0);

        let alice_message = alice_rx.try_recv().expect("alice message");
        assert_eq!(alice_message.name, "users/rec1");
        assert_eq!(alice_message.data.as_ref(), b"payload");

        let bob_message = bob_rx.try_recv().expect("bob message");
        assert_eq!(bob_message.name, "users/rec1");
        assert!(bob_rx.try_recv().is_err());

        assert!(carol_rx.try_recv().is_err());
        assert_eq!(broker.metrics().messages_delivered, 2);
    }

    #[tokio::test]
    async fn broadcast_delivers_once_per_matching_subscription() {
        let broker = Broker::new();
        let client = registered(&broker, 8, &["users/rec1", "users/*", "users"]);
        let mut receiver = client.take_receiver().expect("receiver");

        let report = broker
            .broadcast("users/rec1?", b"payload".to_vec(), SlowClientPolicy::Drop)
            .await;

        assert_eq!(report.delivered, 1);

        // The wildcard and collection-wide prefixes match their own subscriptions.
        let report = broker
            .broadcast("users/*?", b"payload".to_vec(), SlowClientPolicy::Drop)
            .await;
        assert_eq!(report.delivered, 1);

        let report = broker
            .broadcast("users?", b"payload".to_vec(), SlowClientPolicy::Drop)
            .await;
        assert_eq!(report.delivered, 1);

        let mut names = Vec::new();
        while let Ok(message) = receiver.try_recv() {
            names.push(message.name);
        }
        assert_eq!(names, vec!["users/rec1", "users/*", "users"]);

        // A client subscribed through options receives the same event name.
        let options_client = registered(
            &broker,
            8,
            &[r#"users/rec1?options={"query":{"filter":"a=b"}}"#],
        );
        let mut options_rx = options_client.take_receiver().expect("receiver");
        broker
            .broadcast("users/rec1?", b"payload".to_vec(), SlowClientPolicy::Drop)
            .await;
        assert_eq!(
            options_rx.try_recv().expect("message").name,
            r#"users/rec1?options={"query":{"filter":"a=b"}}"#
        );
    }

    #[tokio::test]
    async fn unsubscribing_stops_delivery() {
        let broker = Broker::new();
        let client = registered(&broker, 8, &["users/rec1"]);
        let mut receiver = client.take_receiver().expect("receiver");

        broker
            .broadcast("users/rec1?", b"first".to_vec(), SlowClientPolicy::Drop)
            .await;
        assert_eq!(receiver.try_recv().expect("first").data.as_ref(), b"first");

        client.unsubscribe_all();
        let report = broker
            .broadcast("users/rec1?", b"second".to_vec(), SlowClientPolicy::Drop)
            .await;

        assert!(report.is_empty());
        assert_eq!(report.delivered, 0);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn slow_client_drop_policy_keeps_client() {
        let broker = Broker::new();
        let client = registered(&broker, 1, &["users/rec1"]);
        let _receiver = client.take_receiver().expect("receiver");

        let first = broker
            .broadcast("users/rec1?", b"1".to_vec(), SlowClientPolicy::Drop)
            .await;
        assert_eq!(first.delivered, 1);

        let second = broker
            .broadcast("users/rec1?", b"2".to_vec(), SlowClientPolicy::Drop)
            .await;
        assert_eq!(second.dropped, 1);
        assert_eq!(second.delivered, 0);
        assert!(broker.contains(client.id()));
        assert!(!client.is_discarded());
        assert_eq!(broker.metrics().messages_dropped, 1);
        assert_eq!(broker.metrics().messages_delivered, 1);
    }

    #[tokio::test]
    async fn slow_client_disconnect_policy_unregisters() {
        let broker = Broker::new();
        let client = registered(&broker, 1, &["users/rec1"]);
        let _receiver = client.take_receiver().expect("receiver");

        broker
            .broadcast("users/rec1?", b"1".to_vec(), SlowClientPolicy::Disconnect)
            .await;
        let report = broker
            .broadcast("users/rec1?", b"2".to_vec(), SlowClientPolicy::Disconnect)
            .await;

        assert_eq!(report.disconnected, 1);
        assert!(!broker.contains(client.id()));
        assert!(client.is_discarded());
        assert_eq!(broker.metrics().clients_disconnected, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_client_wait_policy_is_lossless() {
        let broker = Broker::new();
        let client = registered(&broker, 1, &["users/rec1"]);
        let mut receiver = client.take_receiver().expect("receiver");

        broker
            .broadcast("users/rec1?", b"1".to_vec(), SlowClientPolicy::Wait)
            .await;

        // Second broadcast fills the buffer, then must wait for the reader.
        let broadcast_broker = Arc::new(broker);
        let broker_for_task = Arc::clone(&broadcast_broker);
        let handle = tokio::spawn(async move {
            broker_for_task
                .broadcast("users/rec1?", b"2".to_vec(), SlowClientPolicy::Wait)
                .await
        });

        assert_eq!(receiver.recv().await.expect("1").data.as_ref(), b"1");
        assert_eq!(receiver.recv().await.expect("2").data.as_ref(), b"2");

        let report = handle.await.expect("broadcast task");
        assert_eq!(report.delivered, 1);
        assert_eq!(report.dropped, 0);
    }

    #[tokio::test]
    async fn send_to_and_auth_helpers() {
        let broker = Broker::new();
        let client = registered(&broker, 8, &[]);
        let mut receiver = client.take_receiver().expect("receiver");
        client.set_auth(Some(AuthIdentity::new("users_collection", "user1")));

        broker
            .send_to(client.id(), Message::new("custom", "data"))
            .expect("send_to");
        assert_eq!(receiver.try_recv().expect("message").name, "custom");
        assert_eq!(
            broker
                .send_to("missing", Message::new("custom", "data"))
                .expect_err("unknown client")
                .status(),
            404
        );

        assert_eq!(broker.unset_auth_by_id("user1"), 1);
        assert_eq!(client.auth_id(), None);
        assert_eq!(broker.unset_auth_by_id("user1"), 0);

        assert_eq!(broker.unset_auth_where(|_| true), 0);
        assert_eq!(broker.unset_auth_all(), 0);
    }

    #[test]
    fn update_subscriptions_replaces_and_checks_auth() {
        let broker = Broker::new();
        let client = registered(&broker, 8, &["old"]);
        let user1 = AuthIdentity::new("users_collection", "user1");
        client.set_auth(Some(user1.clone()));

        // Same auth: allowed, subscriptions replaced.
        broker
            .update_subscriptions(client.id(), &["users/1".to_owned()], Some(user1.clone()))
            .expect("same auth");
        assert!(client.has_subscription("users/1"));
        assert!(!client.has_subscription("old"));

        // Auth change to another record: forbidden, nothing changes.
        let error = broker
            .update_subscriptions(
                client.id(),
                &["posts/1".to_owned()],
                Some(AuthIdentity::new("users_collection", "user2")),
            )
            .expect_err("auth mismatch");
        assert!(matches!(error, BrokerError::AuthMismatch));
        assert_eq!(error.status(), 403);
        assert!(client.has_subscription("users/1"));
        assert_eq!(client.auth_id().as_deref(), Some("user1"));

        // Unknown client.
        let error = broker
            .update_subscriptions("missing", &[], None)
            .expect_err("unknown");
        assert!(matches!(error, BrokerError::ClientNotFound { .. }));

        // Guest->auth is allowed.
        let guest = registered(&broker, 4, &[]);
        broker
            .update_subscriptions(
                guest.id(),
                &[],
                Some(AuthIdentity::new("users_collection", "user3")),
            )
            .expect("guest upgrade");
        assert_eq!(guest.auth_id().as_deref(), Some("user3"));

        // Same record id in a different auth collection is a different user:
        // Go's isSameAuth compares the collection id too.
        let shared_id = registered(&broker, 4, &[]);
        broker
            .update_subscriptions(
                shared_id.id(),
                &[],
                Some(AuthIdentity::new("collection_a", "same_id")),
            )
            .expect("initial auth");
        let error = broker
            .update_subscriptions(
                shared_id.id(),
                &[],
                Some(AuthIdentity::new("collection_b", "same_id")),
            )
            .expect_err("different collection must not match");
        assert!(matches!(error, BrokerError::AuthMismatch));
        assert_eq!(
            shared_id
                .auth_identity()
                .expect("still authenticated")
                .collection_id,
            "collection_a"
        );
    }

    #[tokio::test]
    async fn form_validation_feeds_update_subscriptions() {
        let broker = Broker::new();
        let client = registered(&broker, 8, &[]);
        let form = SubscribeForm::from_json(
            format!(
                r#"{{"clientId":"{}","subscriptions":["users/rec1","@oauth2"]}}"#,
                client.id()
            )
            .as_bytes(),
        )
        .expect("form");

        let validated = form.into_validated().expect("valid");
        let (client_id, subscriptions) = validated.into_parts();
        broker
            .update_subscriptions(&client_id, &subscriptions, None)
            .expect("update");

        assert_eq!(client.subscription_count(), 2);
        assert!(client.has_subscription("@oauth2"));
    }

    #[tokio::test]
    async fn broadcast_message_uses_fixed_name() {
        let broker = Broker::new();
        let client = registered(&broker, 8, &["custom-topic"]);
        let mut receiver = client.take_receiver().expect("receiver");

        let report = broker
            .broadcast_message(
                "custom-topic?",
                Message::new("server-event", "payload"),
                SlowClientPolicy::Drop,
            )
            .await;

        assert_eq!(report.delivered, 1);
        let message = receiver.try_recv().expect("message");
        assert_eq!(message.name, "server-event");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_broadcasts_deliver_every_message() {
        const CLIENTS: usize = 4;
        const MESSAGES: usize = 50;

        let broker = Arc::new(Broker::new());
        let prefixes = record_broadcast_prefixes("users_id", "users", "rec1");
        let record_prefix = prefixes[0].clone();
        let mut receivers = Vec::new();

        for _ in 0..CLIENTS {
            let client = Client::with_capacity(MESSAGES * 2).shared();
            client.subscribe(["users/rec1"]);
            broker.register(Arc::clone(&client));
            receivers.push(client.take_receiver().expect("receiver"));
        }

        let mut tasks = Vec::new();
        for index in 0..MESSAGES {
            let broker = Arc::clone(&broker);
            let prefix = record_prefix.clone();
            tasks.push(tokio::spawn(async move {
                broker
                    .broadcast(
                        &prefix,
                        format!("payload-{index}").into_bytes(),
                        SlowClientPolicy::Drop,
                    )
                    .await
            }));
        }

        for task in tasks {
            let report = task.await.expect("broadcast task");
            assert_eq!(report.delivered, CLIENTS);
            assert_eq!(report.dropped, 0);
        }

        for mut receiver in receivers {
            let mut payloads = HashSet::new();
            while let Ok(message) = receiver.try_recv() {
                payloads.insert(String::from_utf8(message.data.to_vec()).expect("utf8"));
                assert_eq!(message.name, "users/rec1");
            }
            assert_eq!(payloads.len(), MESSAGES);
        }

        let metrics = broker.metrics();
        assert_eq!(metrics.broadcast_total, MESSAGES as u64);
        assert_eq!(metrics.messages_delivered, (MESSAGES * CLIENTS) as u64);
    }
}
