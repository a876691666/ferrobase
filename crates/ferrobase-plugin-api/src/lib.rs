//! Stable, compile-time plugin boundary for Ferrobase.
//!
//! Ferrobase intentionally does **not** embed a JavaScript runtime and does not
//! load `pb_hooks/*.js`. Extension code is ordinary Rust, compiled into the
//! binary through the [`ferrobase_core::Plugin`] trait.
//!
//! This crate exists so that event payloads (and, later, the hook ABI) can be
//! versioned independently from the core. Keeping this boundary separate means a
//! future out-of-process or WASM host can be added without touching the core
//! hook semantics.

pub use ferrobase_filter::Expr;

/// Version of the compile-time plugin contract.
///
/// Bump only on breaking changes to [`Expr`] or the hook event payloads.
pub const ABI_VERSION: u32 = 1;

/// The lifecycle points a plugin can observe.
///
/// Only the variants implemented in the current milestone are listed; the enum
/// is deliberately non-exhaustive so new events can be added without breaking
/// downstream matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum HookKind {
    /// Fired once after the app finished bootstrapping.
    Bootstrap,
    /// Fired when the process is shutting down.
    Terminate,
    /// Fired before a record is persisted (create).
    RecordCreate,
    /// Fired before a record is updated.
    RecordUpdate,
    /// Fired before a record is deleted.
    RecordDelete,
    /// Fired right before the records list query executes (the safe query hook
    /// that replaces the JS-only `OnRecordsListQuery` patch).
    RecordsListQuery,
}
