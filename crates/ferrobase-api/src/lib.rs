//! HTTP layer for Ferrobase.
//!
//! M0 intentionally implements only the surface needed to prove wire-level
//! parity: `/api/health`, PocketBase's security headers, and the `ApiError`
//! envelope (`status`, `message`, `data`). Collections, records and auth are
//! added in later milestones.

// ApiError is intentionally a rich envelope used on every handler path; boxing
// it would obscure the public contract. RealtimeEffect mirrors PocketBase's
// event payload and is also kept as-is.
#![allow(clippy::result_large_err, clippy::large_enum_variant)]

pub mod apple_secret;
pub mod auth;
pub mod auth_api;
pub mod auth_origins;
pub mod avatar_download;
pub mod batch;
mod body_limit;
mod cascade;
pub mod collections;
pub mod connection;
pub mod console_log;
pub mod email_api;
pub mod error;
pub mod files;
pub mod logs_api;
pub mod mail_templates;
pub mod mfa_api;
pub mod oauth2_api;
pub mod ops_api;
pub mod otp_api;
mod pick_fields;
pub mod plugin_api;
mod public_static;
pub mod rate_limit;
pub mod realtime;
mod record_hooks;
mod record_mails;
pub mod record_service;
mod record_visibility;
pub mod records;
mod request_body;
pub mod request_log;
pub mod router;
pub mod server;
pub mod settings_api;
pub mod settings_test;
pub mod sql_api;
pub mod view_query;

#[cfg(test)]
mod s3_mock;
#[cfg(test)]
mod s3_wire_test;

pub use connection::{
    AbortAwareAcceptor, AbortService, ConnectionAbort, abort_aware_acceptor,
    abort_aware_make_service,
};
pub use error::ApiError;
pub use router::{router, router_with_request_log};
pub use server::{
    RouteAuth, RouteContext, RouteTable, ServeError, ServeEvent, ServeTls, ServerBuilder,
    router_with_custom,
};

/// Content type used by PocketBase for JSON responses (no charset suffix).
pub const JSON_CONTENT_TYPE: &str = "application/json";
