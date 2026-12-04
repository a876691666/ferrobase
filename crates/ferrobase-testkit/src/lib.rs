//! Dev-only contract test helpers for Ferrobase core APIs.
//!
//! This crate is intentionally **not published** and is not a dependency of the
//! server, CLI or any other production crate. It packages the setup/assertion
//! boilerplate that would otherwise be copied between `ferrobase-api` and
//! `ferrobase-cli` integration tests:
//!
//! * [`TestApp`] bootstraps a real [`ferrobase_core::App`] inside a [`TempDir`]
//!   and exposes an in-process [`TestApp::oneshot`] request helper.
//! * [`TestServer`] serves the real router over loopback for tests that need a
//!   base URL (multipart, streaming, file downloads, realtime).
//! * [`EventLog`]/[`RecordingHooks`] record lifecycle and record/model hook
//!   ordering.
//! * [`Reply`] carries the contract assertions as chainable methods
//!   ([`Reply::assert_envelope`], [`Reply::assert_data`],
//!   [`Reply::assert_field_error`], [`Reply::assert_no_token`]),
//!   with [`assert_envelope`], [`assert_json_eq`] and
//!   [`assert_no_open_write_txn`] as the free-function forms.
//! * [`Fixture`] packages the boot/collection/seed/login setup a PocketBase
//!   extension test repeats: public collections through the real collections
//!   API, users and superusers through the real auth endpoints, and a running
//!   [`TestServer`] returned by [`Fixture::run`].
//! * [`SseClient`] drives `/api/realtime` (handshake, `PB_CONNECT`,
//!   subscriptions and one [`SseEvent`] per frame) and [`Multipart`] builds
//!   `multipart/form-data` bodies byte-identical to Go's `multipart.Writer`.
//! * [`auth`] exposes the same real-HTTP token helpers standalone
//!   ([`superuser_token`], [`login_token`], [`seed_superuser`]).
//!
//! # Unmerged core APIs
//!
//! One helper is deliberately partial until the related core work lands:
//!
//! * **`ServerBuilder`** does not exist yet. [`TestServer`] therefore starts the
//!   existing [`ferrobase_api::router()`] with `axum::serve` (and the production
//!   [`ferrobase_api::abort_aware_make_service`], so connection aborts and
//!   `ConnectInfo` behave like `serve`). When a core `ServerBuilder` is merged,
//!   [`TestServer::start`] is the single place to switch.
//!
//! [`RecordingHooks::bind_record_hooks`] now records the async `on_record_*`
//! slots fired by the shared record pipeline (HTTP record endpoints and
//! `RecordService`).
//!
//! # Example
//!
//! ```no_run
//! use ferrobase_testkit::{TestApp, assert_envelope};
//! use http::{HeaderMap, Method};
//!
//! # async fn example() {
//! let app = TestApp::new().await;
//! app.events().assert_contains("on_bootstrap");
//!
//! let reply = app
//!     .oneshot(Method::GET, "/api/nope", None, HeaderMap::new())
//!     .await;
//! reply.assert_envelope(404, "File not found.");
//! # }
//! ```

mod app;
mod asserts;
pub mod auth;
mod client;
mod error;
pub mod fixture;
mod hooks;
pub mod multipart;
mod random;
mod server;
pub mod sse;
mod temp;

pub use app::{TestApp, TestAppBuilder};
pub use asserts::{
    JsonDiff, assert_envelope, assert_json_eq, assert_no_open_write_txn, json_pointer_diff,
    json_pointer_subset_diff,
};
pub use auth::{
    DEFAULT_SUPERUSER_EMAIL, DEFAULT_SUPERUSER_PASSWORD, auth_headers, login, login_over_http,
    login_token, login_token_over_http, register_user, seed_superuser, superuser_token,
};
pub use client::{Reply, request, request_raw};
pub use error::{FixtureError, FixtureResult};
pub use fixture::{FieldSet, Fixture, FixtureContext, FixtureSuperuser, FixtureUser, SeededUser};
pub use hooks::{EventLog, RecordingHooks};
pub use multipart::{Multipart, post_multipart};
pub use server::TestServer;
pub use sse::{DEFAULT_EVENT_TIMEOUT, SseClient, SseEvent};
pub use temp::{TempDir, free_port};
