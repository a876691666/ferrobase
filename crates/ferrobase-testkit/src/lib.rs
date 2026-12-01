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
//! * [`EventLog`]/[`RecordingHooks`] record lifecycle (and, once the core API
//!   exists, record/model) hook ordering.
//! * [`request`] plus [`assert_envelope`], [`assert_json_eq`] and
//!   [`assert_no_open_write_txn`] cover the common HTTP/envelope/DB assertions.
//!
//! # Unmerged core APIs
//!
//! Two helpers are deliberately partial until the related core work lands:
//!
//! * **`ServerBuilder`** does not exist yet. [`TestServer`] therefore starts the
//!   existing [`ferrobase_api::router()`] with `axum::serve` (and the production
//!   [`ferrobase_api::abort_aware_make_service`], so connection aborts and
//!   `ConnectInfo` behave like `serve`). When a core `ServerBuilder` is merged,
//!   [`TestServer::start`] is the single place to switch.
//! * **Record/model hooks** are not exposed by [`ferrobase_core::AppHooks`] yet
//!   (only `on_bootstrap`/`on_terminate` are typed). [`RecordingHooks`] binds
//!   the lifecycle hooks today and documents the record-hook integration point.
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
//! assert_envelope(&reply, 404, "File not found.", 404);
//! # }
//! ```

mod app;
mod asserts;
mod client;
mod hooks;
mod server;
mod temp;

pub use app::{TestApp, TestAppBuilder};
pub use asserts::{
    JsonDiff, assert_envelope, assert_json_eq, assert_no_open_write_txn, json_pointer_diff,
};
pub use client::{Reply, request, request_raw};
pub use hooks::{EventLog, RecordingHooks};
pub use server::TestServer;
pub use temp::{TempDir, free_port};
