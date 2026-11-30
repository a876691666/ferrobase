//! Log records: the `_logs` model, levels and rusqlite helpers.
//!
//! PocketBase keeps logs in the auxiliary database and exposes them through
//! `/api/logs` (`list`, `view`, `stats`, `truncate`). This module provides the
//! model and the SQL helpers; the filter DSL itself belongs to
//! `ferrobase-filter`.
//!
//! ```no_run
//! use ferrobase_jobs::logs::{LogEntry, LogLevel, LogQuery, LogStore, RetentionPolicy};
//!
//! # fn example(conn: &rusqlite::Connection) -> ferrobase_jobs::Result<()> {
//! let store = LogStore::new(conn);
//! store.ensure_schema()?;
//!
//! let id = store.insert(&LogEntry::new(LogLevel::Warn, "slow request"))?;
//! assert!(store.find(&id)?.is_some());
//!
//! let recent = store.list(&LogQuery::default().with_min_level(4).with_limit(50))?;
//! println!("{} warnings", recent.len());
//!
//! store.cleanup(&RetentionPolicy::default(), chrono::Utc::now())?;
//! # Ok(())
//! # }
//! ```

mod model;
mod store;

pub use model::{
    DEFAULT_MAX_DATA_SIZE, DEFAULT_MAX_MESSAGE_SIZE, LOGS_INDEXES_DDL, LOGS_TABLE_DDL,
    LOGS_TABLE_NAME, LogDbRow, LogEntry, LogLevel, TRUNCATED_MARKER,
};
pub use store::{
    LogOrder, LogQuery, LogSortColumn, LogSortField, LogStore, LogsStats, RetentionPolicy,
    ensure_logs_table,
};
