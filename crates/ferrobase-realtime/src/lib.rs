//! Ferrobase realtime: PocketBase-compatible SSE broker primitives.
//!
//! This crate is a standalone library (no `ferrobase-core` dependency) that
//! implements the server side of PocketBase v0.42.3's realtime protocol as
//! found in `apis/realtime.go` and `tools/subscriptions`:
//!
//! - [`Client`] — subscriptions, parsed per-topic options, optional auth record
//!   identity, metadata store and an unbounded fire-and-forget outbox with
//!   Go-compatible discard semantics;
//! - [`Broker`] — thread-safe registry and synchronous, non-blocking topic
//!   fan-out with counters;
//! - [`Message`] — `{name, data}` plus byte-exact SSE framing
//!   (`id:<clientId>\nevent:<name>\ndata:<json>\n\n`) and the `PB_CONNECT`
//!   payload;
//! - [`Topic`] — the accepted collection/`@oauth2`/custom topic forms and Go's
//!   prefix matching rule;
//! - [`SubscribeForm`] — `POST /api/realtime` body validation
//!   (clientId 1..=255, ≤1000 subscriptions, each ≤2500 chars);
//! - [`ClientSession`] — idle (5 min) and max-lifetime (30 min) timers as a
//!   cancel-safe state machine;
//! - `RealtimeSse` (feature `axum`, enabled by default) — an
//!   [`axum::body::Body`] stream adapter that removes the client on drop.
//!
//! # Wire protocol
//!
//! 1. `GET /api/realtime` registers a fresh [`Client`] and immediately writes
//!    `event: PB_CONNECT` with data `{"clientId":"<id>"}`.
//! 2. `POST /api/realtime` submits `{"clientId":"...","subscriptions":[...]}`.
//!    The list **replaces** all previous subscriptions; every entry may carry
//!    `?options={"query":{...},"headers":{...}}`.
//! 3. The server pushes one SSE frame per (client, matching subscription).
//!    The SSE `event:` name is the client's raw subscription string, the
//!    `id:` field is the client id, and `data:` is JSON such as
//!    `{"record":{...},"action":"create"}` for record changes. Broadcasts are
//!    fire-and-forget: they append to each client's unbounded outbox and return
//!    without waiting for the SSE consumer, like PocketBase's
//!    `routine.FireAndForget`; the connection task drains its own outbox in
//!    order.
//! 4. Idle (5 min) or maximum lifetime (30 min) expiry, client disconnect or a
//!    slow-client disconnect ends the connection and unregisters the client.
//!
//! # Topic forms
//!
//! `<collection>/<recordId>`, `<collection>/*`, `<collection>` (deprecated
//! alias) and `@oauth2`, where `<collection>` is a collection **id or name**.
//! Matching is prefix based; see [`topic`] for the exact rules and
//! [`topic::record_broadcast_prefixes`] for the six prefixes PocketBase uses
//! for one record broadcast.
//!
//! # Where the API layer plugs in
//!
//! This crate deliberately stops at the transport-independent pieces. The
//! `apis/realtime.go` integration owns:
//!
//! - HTTP routing, auth-token loading and request cancellation;
//! - choosing which record events to broadcast (`OnModelAfter*Success` hooks,
//!   delete dry-cache);
//! - evaluating access rules (`viewRule`/`listRule`, `filter`, `expand`,
//!   `fields`) per subscription before calling [`Broker::broadcast`];
//! - the OAuth2 first-subscription IP marker and the `@oauth2` redirect
//!   handler;
//! - mapping [`BrokerError`]/[`ValidationError`] to PocketBase's error
//!   envelope (`404`, `403`, `400`).
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use ferrobase_realtime::{Broker, Client, ClientSession, Message, Topic};
//!
//! # async fn example() {
//! // Default = PocketBase fire-and-forget delivery: enqueue and return.
//! let broker = Arc::new(Broker::new());
//!
//! let client = Client::new().shared();
//! broker.register(Arc::clone(&client));
//! client.send(Message::pb_connect(client.id())).expect("pb connect");
//!
//! client.subscribe(["users/rec1"]);
//! assert!(client.has_subscription("users/rec1"));
//!
//! // Fan out a record event to everyone subscribed to that record. The call
//! // returns immediately even if the consumer never reads.
//! let report = broker.broadcast_topic(
//!     &Topic::record("users", "rec1"),
//!     br#"{"record":{"id":"rec1"},"action":"create"}"#.to_vec(),
//! );
//! assert_eq!(report.delivered, 1);
//!
//! // The API layer later drives the connection loop with the session timers.
//! let mut session = ClientSession::defaults();
//! assert_eq!(session.idle_timeout().as_secs(), 300);
//! # }
//! ```

#![deny(missing_docs)]

pub mod broker;
pub mod client;
pub mod error;
pub mod form;
pub mod id;
pub mod message;
pub mod options;
pub mod session;
pub mod topic;

#[cfg(feature = "axum")]
pub mod sse;

pub use broker::{BroadcastReport, Broker, BrokerMetricsSnapshot};
pub use client::{
    AUTH_METADATA_KEY, AuthIdentity, CLIENT_IP_METADATA_KEY, Client,
    OAUTH2_SUBSCRIPTION_IP_METADATA_KEY, auth_transition_allowed,
};
#[cfg(feature = "axum")]
pub use error::SseError;
pub use error::{BrokerError, SendError, ValidationError};
pub use form::{
    MAX_CLIENT_ID_LENGTH, MAX_SUBSCRIPTION_LENGTH, MAX_SUBSCRIPTIONS, SubscribeForm,
    ValidatedSubscribeForm,
};
pub use id::{CLIENT_ID_ALPHABET, CLIENT_ID_LENGTH, ClientId, RandomIdError};
pub use message::{Message, OAUTH2_TOPIC, PB_CONNECT, RecordAction};
pub use options::SubscriptionOptions;
pub use session::{
    ClientSession, DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_TIMEOUT, SessionExpiry, SessionState,
};
#[cfg(feature = "axum")]
pub use sse::{MessageHook, MessageHookFuture, RealtimeSse, sse_response_headers};
pub use topic::{
    Topic, TopicKind, collection_topic_prefix, oauth2_topic_prefix, record_broadcast_prefixes,
    record_topic_prefix, record_wildcard_topic_prefix, subscription_matches_prefix,
};
