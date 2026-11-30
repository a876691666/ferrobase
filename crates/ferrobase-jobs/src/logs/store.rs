//! rusqlite helpers for the `_logs` table.
//!
//! These functions operate on any `rusqlite::Connection`; in PocketBase the
//! table lives in the **auxiliary** database (`pb_data/auxiliary.db`), so the
//! integration layer should hand over the aux connection.
//!
//! ```no_run
//! use ferrobase_jobs::logs::{LogEntry, LogLevel, LogStore};
//!
//! # fn example(conn: &rusqlite::Connection) -> ferrobase_jobs::Result<()> {
//! let store = LogStore::new(conn);
//! store.ensure_schema()?;
//!
//! store.insert(&LogEntry::new(LogLevel::Info, "server started").with_data("port", 8090))?;
//!
//! let recent = store.list(&Default::default())?;
//! assert_eq!(recent.len(), 1);
//! # Ok(())
//! # }
//! ```

use chrono::{DateTime, Utc};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::datetime;
use crate::error::{JobsError, Result};
use crate::logs::model::{
    DEFAULT_MAX_DATA_SIZE, LOGS_INDEXES_DDL, LOGS_TABLE_DDL, LOGS_TABLE_NAME, LogDbRow, LogEntry,
};

/// One `ORDER BY` clause of [`LogStore::list`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogSortField {
    /// Column to sort by (`id`, `created`, `level`, `message` or `data`).
    pub column: LogSortColumn,
    /// `true` for `DESC`.
    pub descending: bool,
}

/// The sortable `_logs` columns (PocketBase's `logFilterFields`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSortColumn {
    /// Log id.
    Id,
    /// Creation timestamp.
    Created,
    /// slog level.
    Level,
    /// Log message.
    Message,
    /// Raw JSON payload column.
    Data,
    /// SQLite `rowid` (`@rowid`).
    RowId,
    /// Random order (`@random`).
    Random,
}

impl LogSortColumn {
    fn sql(self) -> &'static str {
        match self {
            Self::Id => "`id`",
            Self::Created => "`created`",
            Self::Level => "`level`",
            Self::Message => "`message`",
            Self::Data => "`data`",
            Self::RowId => "`rowid`",
            Self::Random => "RANDOM()",
        }
    }
}

/// Sort order for [`LogStore::list`].
///
/// Go's `search.Provider` emits no `ORDER BY` when `?sort=` is absent, so
/// SQLite returns rows in `rowid` (insertion) order; with an explicit `level`
/// sort it scans the `level` index, whose equal-level entries are ordered by
/// `rowid` in the same direction as the scan. The variants below reproduce both
/// behaviors, including multi-column `sort=-created,level`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogOrder {
    fields: Vec<LogSortField>,
}

impl LogOrder {
    /// No explicit sort: insertion order (`rowid` ascending).
    #[must_use]
    pub fn natural() -> Self {
        Self::default()
    }

    /// Builds an order from resolved `(column, descending)` clauses.
    #[must_use]
    pub fn from_clauses(clauses: Vec<(&'static str, bool)>) -> Self {
        let fields = clauses
            .into_iter()
            .filter_map(|(column, descending)| {
                let column = match column {
                    "`id`" | "id" => LogSortColumn::Id,
                    "`created`" | "created" => LogSortColumn::Created,
                    "`level`" | "level" => LogSortColumn::Level,
                    "`message`" | "message" => LogSortColumn::Message,
                    "`data`" | "data" => LogSortColumn::Data,
                    "`rowid`" | "rowid" | "_rowid_" | "@rowid" => LogSortColumn::RowId,
                    "@random" => LogSortColumn::Random,
                    _ => return None,
                };
                Some(LogSortField { column, descending })
            })
            .collect();
        Self { fields }
    }

    /// Whether the order falls back to `rowid`.
    #[must_use]
    pub fn is_natural(&self) -> bool {
        self.fields.is_empty()
    }

    /// Renders the `ORDER BY` body.
    fn sql(&self) -> String {
        if self.fields.is_empty() {
            return "`rowid` ASC".to_owned();
        }

        // Keep the historical `rowid` tie-break for the single `created`/`level`
        // sorts: it reproduces SQLite's index/table scan order for equal keys.
        if self.fields.len() == 1 {
            let field = self.fields[0];
            match field.column {
                LogSortColumn::Created | LogSortColumn::Level => {
                    let direction = if field.descending { "DESC" } else { "ASC" };
                    return format!("{} {direction}, `rowid` {direction}", field.column.sql());
                }
                _ => {
                    let direction = if field.descending { "DESC" } else { "ASC" };
                    return format!("{} {direction}", field.column.sql());
                }
            }
        }

        self.fields
            .iter()
            .map(|field| {
                if field.column == LogSortColumn::Random {
                    return "RANDOM()".to_owned();
                }
                let direction = if field.descending { "DESC" } else { "ASC" };
                format!("{} {direction}", field.column.sql())
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// A simple, bound-parameter log query.
///
/// PocketBase's `/api/logs` accepts the full filter DSL; `ferrobase-api`
/// compiles it with `ferrobase-filter` and stores the rendered predicate in
/// [`LogQuery::predicate`]. All values are bound, never interpolated.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogQuery {
    /// Exact level match.
    pub level: Option<i32>,
    /// Minimum level (inclusive), e.g. `4` for warnings and errors.
    pub min_level: Option<i32>,
    /// Maximum level (inclusive).
    pub max_level: Option<i32>,
    /// Substring match on `message` (`LIKE %term%`).
    pub search: Option<String>,
    /// Exclude entries whose `data.auth` equals this value.
    pub auth_not: Option<String>,
    /// Lower bound on `created` (inclusive).
    pub created_from: Option<DateTime<Utc>>,
    /// Upper bound on `created` (inclusive).
    pub created_to: Option<DateTime<Utc>>,
    /// Raw `?filter=` predicate compiled to SQL (already parenthesized, with
    /// `?` placeholders) and its bound values, in placeholder order.
    pub predicate: Option<(String, Vec<Value>)>,
    /// Page size (`None` = no limit).
    pub limit: Option<u32>,
    /// Page offset.
    pub offset: i64,
    /// Sort order.
    pub order: LogOrder,
}

impl LogQuery {
    /// Builder: exact level.
    pub fn with_level(mut self, level: i32) -> Self {
        self.level = Some(level);
        self
    }

    /// Builder: minimum level.
    pub fn with_min_level(mut self, level: i32) -> Self {
        self.min_level = Some(level);
        self
    }

    /// Builder: message search term.
    pub fn with_search(mut self, term: impl Into<String>) -> Self {
        self.search = Some(term.into());
        self
    }

    /// Builder: creation window.
    pub fn created_between(mut self, from: DateTime<Utc>, to: DateTime<Utc>) -> Self {
        self.created_from = Some(from);
        self.created_to = Some(to);
        self
    }

    /// Builder: page size.
    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Builder: page offset.
    pub fn with_offset(mut self, offset: i64) -> Self {
        self.offset = offset;
        self
    }

    /// Builder: sort order.
    pub fn with_order(mut self, order: LogOrder) -> Self {
        self.order = order;
        self
    }

    /// Builds the `WHERE` fragment and its bound parameters.
    fn filter(&self) -> (String, Vec<SqlValue>) {
        let mut clauses: Vec<String> = Vec::new();
        let mut params: Vec<SqlValue> = Vec::new();

        if let Some(level) = self.level {
            clauses.push("`level` = ?".to_owned());
            params.push(SqlValue::Integer(i64::from(level)));
        }
        if let Some(min_level) = self.min_level {
            clauses.push("`level` >= ?".to_owned());
            params.push(SqlValue::Integer(i64::from(min_level)));
        }
        if let Some(max_level) = self.max_level {
            clauses.push("`level` <= ?".to_owned());
            params.push(SqlValue::Integer(i64::from(max_level)));
        }
        if let Some(search) = self.search.as_ref().filter(|term| !term.is_empty()) {
            clauses.push("`message` LIKE ?".to_owned());
            params.push(SqlValue::Text(format!("%{search}%")));
        }
        if let Some(auth) = self.auth_not.as_ref().filter(|value| !value.is_empty()) {
            clauses.push("json_extract(`data`, '$.auth') IS NOT ?".to_owned());
            params.push(SqlValue::Text(auth.clone()));
        }
        if let Some(from) = self.created_from {
            clauses.push("`created` >= ?".to_owned());
            params.push(SqlValue::Text(datetime::format_datetime(&from)));
        }
        if let Some(to) = self.created_to {
            clauses.push("`created` <= ?".to_owned());
            params.push(SqlValue::Text(datetime::format_datetime(&to)));
        }
        if let Some((sql, values)) = self
            .predicate
            .as_ref()
            .filter(|(sql, _)| !sql.trim().is_empty())
        {
            clauses.push(format!("({sql})"));
            params.extend(values.iter().map(json_to_sql_value));
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };

        (where_sql, params)
    }
}

/// Converts a filter parameter to a bound SQLite value.
fn json_to_sql_value(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
        Value::Number(number) => number
            .as_i64()
            .map(SqlValue::Integer)
            .or_else(|| number.as_f64().map(SqlValue::Real))
            .unwrap_or(SqlValue::Null),
        Value::String(text) => SqlValue::Text(text.clone()),
        Value::Array(_) | Value::Object(_) => SqlValue::Text(value.to_string()),
    }
}

/// Hourly log count, matching PocketBase's `LogsStatsItem`
/// (`{"date": "2026-01-02 03:00:00.000Z", "total": 12}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogsStats {
    /// Hour bucket in PocketBase's date layout.
    pub date: String,
    /// Number of logs in the bucket.
    pub total: i64,
}

/// Data retention rules applied by [`LogStore::cleanup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Delete rows older than this many days.
    ///
    /// `0` deletes every row, matching PocketBase where `Settings.Logs.MaxDays
    /// = 0` disables logging and trims the existing table.
    pub max_days: i64,
    /// Delete rows below this level (`None` keeps every level).
    pub min_level: Option<i32>,
    /// Keep at most this many newest rows (`None` = no row cap).
    pub max_rows: Option<i64>,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            // PocketBase's default `Settings.Logs.MaxDays`.
            max_days: 5,
            min_level: None,
            max_rows: None,
        }
    }
}

/// Reads and writes `_logs` rows on a [`Connection`].
#[derive(Debug, Clone, Copy)]
pub struct LogStore<'a> {
    connection: &'a Connection,
    max_data_size: i64,
}

impl<'a> LogStore<'a> {
    /// Creates a store over `connection`.
    pub fn new(connection: &'a Connection) -> Self {
        Self {
            connection,
            max_data_size: DEFAULT_MAX_DATA_SIZE,
        }
    }

    /// Builder: overrides `Settings.Logs.MaxDataSize` (0 falls back to the
    /// ~16kb default).
    pub fn with_max_data_size(mut self, max_data_size: i64) -> Self {
        self.max_data_size = max_data_size;
        self
    }

    /// The underlying connection.
    pub fn connection(&self) -> &'a Connection {
        self.connection
    }

    /// Creates the `_logs` table and indexes when missing (idempotent).
    pub fn ensure_schema(&self) -> Result<()> {
        ensure_logs_table(self.connection)
    }

    /// Inserts one entry and returns its id.
    ///
    /// Empty `id`/`created` values are delegated to PocketBase's column
    /// defaults. Message/data truncation is applied first (see
    /// [`LogEntry::db_export`]).
    pub fn insert(&self, entry: &LogEntry) -> Result<String> {
        let row = entry.db_export(self.max_data_size)?;
        insert_row(self.connection, &row)
    }

    /// Inserts many entries in one transaction (falls back to sequential
    /// inserts when the caller already opened a transaction).
    pub fn insert_batch(&self, entries: &[LogEntry]) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }

        let rows = entries
            .iter()
            .map(|entry| entry.db_export(self.max_data_size))
            .collect::<Result<Vec<_>>>()?;

        if self.connection.is_autocommit() {
            let transaction = self.connection.unchecked_transaction()?;
            for row in &rows {
                insert_row(&transaction, row)?;
            }
            transaction.commit()?;
        } else {
            for row in &rows {
                insert_row(self.connection, row)?;
            }
        }

        Ok(rows.len())
    }

    /// Finds one entry by id.
    pub fn find(&self, id: &str) -> Result<Option<LogEntry>> {
        let entry = self
            .connection
            .query_row(
                &format!(
                    "SELECT `id`, `created`, `level`, `message`, `data` FROM `{LOGS_TABLE_NAME}` WHERE `id` = ?1 LIMIT 1"
                ),
                [id],
                row_to_entry,
            )
            .optional()?;
        Ok(entry)
    }

    /// Lists entries matching `query`.
    pub fn list(&self, query: &LogQuery) -> Result<Vec<LogEntry>> {
        let (where_sql, mut params) = query.filter();

        let mut sql = format!(
            "SELECT `id`, `created`, `level`, `message`, `data` FROM `{LOGS_TABLE_NAME}`{where_sql} ORDER BY {}",
            query.order.sql()
        );

        match query.limit {
            Some(limit) => {
                sql.push_str(" LIMIT ?");
                params.push(SqlValue::Integer(i64::from(limit)));
            }
            None if query.offset > 0 => sql.push_str(" LIMIT -1"),
            None => {}
        }
        if query.offset > 0 {
            sql.push_str(" OFFSET ?");
            params.push(SqlValue::Integer(query.offset));
        }

        let mut statement = self.connection.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(params.iter()), row_to_entry)?;

        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// Counts entries matching `query` (ignoring limit/offset).
    pub fn count(&self, query: &LogQuery) -> Result<i64> {
        let (where_sql, params) = query.filter();
        let sql = format!("SELECT count(*) FROM `{LOGS_TABLE_NAME}`{where_sql}");

        let total = self
            .connection
            .query_row(&sql, params_from_iter(params.iter()), |row| row.get(0))?;
        Ok(total)
    }

    /// Total number of stored logs.
    pub fn total(&self) -> Result<i64> {
        self.count(&LogQuery::default())
    }

    /// Hourly log counts (`GET /api/logs/stats`), matching the filter first.
    pub fn stats(&self, query: &LogQuery) -> Result<Vec<LogsStats>> {
        let (where_sql, params) = query.filter();
        let sql = format!(
            "SELECT strftime('%Y-%m-%d %H:00:00', `created`) as `date`, count(`id`) as `total` \
             FROM `{LOGS_TABLE_NAME}`{where_sql} GROUP BY `date` ORDER BY `date` ASC"
        );

        let mut statement = self.connection.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(params.iter()), |row| {
            let raw_date: String = row.get(0)?;
            let total: i64 = row.get(1)?;
            let date = datetime::parse_datetime(&raw_date)
                .map(|parsed| datetime::format_datetime(&parsed))
                .unwrap_or(raw_date);
            Ok(LogsStats { date, total })
        })?;

        let mut stats = Vec::new();
        for row in rows {
            stats.push(row?);
        }
        Ok(stats)
    }

    /// Deletes every row (`DELETE /api/logs`) and returns how many were
    /// removed.
    pub fn truncate(&self) -> Result<usize> {
        let deleted = self
            .connection
            .execute(&format!("DELETE FROM `{LOGS_TABLE_NAME}`"), [])?;
        Ok(deleted)
    }

    /// Deletes rows created at or before `before` (PocketBase uses `<=`).
    pub fn delete_created_before(&self, before: DateTime<Utc>) -> Result<usize> {
        let formatted = datetime::format_datetime(&before);
        let deleted = self.connection.execute(
            &format!("DELETE FROM `{LOGS_TABLE_NAME}` WHERE `created` <= ?1"),
            [&formatted],
        )?;
        Ok(deleted)
    }

    /// Deletes rows older than `days` days relative to `now`.
    ///
    /// `days <= 0` deletes everything created at or before `now` (PocketBase's
    /// `Settings.Logs.MaxDays = 0` behavior).
    pub fn delete_older_than_days(&self, days: i64, now: DateTime<Utc>) -> Result<usize> {
        if days <= 0 {
            return self.delete_created_before(now);
        }
        let before = now - chrono::Duration::days(days);
        self.delete_created_before(before)
    }

    /// Deletes rows below `min_level`.
    pub fn delete_below_level(&self, min_level: i32) -> Result<usize> {
        let deleted = self.connection.execute(
            &format!("DELETE FROM `{LOGS_TABLE_NAME}` WHERE `level` < ?1"),
            [i64::from(min_level)],
        )?;
        Ok(deleted)
    }

    /// Keeps only the `keep` newest rows.
    pub fn delete_all_but_newest(&self, keep: i64) -> Result<usize> {
        if keep <= 0 {
            return self.truncate();
        }
        let deleted = self.connection.execute(
            &format!(
                "DELETE FROM `{LOGS_TABLE_NAME}` WHERE `id` NOT IN \
                 (SELECT `id` FROM `{LOGS_TABLE_NAME}` ORDER BY `created` DESC, `id` DESC LIMIT ?1)"
            ),
            [keep],
        )?;
        Ok(deleted)
    }

    /// Applies a [`RetentionPolicy`] and returns the total number of deleted
    /// rows.
    pub fn cleanup(&self, policy: &RetentionPolicy, now: DateTime<Utc>) -> Result<usize> {
        let mut deleted = self.delete_older_than_days(policy.max_days, now)?;

        if let Some(min_level) = policy.min_level {
            deleted += self.delete_below_level(min_level)?;
        }
        if let Some(max_rows) = policy.max_rows {
            deleted += self.delete_all_but_newest(max_rows)?;
        }

        Ok(deleted)
    }

    /// Runs `VACUUM` to release disk space after a large delete.
    ///
    /// Only works outside an explicit transaction (SQLite restriction).
    pub fn vacuum(&self) -> Result<()> {
        if !self.connection.is_autocommit() {
            return Err(JobsError::Logs(
                "cannot VACUUM inside a transaction".to_string(),
            ));
        }
        self.connection.execute_batch("VACUUM;")?;
        Ok(())
    }
}

/// Creates the `_logs` table and its indexes on `connection`.
pub fn ensure_logs_table(connection: &Connection) -> Result<()> {
    connection.execute_batch(&format!("{LOGS_TABLE_DDL}\n{LOGS_INDEXES_DDL}"))?;
    Ok(())
}

/// Inserts one prepared row and returns its id.
fn insert_row(connection: &Connection, row: &LogDbRow) -> Result<String> {
    let mut columns: Vec<&str> = vec!["`level`", "`message`", "`data`"];
    let mut params: Vec<SqlValue> = vec![
        SqlValue::Integer(i64::from(row.level)),
        SqlValue::Text(row.message.clone()),
        SqlValue::Text(row.data.clone()),
    ];

    if let Some(id) = &row.id {
        columns.push("`id`");
        params.push(SqlValue::Text(id.clone()));
    }
    if let Some(created) = &row.created {
        columns.push("`created`");
        params.push(SqlValue::Text(created.clone()));
    }

    let placeholders = vec!["?"; columns.len()].join(", ");
    let sql = format!(
        "INSERT INTO `{LOGS_TABLE_NAME}` ({}) VALUES ({placeholders})",
        columns.join(", ")
    );

    connection.execute(&sql, params_from_iter(params.iter()))?;

    match &row.id {
        Some(id) => Ok(id.clone()),
        None => {
            let rowid = connection.last_insert_rowid();
            let id = connection.query_row(
                &format!("SELECT `id` FROM `{LOGS_TABLE_NAME}` WHERE rowid = ?1"),
                [rowid],
                |row| row.get(0),
            )?;
            Ok(id)
        }
    }
}

/// Maps a `_logs` row to a [`LogEntry`].
fn row_to_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<LogEntry> {
    let data_raw: Option<String> = row.get(4)?;
    let data: Map<String, Value> = data_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();

    Ok(LogEntry {
        id: row.get(0)?,
        created: row.get(1)?,
        updated: None,
        level: row.get(2)?,
        message: row.get(3)?,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logs::model::LogLevel;
    use chrono::TimeZone;

    fn connection() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        ensure_logs_table(&connection).unwrap();
        connection
    }

    fn at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
            .unwrap()
    }

    #[test]
    fn schema_insert_and_find_with_defaults() {
        let connection = connection();
        let store = LogStore::new(&connection);

        let id = store
            .insert(&LogEntry::new(LogLevel::Info, "server started").with_data("port", 8090))
            .unwrap();

        // SQLite default id: 'r' + 14 lowercase hex characters.
        assert_eq!(id.len(), 15);
        assert!(id.starts_with('r'));
        assert!(
            id[1..]
                .chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        );

        let entry = store.find(&id).unwrap().expect("entry");
        assert_eq!(entry.id, id);
        assert_eq!(entry.level, 0);
        assert_eq!(entry.message, "server started");
        assert_eq!(entry.data["port"], 8090);
        assert!(
            entry.created_at().is_some(),
            "created must parse: {:?}",
            entry.created
        );
        assert!(entry.created.ends_with('Z'));

        assert!(store.find("rdoesnotexist").unwrap().is_none());
        assert_eq!(store.total().unwrap(), 1);
    }

    #[test]
    fn inserts_respect_explicit_id_and_created() {
        let connection = connection();
        let store = LogStore::new(&connection);

        let id = store
            .insert(
                &LogEntry::new(LogLevel::Warn, "explicit")
                    .with_id("rcustom1")
                    .with_created(at(2026, 1, 1, 10, 0)),
            )
            .unwrap();

        assert_eq!(id, "rcustom1");
        let entry = store.find("rcustom1").unwrap().unwrap();
        assert_eq!(entry.created, "2026-01-01 10:00:00.000Z");
    }

    #[test]
    fn queries_filter_sort_and_paginate() {
        let connection = connection();
        let store = LogStore::new(&connection);

        let entries = [
            LogEntry::new(LogLevel::Debug, "alpha debug").with_created(at(2026, 1, 1, 8, 0)),
            LogEntry::new(LogLevel::Info, "beta info").with_created(at(2026, 1, 1, 9, 0)),
            LogEntry::new(LogLevel::Warn, "gamma warn").with_created(at(2026, 1, 1, 10, 0)),
            LogEntry::new(LogLevel::Error, "delta error").with_created(at(2026, 1, 1, 11, 0)),
        ];
        for entry in &entries {
            store.insert(entry).unwrap();
        }

        // Default: no ORDER BY, i.e. insertion (`rowid`) order like Go.
        let all = store.list(&LogQuery::default()).unwrap();
        assert_eq!(
            all.iter()
                .map(|entry| entry.message.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha debug", "beta info", "gamma warn", "delta error"]
        );

        // Newest first.
        let desc = store
            .list(&LogQuery::default().with_order(LogOrder::from_clauses(vec![("created", true)])))
            .unwrap();
        assert_eq!(
            desc.iter()
                .map(|entry| entry.message.as_str())
                .collect::<Vec<_>>(),
            vec!["delta error", "gamma warn", "beta info", "alpha debug"]
        );

        // Oldest first.
        let asc = store
            .list(&LogQuery::default().with_order(LogOrder::from_clauses(vec![("created", false)])))
            .unwrap();
        assert_eq!(asc[0].message, "alpha debug");

        // Exact level.
        assert_eq!(
            store
                .list(&LogQuery::default().with_level(4))
                .unwrap()
                .len(),
            1
        );

        // Minimum level (warn + error).
        assert_eq!(
            store
                .list(&LogQuery::default().with_min_level(4))
                .unwrap()
                .len(),
            2
        );

        // Message search.
        let search = store
            .list(&LogQuery::default().with_search("warn"))
            .unwrap();
        assert_eq!(search.len(), 1);
        assert_eq!(search[0].message, "gamma warn");

        // Creation window.
        let window = store
            .list(
                &LogQuery::default().created_between(at(2026, 1, 1, 9, 30), at(2026, 1, 1, 11, 0)),
            )
            .unwrap();
        assert_eq!(window.len(), 2);

        // Pagination.
        let page = store
            .list(&LogQuery::default().with_limit(2).with_offset(2))
            .unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].message, "gamma warn");

        // Counts ignore limit/offset.
        assert_eq!(store.count(&LogQuery::default().with_limit(1)).unwrap(), 4);
    }

    #[test]
    fn stats_group_by_hour() {
        let connection = connection();
        let store = LogStore::new(&connection);

        for minute in [0, 5, 30, 59] {
            store
                .insert(
                    &LogEntry::new(LogLevel::Info, "tick").with_created(at(2026, 1, 1, 10, minute)),
                )
                .unwrap();
        }
        store
            .insert(&LogEntry::new(LogLevel::Info, "next hour").with_created(at(2026, 1, 1, 11, 0)))
            .unwrap();

        let stats = store.stats(&LogQuery::default()).unwrap();
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].date, "2026-01-01 10:00:00.000Z");
        assert_eq!(stats[0].total, 4);
        assert_eq!(stats[1].date, "2026-01-01 11:00:00.000Z");
        assert_eq!(stats[1].total, 1);

        // Filtered stats.
        let filtered = store.stats(&LogQuery::default().with_min_level(4)).unwrap();
        assert!(filtered.is_empty());
    }

    #[test]
    fn retention_by_days_level_and_rows() {
        let connection = connection();
        let store = LogStore::new(&connection);
        let now = at(2026, 1, 10, 12, 0);

        for day in 1..=9 {
            store
                .insert(
                    &LogEntry::new(LogLevel::Info, format!("day {day}"))
                        .with_created(at(2026, 1, day, 0, 0)),
                )
                .unwrap();
        }
        assert_eq!(store.total().unwrap(), 9);

        // Keep the last 5 days: rows at/before Jan 5 12:00 are removed.
        let deleted = store.delete_older_than_days(5, now).unwrap();
        assert_eq!(deleted, 5);
        assert_eq!(store.total().unwrap(), 4);

        // Drop below warn (all remaining are info -> all deleted).
        store
            .insert(&LogEntry::new(LogLevel::Error, "boom").with_created(at(2026, 1, 9, 1, 0)))
            .unwrap();
        let deleted = store.delete_below_level(4).unwrap();
        assert_eq!(deleted, 4);
        assert_eq!(store.total().unwrap(), 1);

        // Row cap.
        for index in 0..10 {
            store
                .insert(
                    &LogEntry::new(LogLevel::Info, format!("row {index}"))
                        .with_created(at(2026, 1, 9, 2, index)),
                )
                .unwrap();
        }
        store.delete_all_but_newest(3).unwrap();
        assert_eq!(store.total().unwrap(), 3);
        let remaining = store.list(&LogQuery::default()).unwrap();
        assert_eq!(
            remaining
                .iter()
                .map(|entry| entry.message.as_str())
                .collect::<Vec<_>>(),
            vec!["row 7", "row 8", "row 9"]
        );

        // max_days = 0 wipes everything (PocketBase MaxDays=0 semantics).
        store
            .cleanup(
                &RetentionPolicy {
                    max_days: 0,
                    min_level: None,
                    max_rows: None,
                },
                now,
            )
            .unwrap();
        assert_eq!(store.total().unwrap(), 0);
    }

    #[test]
    fn batch_insert_and_truncate() {
        let connection = connection();
        let store = LogStore::new(&connection);

        let entries: Vec<LogEntry> = (0..5)
            .map(|index| LogEntry::new(LogLevel::Info, format!("batch {index}")))
            .collect();
        assert_eq!(store.insert_batch(&entries).unwrap(), 5);
        assert_eq!(store.total().unwrap(), 5);

        assert_eq!(store.truncate().unwrap(), 5);
        assert_eq!(store.total().unwrap(), 0);

        // VACUUM is allowed in autocommit mode and must not fail on an empty table.
        store.vacuum().unwrap();
    }

    #[test]
    fn insert_truncates_oversized_payloads() {
        let connection = connection();
        let store = LogStore::new(&connection).with_max_data_size(256);

        let mut entry = LogEntry::new(LogLevel::Info, "x".repeat(9000));
        for index in 0..20 {
            entry = entry.with_data(format!("k{index}"), "y".repeat(64));
        }

        let id = store.insert(&entry).unwrap();
        let stored = store.find(&id).unwrap().unwrap();

        assert_eq!(stored.message.len(), 8000);
        assert!(
            stored.data.len() <= 256,
            "data was {} bytes",
            stored.data.len()
        );
        assert_eq!(stored.data[crate::logs::model::TRUNCATED_MARKER], true);
    }

    #[test]
    fn vacuum_inside_transaction_is_rejected() {
        let mut connection = connection();
        let transaction = connection.transaction().unwrap();
        let store = LogStore::new(&transaction);
        assert!(matches!(store.vacuum(), Err(JobsError::Logs(_))));
    }
}
