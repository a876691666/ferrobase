//! The `_logs` model.
//!
//! PocketBase stores request/system logs in the **auxiliary** database
//! (`pb_data/auxiliary.db`), in a table created by the
//! `1640988000_aux_init.go` migration:
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS `_logs` (
//!     `id`      TEXT PRIMARY KEY DEFAULT ('r'||lower(hex(randomblob(7)))) NOT NULL,
//!     `level`   INTEGER DEFAULT 0 NOT NULL,
//!     `message` TEXT DEFAULT "" NOT NULL,
//!     `data`    JSON DEFAULT "{}" NOT NULL,
//!     `created` TEXT DEFAULT (strftime('%Y-%m-%d %H:%M:%fZ')) NOT NULL
//! );
//! ```
//!
//! Note that there is **no `updated` column**: a log row is immutable once
//! written. [`LogEntry::updated`] exists only so the API envelope can expose the
//! field if a caller sets it; it is never persisted.
//!
//! Levels are Go `slog` levels (`debug=-4`, `info=0`, `warn=4`, `error=8`),
//! which is what the admin UI switches on.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::datetime;

/// Table name (`core.LogsTableName`).
pub const LOGS_TABLE_NAME: &str = "_logs";

/// PocketBase truncates a log message to ~8000 bytes before persisting it
/// (`defaultMaxLogMessageSize`).
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 8000;

/// Default value of `Settings.Logs.MaxDataSize` (~16kb), used when the setting
/// is `0`.
pub const DEFAULT_MAX_DATA_SIZE: i64 = 16 << 10;

/// Marker added when the `data` payload had to be truncated
/// (`__pb_truncated__`).
pub const TRUNCATED_MARKER: &str = "__pb_truncated__";

/// The `_logs` table DDL, byte-for-byte compatible with PocketBase's auxiliary
/// init migration.
pub const LOGS_TABLE_DDL: &str = r#"CREATE TABLE IF NOT EXISTS `_logs` (
    `id`      TEXT PRIMARY KEY DEFAULT ('r'||lower(hex(randomblob(7)))) NOT NULL,
    `level`   INTEGER DEFAULT 0 NOT NULL,
    `message` TEXT DEFAULT "" NOT NULL,
    `data`    JSON DEFAULT "{}" NOT NULL,
    `created` TEXT DEFAULT (strftime('%Y-%m-%d %H:%M:%fZ')) NOT NULL
);"#;

/// Indexes created by PocketBase's auxiliary init migration.
pub const LOGS_INDEXES_DDL: &str = r#"CREATE INDEX IF NOT EXISTS idx_logs_level on `_logs` (`level`);
CREATE INDEX IF NOT EXISTS idx_logs_message on `_logs` (`message`);
CREATE INDEX IF NOT EXISTS idx_logs_created_hour on `_logs` (strftime('%Y-%m-%d %H:00:00', `created`));"#;

/// A log severity, mapped to Go's `slog.Level` integer values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// `slog.LevelDebug` (`-4`).
    Debug,
    /// `slog.LevelInfo` (`0`), also the SQL column default.
    Info,
    /// `slog.LevelWarn` (`4`).
    Warn,
    /// `slog.LevelError` (`8`).
    Error,
}

impl LogLevel {
    /// The integer stored in `_logs.level`.
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::Debug => -4,
            Self::Info => 0,
            Self::Warn => 4,
            Self::Error => 8,
        }
    }

    /// The lowercase name (`"debug"`, `"info"`, `"warn"`, `"error"`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    /// The uppercase label used by the console printer (`"DEBUG"`, ...).
    pub const fn label(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }

    /// Resolves one of the four named levels.
    pub fn from_i32(value: i32) -> Option<Self> {
        match value {
            -4 => Some(Self::Debug),
            0 => Some(Self::Info),
            4 => Some(Self::Warn),
            8 => Some(Self::Error),
            _ => None,
        }
    }

    /// Parses `"debug"`/`"info"`/`"warn"`/`"error"` (case-insensitive).
    ///
    /// ```
    /// use ferrobase_jobs::logs::LogLevel;
    ///
    /// assert_eq!(LogLevel::from_name("WARN").unwrap().as_i32(), 4);
    /// assert_eq!(LogLevel::from_i32(8), Some(LogLevel::Error));
    /// assert_eq!(LogLevel::from_name("verbose"), None);
    /// ```
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

impl From<LogLevel> for i32 {
    fn from(level: LogLevel) -> Self {
        level.as_i32()
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// One row of `_logs`, serialized exactly like PocketBase's `Log` model
/// (`{"id","created","level","message","data"}`).
///
/// ```
/// use ferrobase_jobs::logs::{LogEntry, LogLevel};
///
/// let entry = LogEntry::new(LogLevel::Warn, "slow query")
///     .with_data("duration", 1200)
///     .with_data("type", "request");
///
/// assert_eq!(entry.level, 4);
/// assert_eq!(entry.json_value()["data"]["duration"], 1200);
/// assert!(entry.json_value().get("updated").is_none());
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    /// Record id (`r` + 14 hex characters when generated by SQLite).
    #[serde(default)]
    pub id: String,
    /// Creation timestamp in PocketBase's layout.
    #[serde(default)]
    pub created: String,
    /// Not part of PocketBase's `_logs` schema; always `None` when read from
    /// the database. Kept for envelope compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// Severity (`slog` level integer).
    pub level: i32,
    /// Human readable message (truncated to 8000 bytes on insert).
    #[serde(default)]
    pub message: String,
    /// Structured payload; written as a JSON column and truncated above
    /// `Settings.Logs.MaxDataSize`.
    #[serde(default)]
    pub data: Map<String, Value>,
}

impl Default for LogEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            created: String::new(),
            updated: None,
            level: LogLevel::Info.as_i32(),
            message: String::new(),
            data: Map::new(),
        }
    }
}

impl LogEntry {
    /// Creates an entry with the given level and message.
    ///
    /// `id` and `created` are left empty so SQLite applies PocketBase's
    /// column defaults (`r<14 hex>` and `strftime('%Y-%m-%d %H:%M:%fZ')`).
    pub fn new(level: LogLevel, message: impl Into<String>) -> Self {
        Self {
            level: level.as_i32(),
            message: message.into(),
            ..Self::default()
        }
    }

    /// Builder: sets the numeric level (custom levels are allowed).
    pub fn with_level(mut self, level: LogLevel) -> Self {
        self.level = level.as_i32();
        self
    }

    /// Builder: overrides the id.
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    /// Builder: overrides the creation timestamp.
    pub fn with_created(mut self, created: DateTime<Utc>) -> Self {
        self.created = datetime::format_datetime(&created);
        self
    }

    /// Builder: adds one `data` attribute.
    pub fn with_data(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.data.insert(key.into(), value.into());
        self
    }

    /// Builder: replaces the whole `data` payload.
    pub fn with_data_map(mut self, data: Map<String, Value>) -> Self {
        self.data = data;
        self
    }

    /// The named level, when the integer matches one of the four slog levels.
    pub fn level_enum(&self) -> Option<LogLevel> {
        LogLevel::from_i32(self.level)
    }

    /// The parsed creation timestamp.
    pub fn created_at(&self) -> Option<DateTime<Utc>> {
        datetime::parse_datetime(&self.created)
    }

    /// Serializes the entry to the JSON shape returned by `/api/logs`.
    pub fn json_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Applies PocketBase's message/data truncation rules and returns the
    /// values that go into the database.
    ///
    /// - `message` is cut at [`DEFAULT_MAX_MESSAGE_SIZE`] bytes (on a char
    ///   boundary);
    /// - `data` is cut to `max_data_size` bytes (when non-zero, otherwise
    ///   [`DEFAULT_MAX_DATA_SIZE`]) by dropping trailing attributes in
    ///   lexicographic order and adding `"__pb_truncated__": true`, which is
    ///   the observable equivalent of Go's stream decode of a truncated JSON
    ///   buffer.
    pub fn db_export(&self, max_data_size: i64) -> crate::Result<LogDbRow> {
        let message = truncate_utf8(&self.message, DEFAULT_MAX_MESSAGE_SIZE);

        let data = if self.data.is_empty() {
            "{}".to_string()
        } else {
            let limit = if max_data_size <= 0 {
                DEFAULT_MAX_DATA_SIZE
            } else {
                max_data_size
            };
            truncate_json_object(&self.data, limit)?
        };

        Ok(LogDbRow {
            id: (!self.id.is_empty()).then(|| self.id.clone()),
            created: (!self.created.is_empty()).then(|| self.created.clone()),
            level: self.level,
            message,
            data,
        })
    }
}

/// The database representation of a [`LogEntry`] after truncation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogDbRow {
    /// `None` lets SQLite generate the id.
    pub id: Option<String>,
    /// `None` lets SQLite generate the timestamp.
    pub created: Option<String>,
    /// Severity integer.
    pub level: i32,
    /// Truncated message.
    pub message: String,
    /// Serialized (possibly truncated) JSON payload.
    pub data: String,
}

/// Truncates a string to at most `max_bytes`, on a UTF-8 char boundary.
fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }

    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

/// Serializes a JSON object, dropping attributes until it fits `limit` bytes.
fn truncate_json_object(data: &Map<String, Value>, limit: i64) -> crate::Result<String> {
    let limit = usize::try_from(limit.max(0)).unwrap_or(usize::MAX);
    let serialized = serde_json::to_string(data)?;
    if serialized.len() <= limit {
        return Ok(serialized);
    }

    let mut sorted: Vec<(&String, &Value)> = data.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));

    let mut kept = Map::new();
    for (key, value) in &sorted {
        kept.insert((*key).clone(), (*value).clone());
        kept.insert(TRUNCATED_MARKER.to_string(), Value::Bool(true));

        let candidate = serde_json::to_string(&kept)?;
        if candidate.len() > limit {
            kept.remove(*key);
            break;
        }
    }

    kept.insert(TRUNCATED_MARKER.to_string(), Value::Bool(true));
    Ok(serde_json::to_string(&kept)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_match_go_slog_values() {
        assert_eq!(LogLevel::Debug.as_i32(), -4);
        assert_eq!(LogLevel::Info.as_i32(), 0);
        assert_eq!(LogLevel::Warn.as_i32(), 4);
        assert_eq!(LogLevel::Error.as_i32(), 8);

        assert_eq!(LogLevel::from_i32(4), Some(LogLevel::Warn));
        assert_eq!(LogLevel::from_i32(1), None);
        assert_eq!(LogLevel::from_name("warning"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::from_name("ERROR"), Some(LogLevel::Error));
        assert_eq!(LogLevel::from_name("trace"), None);
        assert_eq!(LogLevel::Warn.label(), "WARN");
    }

    #[test]
    fn json_shape_matches_pocketbase_log_model() {
        let entry = LogEntry::new(LogLevel::Info, "hello")
            .with_id("r1234567890abcd")
            .with_data("type", "request")
            .with_data("status", 200);

        let value = entry.json_value();
        assert_eq!(value["id"], "r1234567890abcd");
        assert_eq!(value["level"], 0);
        assert_eq!(value["message"], "hello");
        assert_eq!(value["data"]["type"], "request");
        assert_eq!(value["data"]["status"], 200);
        assert!(
            value.get("updated").is_none(),
            "_logs has no updated column, so the field must not be serialized"
        );
    }

    #[test]
    fn db_export_truncates_long_messages_on_char_boundaries() {
        let entry = LogEntry::new(LogLevel::Error, "é".repeat(5000));
        let row = entry.db_export(0).unwrap();
        assert!(row.message.len() <= DEFAULT_MAX_MESSAGE_SIZE);
        assert!(row.message.is_char_boundary(row.message.len()));

        let short = LogEntry::new(LogLevel::Info, "short").db_export(0).unwrap();
        assert_eq!(short.message, "short");
        assert!(short.id.is_none());
        assert!(short.created.is_none());
    }

    #[test]
    fn db_export_truncates_large_data_and_marks_it() {
        let mut entry = LogEntry::new(LogLevel::Info, "big");
        for index in 0..50 {
            entry = entry.with_data(format!("key_{index:02}"), "x".repeat(100));
        }

        let row = entry.db_export(512).unwrap();
        assert!(
            row.data.len() <= 512,
            "data payload was {} bytes",
            row.data.len()
        );

        let parsed: Value = serde_json::from_str(&row.data).unwrap();
        assert_eq!(parsed[TRUNCATED_MARKER], true);
        assert!(parsed.as_object().unwrap().len() > 1);

        // A payload that fits is stored untouched.
        let small = LogEntry::new(LogLevel::Info, "small").with_data("a", 1);
        let row = small.db_export(DEFAULT_MAX_DATA_SIZE).unwrap();
        assert_eq!(row.data, r#"{"a":1}"#);
    }

    #[test]
    fn ddl_matches_the_aux_init_migration() {
        assert!(
            LOGS_TABLE_DDL.contains("TEXT PRIMARY KEY DEFAULT ('r'||lower(hex(randomblob(7))))")
        );
        assert!(LOGS_TABLE_DDL.contains("`level`   INTEGER DEFAULT 0 NOT NULL"));
        assert!(!LOGS_TABLE_DDL.contains("{{"));
        assert!(!LOGS_TABLE_DDL.contains("[["));
        assert!(LOGS_INDEXES_DDL.contains("idx_logs_level"));
        assert!(LOGS_INDEXES_DDL.contains("idx_logs_message"));
        assert!(LOGS_INDEXES_DDL.contains("idx_logs_created_hour"));
        assert!(!LOGS_TABLE_DDL.contains("updated"));
    }
}
