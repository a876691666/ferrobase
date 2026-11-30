//! Logs tests over the public API: DDL compatibility with an existing
//! PocketBase auxiliary database, CRUD/query helpers, stats and retention.

use chrono::{DateTime, TimeZone, Utc};
use ferrobase_jobs::JobsError;
use ferrobase_jobs::logs::{
    LOGS_TABLE_DDL, LogEntry, LogLevel, LogQuery, LogStore, RetentionPolicy, ensure_logs_table,
};
use rusqlite::Connection;

fn at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
        .unwrap()
}

fn memory_store() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    ensure_logs_table(&connection).unwrap();
    connection
}

#[test]
fn reads_and_writes_an_existing_pocketbase_logs_table() {
    // Simulate a pb_data/auxiliary.db created by the real migration.
    let connection = memory_store();
    connection
        .execute_batch(
            r#"INSERT INTO `_logs` (`level`, `message`, `data`)
               VALUES (8, 'legacy error', '{"type":"request","status":500}');
               INSERT INTO `_logs` (`level`, `message`)
               VALUES (0, 'legacy info');"#,
        )
        .unwrap();

    let store = LogStore::new(&connection);
    assert_eq!(store.total().unwrap(), 2);

    let entries = store.list(&LogQuery::default()).unwrap();
    assert_eq!(entries.len(), 2);

    let error = entries
        .iter()
        .find(|entry| entry.message == "legacy error")
        .expect("error row");
    assert_eq!(error.level, 8);
    assert_eq!(error.data["status"], 500);
    assert!(error.created_at().is_some());

    let info = entries
        .iter()
        .find(|entry| entry.message == "legacy info")
        .expect("info row");
    assert_eq!(info.level, 0);
    assert_eq!(info.data.len(), 0, "empty data decodes to an empty map");

    // The id default is PocketBase's `r<14 hex>`.
    assert_eq!(error.id.len(), 15);
    assert!(error.id.starts_with('r'));

    // JSON returned by /api/logs carries exactly these fields.
    let json = serde_json::to_value(error).unwrap();
    assert_eq!(json["level"], 8);
    assert_eq!(json["message"], "legacy error");
    assert!(json.get("updated").is_none());
    assert!(json["id"].as_str().unwrap().starts_with('r'));
}

#[test]
fn insert_query_and_stats_flow() {
    let connection = memory_store();
    let store = LogStore::new(&connection);

    let id = store
        .insert(
            &LogEntry::new(LogLevel::Debug, "boot")
                .with_created(at(2026, 1, 1, 8, 0))
                .with_data("type", "request"),
        )
        .unwrap();
    store
        .insert(&LogEntry::new(LogLevel::Warn, "slow query").with_created(at(2026, 1, 1, 8, 30)))
        .unwrap();
    store
        .insert(&LogEntry::new(LogLevel::Error, "boom").with_created(at(2026, 1, 1, 9, 15)))
        .unwrap();

    // find
    let entry = store.find(&id).unwrap().expect("entry");
    assert_eq!(entry.level_enum(), Some(LogLevel::Debug));
    assert_eq!(entry.data["type"], "request");

    // default order is insertion (`rowid`) order, matching Go's absent sort
    let all = store.list(&LogQuery::default()).unwrap();
    assert_eq!(
        all.iter()
            .map(|entry| entry.message.as_str())
            .collect::<Vec<_>>(),
        vec!["boot", "slow query", "boom"]
    );

    // level filters + search
    assert_eq!(
        store
            .list(&LogQuery::default().with_min_level(4))
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        store
            .list(&LogQuery::default().with_level(8))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .list(&LogQuery::default().with_search("slow"))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .count(&LogQuery::default().with_search("nope"))
            .unwrap(),
        0
    );

    // pagination
    let page = store
        .list(&LogQuery::default().with_limit(1).with_offset(1))
        .unwrap();
    assert_eq!(page[0].message, "slow query");

    // stats per hour
    let stats = store.stats(&LogQuery::default()).unwrap();
    assert_eq!(stats.len(), 2);
    assert_eq!(stats[0].date, "2026-01-01 08:00:00.000Z");
    assert_eq!(stats[0].total, 2);
    assert_eq!(stats[1].date, "2026-01-01 09:00:00.000Z");
    assert_eq!(stats[1].total, 1);

    // truncate (DELETE /api/logs)
    assert_eq!(store.truncate().unwrap(), 3);
    assert_eq!(store.total().unwrap(), 0);
}

#[test]
fn retention_policy_applies_days_levels_and_row_caps() {
    let connection = memory_store();
    let store = LogStore::new(&connection);
    let now = at(2026, 2, 10, 12, 0);

    for day in 1..=10 {
        store
            .insert(
                &LogEntry::new(
                    if day % 2 == 0 {
                        LogLevel::Error
                    } else {
                        LogLevel::Info
                    },
                    format!("day {day}"),
                )
                .with_created(at(2026, 2, day, 10, 0)),
            )
            .unwrap();
    }
    assert_eq!(store.total().unwrap(), 10);

    // Keep the last 5 days: rows at/before Feb 5 12:00 are removed.
    let deleted = store
        .cleanup(
            &RetentionPolicy {
                max_days: 5,
                min_level: None,
                max_rows: None,
            },
            now,
        )
        .unwrap();
    assert_eq!(deleted, 5);
    assert_eq!(store.total().unwrap(), 5);

    // Drop the info rows (levels below warn).
    let deleted = store
        .cleanup(
            &RetentionPolicy {
                max_days: 5,
                min_level: Some(4),
                max_rows: None,
            },
            now,
        )
        .unwrap();
    assert_eq!(deleted, 2);
    assert_eq!(store.total().unwrap(), 3);

    // Row cap keeps the newest rows.
    store
        .cleanup(
            &RetentionPolicy {
                max_days: 30,
                min_level: None,
                max_rows: Some(2),
            },
            now,
        )
        .unwrap();
    assert_eq!(store.total().unwrap(), 2);
    let remaining = store.list(&LogQuery::default()).unwrap();
    assert_eq!(
        remaining
            .iter()
            .map(|entry| entry.message.as_str())
            .collect::<Vec<_>>(),
        vec!["day 8", "day 10"]
    );
}

#[test]
fn oversized_entries_are_truncated_like_pocketbase() {
    let connection = memory_store();
    let store = LogStore::new(&connection).with_max_data_size(300);

    let mut entry = LogEntry::new(LogLevel::Info, "m".repeat(9000));
    for index in 0..30 {
        entry = entry.with_data(format!("k{index:02}"), "v".repeat(50));
    }

    let id = store.insert(&entry).unwrap();
    let stored = store.find(&id).unwrap().unwrap();
    assert_eq!(stored.message.len(), 8000);
    assert!(stored.data.len() <= 300);
    assert_eq!(stored.data["__pb_truncated__"], true);
}

#[test]
fn vacuum_requires_autocommit() {
    let mut connection = memory_store();

    // Autocommit: allowed.
    LogStore::new(&connection).vacuum().unwrap();

    // Inside a transaction: rejected with a typed error.
    let transaction = connection.transaction().unwrap();
    let store = LogStore::new(&transaction);
    assert!(matches!(store.vacuum(), Err(JobsError::Logs(_))));
}

#[test]
fn ddl_is_idempotent_and_matches_the_migration() {
    let connection = Connection::open_in_memory().unwrap();
    ensure_logs_table(&connection).unwrap();
    ensure_logs_table(&connection).unwrap();

    let ddl: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = '_logs'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(ddl.contains("`id`      TEXT PRIMARY KEY"));
    assert!(ddl.contains("`created` TEXT DEFAULT (strftime('%Y-%m-%d %H:%M:%fZ'))"));

    let indexes: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = '_logs' AND name LIKE 'idx_logs_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexes, 3, "PocketBase creates three _logs indexes");

    // The DDL constant is what the migration runs.
    assert!(LOGS_TABLE_DDL.contains("CREATE TABLE IF NOT EXISTS `_logs`"));
}
