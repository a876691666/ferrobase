//! Stable re-exports for compiled extensions.
//!
//! A [`crate::server::RoutePlugin`] or a core `Plugin` that needs records can
//! use this module instead of relying on internal module paths. It is a
//! compile-time Rust facade over the same public model/service; there is no
//! dynamic Go-style plugin ABI and no reflection.

pub use crate::record_service::{RecordAppExt, RecordService};
pub use ferrobase_record::Record;
