//! T10 — PocketBase SQLite operating-profile tests.
//!
//! These tests use only the public `ferrobase-db` surface. They open real
//! database files, read the connection pragmas back from both the serialized
//! writer and a pooled reader, and force real `SQLITE_BUSY` contention with a
//! second process-local connection. Every expected value is the PocketBase
//! v0.42.3 value from `core/db_connect.go` / `core/db_retry.go` /
//! `core/base.go`, not a Ferrobase constant read back at runtime.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ferrobase_db::{
    DEFAULT_AUX_READ_POOL_SIZE, DEFAULT_BUSY_TIMEOUT, DEFAULT_QUERY_TIMEOUT,
    DEFAULT_READ_POOL_SIZE, Database, DatabaseOptions, Error, LOCK_RETRY_INTERVALS_MS,
    LOCK_RETRY_MAX_ATTEMPTS, lock_retry_delay, retry_on_lock,
};
use rusqlite::Connection;
use rusqlite::config::DbConfig;

/// A recursive CTE that comfortably outlives any test-scale deadline.
const LONG_QUERY: &str = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100000000) \
     SELECT COUNT(*) FROM cnt";

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferrobase-db-profile-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn busy_sqlite_error() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error {
            code: rusqlite::ErrorCode::DatabaseBusy,
            extended_code: 5, // SQLITE_BUSY
        },
        Some("database is locked".to_owned()),
    )
}

fn busy_error() -> Error {
    Error::Sqlite(busy_sqlite_error())
}

/// The pragma profile `DefaultDBConnect` sets on every connection:
/// `busy_timeout(10000)`, `journal_mode(WAL)`, `journal_size_limit(200000000)`,
/// `synchronous(NORMAL)`, `foreign_keys(ON)`, `temp_store(MEMORY)` and
/// `cache_size(-32000)`.
#[derive(Debug, PartialEq, Eq)]
struct PragmaProfile {
    busy_timeout: i64,
    journal_mode: String,
    journal_size_limit: i64,
    synchronous: i64,
    foreign_keys: i64,
    temp_store: i64,
    cache_size: i64,
}

fn profile(conn: &Connection) -> rusqlite::Result<PragmaProfile> {
    Ok(PragmaProfile {
        busy_timeout: conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?,
        journal_mode: conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?,
        journal_size_limit: conn.query_row("PRAGMA journal_size_limit", [], |row| row.get(0))?,
        synchronous: conn.query_row("PRAGMA synchronous", [], |row| row.get(0))?,
        foreign_keys: conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?,
        temp_store: conn.query_row("PRAGMA temp_store", [], |row| row.get(0))?,
        cache_size: conn.query_row("PRAGMA cache_size", [], |row| row.get(0))?,
    })
}

/// `?_pragma=busy_timeout(10000)&_pragma=journal_mode(WAL)
/// &_pragma=journal_size_limit(200000000)&_pragma=synchronous(NORMAL)
/// &_pragma=foreign_keys(ON)&_pragma=temp_store(MEMORY)
/// &_pragma=cache_size(-32000)`.
fn pocketbase_profile() -> PragmaProfile {
    PragmaProfile {
        busy_timeout: 10_000,
        journal_mode: "wal".to_owned(),
        journal_size_limit: 200_000_000,
        synchronous: 1,  // NORMAL
        foreign_keys: 1, // ON
        temp_store: 2,   // MEMORY
        cache_size: -32_000,
    }
}

#[tokio::test]
async fn pragmas_match_pocketbase_on_the_writer_and_pooled_readers() {
    let dir = temp_dir("pragmas");
    let db = Database::open(dir.join("data.db")).await.expect("open db");

    let reader = db
        .with_conn(profile)
        .await
        .expect("read profile from the read pool");
    let writer = db
        .with_write(|conn| profile(conn))
        .await
        .expect("read profile from the writer");

    assert_eq!(reader, pocketbase_profile());
    assert_eq!(writer, pocketbase_profile());

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn defensive_mode_is_enabled_like_the_go_driver() {
    let dir = temp_dir("defensive");
    let db = Database::open(dir.join("data.db")).await.expect("open db");

    // PocketBase registers modernc's `_defensive=1`, which the driver applies
    // with `sqlite3_db_config(SQLITE_DBCONFIG_DEFENSIVE, on)`.
    let reader_defensive = db
        .with_conn(|conn| conn.db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE))
        .await
        .expect("read defensive flag from the read pool");
    let writer_defensive = db
        .with_write(|conn| conn.db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE))
        .await
        .expect("read defensive flag from the writer");
    assert!(reader_defensive, "read connections must be defensive");
    assert!(writer_defensive, "the writer must be defensive");

    // Observable consequence: SQLite silently ignores the pragmas that can
    // corrupt a database on purpose. Without defensive mode this would read
    // back 1 and switch the journal out of WAL.
    let (writable_schema, journal_mode) = db
        .with_conn(|conn| {
            conn.execute_batch("PRAGMA writable_schema = ON")?;
            let writable_schema =
                conn.query_row("PRAGMA writable_schema", [], |row| row.get::<_, i64>(0))?;
            let journal_mode = conn.query_row("PRAGMA journal_mode = OFF", [], |row| {
                row.get::<_, String>(0)
            })?;
            Ok((writable_schema, journal_mode))
        })
        .await
        .expect("dangerous pragmas are suppressed, not fatal");
    assert_eq!(writable_schema, 0, "writable_schema must stay off");
    assert_eq!(journal_mode, "wal", "journal_mode=OFF must be ignored");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn read_pool_defaults_to_120_and_is_configurable() {
    assert_eq!(DEFAULT_READ_POOL_SIZE, 120);
    assert_eq!(DEFAULT_AUX_READ_POOL_SIZE, 20);

    let dir = temp_dir("pool");
    let default = Database::open(dir.join("data.db")).await.expect("open db");
    assert_eq!(default.read_pool_size(), 120);

    // The auxiliary-database profile PocketBase uses (20 connections) is
    // exposed for the core/CLI wiring follow-up.
    let aux = Database::open_with_options(dir.join("auxiliary.db"), DatabaseOptions::auxiliary())
        .await
        .expect("open auxiliary db");
    assert_eq!(aux.read_pool_size(), DEFAULT_AUX_READ_POOL_SIZE);

    let custom = Database::open_with_options(
        dir.join("custom.db"),
        DatabaseOptions::default().with_read_pool_size(3),
    )
    .await
    .expect("open custom db");
    assert_eq!(custom.read_pool_size(), 3);

    // The writer stays a single connection regardless of the read pool size:
    // sequential writes and reads keep working on the small pool.
    for value in 1..=4 {
        custom
            .with_write(|conn| conn.query_row("SELECT ?1", [value], |_| Ok(())))
            .await
            .expect("write on custom pool");
        let echoed: i64 = custom
            .with_conn(|conn| conn.query_row("SELECT ?1", [value], |row| row.get(0)))
            .await
            .expect("read on custom pool");
        assert_eq!(echoed, value);
    }

    // A zero-sized pool is rejected instead of silently building a broken
    // database handle.
    let invalid = Database::open_with_options(
        dir.join("zero.db"),
        DatabaseOptions::default().with_read_pool_size(0),
    )
    .await;
    assert!(matches!(invalid, Err(Error::Build(_))), "{invalid:?}");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn lock_wait_budget_and_query_deadline_are_independent() {
    assert_eq!(DEFAULT_BUSY_TIMEOUT, Duration::from_secs(10));
    assert_eq!(DEFAULT_QUERY_TIMEOUT, Duration::from_secs(30));

    let dir = temp_dir("timeouts");
    let db = Database::open_with_options(
        dir.join("data.db"),
        DatabaseOptions::default()
            // PocketBase's fixed lock wait: never taken from --queryTimeout.
            .with_busy_timeout(Duration::from_secs(10))
            // --queryTimeout: a per-statement deadline, deliberately small.
            .with_query_timeout(Duration::from_millis(120)),
    )
    .await
    .expect("open db");

    assert_eq!(db.busy_timeout(), Duration::from_secs(10));
    assert_eq!(db.query_timeout(), Some(Duration::from_millis(120)));

    let busy_timeout: i64 = db
        .with_conn(|conn| conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0)))
        .await
        .expect("read busy_timeout pragma");
    assert_eq!(busy_timeout, 10_000);

    // The long read is stopped by the query deadline, not by the 10 s lock
    // budget, so it returns quickly with PocketBase's "context deadline
    // exceeded" error.
    let started = Instant::now();
    let error = db
        .with_conn(|conn| conn.query_row(LONG_QUERY, [], |row| row.get::<_, i64>(0)))
        .await
        .expect_err("long query must be cancelled");
    let elapsed = started.elapsed();
    assert!(error.is_query_timeout(), "{error:?}");
    assert_eq!(error.to_string(), "context deadline exceeded");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");

    // The legacy constructors keep working and preserve their contract:
    // `open_with_timeouts` takes both budgets and a zero query timeout
    // disables only the deadline.
    let legacy = Database::open_with_timeouts(
        dir.join("legacy.db"),
        Duration::from_secs(3),
        Duration::ZERO,
    )
    .await
    .expect("open legacy");
    assert_eq!(legacy.busy_timeout(), Duration::from_secs(3));
    assert_eq!(legacy.query_timeout(), None);
    let legacy_busy: i64 = legacy
        .with_conn(|conn| conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0)))
        .await
        .expect("read legacy busy_timeout");
    assert_eq!(legacy_busy, 3_000);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[test]
fn lock_retry_schedule_matches_pocketbase() {
    // core/db_retry.go: defaultRetryIntervals + defaultMaxLockRetries.
    assert_eq!(
        LOCK_RETRY_INTERVALS_MS,
        [50, 100, 150, 200, 300, 400, 500, 700, 1000]
    );
    assert_eq!(LOCK_RETRY_MAX_ATTEMPTS, 12);

    // Go indexes the table with its 1-based attempt counter, so the first
    // sleep is 100 ms (index 1) and the 50 ms entry is never used.
    assert_eq!(lock_retry_delay(0), Duration::from_millis(50));
    assert_eq!(lock_retry_delay(1), Duration::from_millis(100));
    assert_eq!(lock_retry_delay(2), Duration::from_millis(150));
    assert_eq!(lock_retry_delay(4), Duration::from_millis(300));
    assert_eq!(lock_retry_delay(8), Duration::from_millis(1000));
    // Out-of-range attempts clamp to the last interval (1 s).
    assert_eq!(lock_retry_delay(9), Duration::from_millis(1000));
    assert_eq!(lock_retry_delay(u32::MAX), Duration::from_millis(1000));

    // PocketBase's last retry uses the 1 s interval; attempts beyond the
    // budget are not retried.
    assert_eq!(
        lock_retry_delay(LOCK_RETRY_MAX_ATTEMPTS),
        Duration::from_millis(1000)
    );
}

#[tokio::test]
async fn retry_on_lock_retries_busy_errors_and_stops_on_other_errors() {
    // A busy error is retried; the second attempt succeeds.
    let attempts = AtomicUsize::new(0);
    let value = retry_on_lock(|| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(busy_error());
        }
        Ok(7)
    })
    .await
    .expect("retried read");
    assert_eq!(value, 7);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    // A non-lock error is returned immediately.
    let attempts = AtomicUsize::new(0);
    let error = retry_on_lock(|| {
        attempts.fetch_add(1, Ordering::SeqCst);
        Err::<(), _>(Error::Closed)
    })
    .await
    .expect_err("closed database is fatal");
    assert!(matches!(error, Error::Closed), "{error:?}");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn read_retry_retries_a_locked_read_then_succeeds() {
    let dir = temp_dir("read-retry");
    let db = Database::open(dir.join("data.db")).await.expect("open db");
    let attempts = AtomicUsize::new(0);

    let value = db
        .with_conn_retry(|conn| {
            if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                // A busy/locked read is surfaced as a rusqlite error by the
                // closure and translated by `with_conn_retry`.
                return Err(busy_sqlite_error());
            }
            conn.query_row("SELECT 42", [], |row| row.get::<_, i64>(0))
        })
        .await
        .expect("read succeeds after retries");

    assert_eq!(value, 42);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

/// Opens a second connection that holds the WAL write lock until the test
/// signals it to release.
fn hold_write_lock(
    path: &Path,
) -> (
    mpsc::Receiver<()>,
    mpsc::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let path = path.to_path_buf();
    let handle = std::thread::spawn(move || {
        let conn = Connection::open(&path).expect("open holder connection");
        conn.busy_timeout(Duration::from_secs(5))
            .expect("holder busy timeout");
        conn.execute_batch("BEGIN IMMEDIATE")
            .expect("holder takes the write lock");
        ready_tx.send(()).expect("signal lock acquired");
        release_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("signal lock release");
        conn.execute_batch("COMMIT").expect("holder releases lock");
    });
    (ready_rx, release_tx, handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_retry_recovers_when_a_competing_writer_releases() {
    let dir = temp_dir("write-retry");
    let path = dir.join("data.db");
    // A short lock wait keeps the first attempt fast; the app-level retry then
    // bridges the gap until the competing writer commits.
    let db = Database::open_with_options(
        &path,
        DatabaseOptions::default().with_busy_timeout(Duration::from_millis(10)),
    )
    .await
    .expect("open db");
    db.with_write(|conn| conn.execute_batch("CREATE TABLE retry_test (id INTEGER PRIMARY KEY)"))
        .await
        .expect("create table");

    let (ready, release, holder) = hold_write_lock(&path);
    tokio::task::spawn_blocking(move || ready.recv().expect("lock acquired"))
        .await
        .expect("wait for lock");

    let attempts = AtomicUsize::new(0);
    let result = db
        .with_write_retry(|conn| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            let result = conn.execute("INSERT INTO retry_test (id) VALUES (1)", []);
            if attempt == 0 {
                // The first attempt must hit the lock; tell the holder to
                // commit so the retry can succeed.
                assert!(result.is_err(), "the holder must keep the lock");
                release.send(()).expect("release holder");
            }
            result
        })
        .await;

    holder.join().expect("holder thread");
    result.expect("write succeeds after the lock is released");
    assert!(
        attempts.load(Ordering::SeqCst) >= 2,
        "the write must have been retried"
    );

    let rows: i64 = db
        .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM retry_test", [], |row| row.get(0)))
        .await
        .expect("count rows");
    assert_eq!(rows, 1, "a retried single statement must apply once");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transaction_retries_the_whole_unit_after_a_lock_error() {
    let dir = temp_dir("transaction-retry");
    let path = dir.join("data.db");
    let db = Database::open_with_options(
        &path,
        DatabaseOptions::default().with_busy_timeout(Duration::from_millis(10)),
    )
    .await
    .expect("open db");
    db.with_write(|conn| conn.execute_batch("CREATE TABLE tx_retry_test (id INTEGER PRIMARY KEY)"))
        .await
        .expect("create table");

    let (ready, release, holder) = hold_write_lock(&path);
    tokio::task::spawn_blocking(move || ready.recv().expect("lock acquired"))
        .await
        .expect("wait for lock");

    let attempts = AtomicUsize::new(0);
    let result = db
        .transaction(|tx| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            let result = tx.execute("INSERT INTO tx_retry_test (id) VALUES (1)", []);
            if attempt == 0 {
                assert!(result.is_err(), "the holder must keep the lock");
                release.send(()).expect("release holder");
            }
            result.map_err(Error::Sqlite)
        })
        .await;

    holder.join().expect("holder thread");
    result.expect("transaction succeeds after the lock is released");
    assert!(
        attempts.load(Ordering::SeqCst) >= 2,
        "the transaction must have been retried"
    );

    // The first attempt was rolled back, so the row exists exactly once.
    let rows: i64 = db
        .with_conn(|conn| {
            conn.query_row("SELECT COUNT(*) FROM tx_retry_test", [], |row| row.get(0))
        })
        .await
        .expect("count rows");
    assert_eq!(rows, 1, "a retried transaction must commit once");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

/// `with_write_transaction` is the multi-statement retry helper: a failed
/// attempt is rolled back before the retry, so statements executed earlier in
/// the unit cannot leak into the committed state.
#[tokio::test]
async fn write_transaction_retries_the_whole_unit_and_rolls_back_partial_work() {
    let dir = temp_dir("write-transaction-retry");
    let db = Database::open(dir.join("data.db")).await.expect("open db");
    db.with_write(|conn| conn.execute_batch("CREATE TABLE wtx (id INTEGER PRIMARY KEY)"))
        .await
        .expect("create table");

    let attempts = AtomicUsize::new(0);
    db.with_write_transaction(|conn| {
        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
        // The first attempt writes a row and then fails: the whole transaction
        // must roll back, including that row.
        conn.execute("INSERT INTO wtx (id) VALUES (?1)", [attempt as i64 + 1])?;
        if attempt == 0 {
            return Err(busy_sqlite_error());
        }
        Ok(())
    })
    .await
    .expect("the unit succeeds on the retry");

    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "a busy failure must retry the whole unit"
    );
    let ids: Vec<i64> = db
        .with_conn(|conn| {
            let mut statement = conn.prepare("SELECT id FROM wtx ORDER BY id")?;
            statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .expect("read ids");
    assert_eq!(ids, vec![2], "the first attempt's partial row must be gone");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

/// Inside a `TransactionScope` the retryable helper must execute exactly once
/// on the scope connection: the scope owner is the only one that can retry.
#[tokio::test]
async fn write_transaction_inside_a_scope_runs_once() {
    let dir = temp_dir("write-transaction-scope");
    let db = Database::open(dir.join("data.db")).await.expect("open db");
    db.with_write(|conn| conn.execute_batch("CREATE TABLE wtx_scope (id INTEGER PRIMARY KEY)"))
        .await
        .expect("create table");

    let scope = db.begin_transaction_scope().await.expect("begin scope");
    let attempts = AtomicUsize::new(0);
    let result = scope
        .run(async {
            db.with_write_transaction(|conn| {
                attempts.fetch_add(1, Ordering::SeqCst);
                conn.execute("INSERT INTO wtx_scope (id) VALUES (1)", [])
            })
            .await
        })
        .await;
    assert!(result.is_ok(), "{result:?}");
    scope.commit().expect("commit scope");

    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "a scoped write transaction must not retry itself"
    );
    let rows: i64 = db
        .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM wtx_scope", [], |row| row.get(0)))
        .await
        .expect("count rows");
    assert_eq!(rows, 1);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}
