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
mod auth_hooks;
pub mod auth_origins;
pub mod avatar_download;
pub mod batch;
mod body_limit;
mod cascade;
pub mod collections;
pub mod connection;
pub mod console_log;
pub mod decl;
pub mod email_api;
pub mod error;
pub mod files;
/// The hook design document; see [`hook_design`] for why it lives here.
#[doc(hidden)]
pub mod hook_design;
pub(crate) mod hook_errors;
pub mod hook_registry;
pub mod middleware_decl;
pub use hook_registry::AppInstallExt;
pub mod hook_response;
pub mod hook_xml;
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
mod request_context;
pub mod request_log;
pub mod route_decl;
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
pub use decl::{EventExt, EventKind, HookRegistration, install_all, install_all_for};
pub use error::ApiError;
pub use hook_response::HookResponseExt;
pub use request_log::SkipSuccessActivityLog;
pub use router::{AUTH_COOKIE_NAME, router, router_with_request_log};
pub use server::{
    Middleware, RateLimit, RouteAuth, RouteContext, RouteEvent, RouteTable, ServeError, ServeEvent,
    ServeTls, ServerBuilder, router_with_custom,
};

/// Content type used by PocketBase for JSON responses (no charset suffix).
pub const JSON_CONTENT_TYPE: &str = "application/json";
