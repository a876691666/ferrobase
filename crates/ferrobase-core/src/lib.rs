//! Ferrobase core: application state, configuration and the typed hook system.
//!
//! The design mirrors PocketBase's **observable** behaviour (bootstrap order,
//! data directory, health/auth semantics) while using idiomatic Rust: no global
//! singleton, no 198-method interface, and no JavaScript runtime.

pub mod app;
pub mod collections;
pub mod config;
pub mod error;
pub mod hooks;
pub mod settings;
pub mod system;

pub use app::{App, AppHooks, Plugin};
pub use config::{Config, ConfigError, parse_http_addr};
pub use error::{Error, Result};
pub use hooks::{Handler, Hook};
pub use settings::{S3Config, Settings, SharedSettings};
pub use system::CollectionsCache;

/// Ferrobase version reported by the CLI and the future `/api/health` payload.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The PocketBase release whose wire/DB contract Ferrobase targets.
pub const COMPAT_POCKETBASE_VERSION: &str = "0.42.3";
