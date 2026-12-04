//! Scenario groups, one module per PocketBase hook family.
//!
//! A scenario is a single `#[tokio::test]` that boots the real app, registers
//! the Rust equivalent of the Go extension and asserts the same observable
//! outcome. Each file in a group is named after the scenario id in
//! `manifest.json`, so a row and its test can be matched by name.
//!
//! Groups are filled by the ticket that owns them; the module tree and the ids
//! in `manifest.json` are the contract, not the number of tests.

pub mod auth_family;
pub mod files_batch;
pub mod jsvm_boundary;
pub mod lifecycle_transaction;
pub mod mailer_cron;
pub mod model_hooks;
pub mod query_enrich;
pub mod realtime;
pub mod record_hooks;
pub mod routes_middleware;
pub mod settings_collections;
