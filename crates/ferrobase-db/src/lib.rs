//! SQLite access for Ferrobase.
//!
//! Uses native SQLite (via `rusqlite` + `bundled`) rather than a pure-Go
//! implementation. The pool layout mirrors PocketBase: one serialized write
//! connection plus a read pool. M0 shipped a single pool; M1 introduces the
//! split because SQLite allows one writer but many concurrent readers under WAL.

use std::collections::HashSet;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deadpool::managed::{Manager, Metrics, Pool, RecycleResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    /// Connection overrides installed by [`TransactionScope::run`].
    ///
    /// While set, every [`Database::with_conn`]/[`Database::with_write`] call in
    /// the current task that belongs to a scoped database is routed through that
    /// database's connection so that a sequence of handler calls shares one
    /// SQLite transaction (PocketBase's `txApp`). The entries are keyed by the
    /// database path because PocketBase can have two transactions open at the
    /// same time (`AuxRunInTransaction` wrapping `RunInTransaction`), and a
    /// write through `app.aux_db()` must not land on the data connection.
    static SCOPED_CONNECTION: ScopedConnections;
}

/// Per-task map of database path → transaction connection.
///
/// Cloned when a nested [`TransactionScope::run`] installs its own entry, so the
/// outer scope's routing is restored when the inner future completes.
#[derive(Clone, Default)]
struct ScopedConnections {
    entries: Arc<Vec<(PathBuf, Arc<StdMutex<Connection>>)>>,
}

impl ScopedConnections {
    fn with(path: &Path, connection: Arc<StdMutex<Connection>>) -> Self {
        let mut entries = (*Self::current().entries).clone();
        // A nested scope on the same database replaces the outer entry for the
        // lifetime of the inner future; the task-local scope restores the outer
        // map when it is dropped.
        entries.retain(|(scoped_path, _)| scoped_path != path);
        entries.push((path.to_path_buf(), connection));
        Self {
            entries: Arc::new(entries),
        }
    }

    fn current() -> Self {
        SCOPED_CONNECTION.try_with(Clone::clone).unwrap_or_default()
    }

    fn get(&self, path: &Path) -> Option<Arc<StdMutex<Connection>>> {
        self.entries
            .iter()
            .find(|(scoped_path, _)| scoped_path == path)
            .map(|(_, connection)| Arc::clone(connection))
    }
}

/// Name of PocketBase's migration history table.
pub const MIGRATIONS_TABLE: &str = "_migrations";

/// PocketBase v0.42.3's built-in system migrations, in apply order.
///
/// Go's `migrations/*.go` files register themselves through
/// `core.SystemMigrations.Register`, which derives `Migration.File` from the
/// source file basename and sorts the list lexicographically. These eight files
/// are the complete system list for v0.42.3 (captured from a Go-created
/// `pb_data/data.db`; see `tests/fixtures/pocketbase_v0_42_3_migrations.txt`).
///
/// Ferrobase materialises the same schema directly in
/// [`Database::open`]/`ferrobase_core::system::bootstrap` instead of running
/// these Go functions, so it must record the same history. Without it, Go sees
/// an empty `_migrations` table, treats the directory as uninitialised and
/// replays `1640988000_init.go`, failing with `table '_params' already exists`.
pub const POCKETBASE_SYSTEM_MIGRATIONS: [&str; 8] = [
    "1640988000_aux_init.go",
    "1640988000_init.go",
    "1717233556_v0.23_migrate.go",
    "1717233557_v0.23_migrate2.go",
    "1717233558_v0.23_migrate3.go",
    "1717233559_v0.23_migrate4.go",
    "1763020353_update_default_auth_alert_templates.go",
    "1778828400_normalize_indexes.go",
];

/// Returns `true` when `file` is a Ferrobase-native migration file.
///
/// Ferrobase `migrate create` emits `.rs` stubs, while PocketBase (and the
/// captured built-in list) uses `.go`. The extension is how
/// [`seed_pocketbase_system_migrations`] distinguishes a Ferrobase-managed
/// history from a Go-managed one.
#[must_use]
pub fn is_ferrobase_migration(file: &str) -> bool {
    file.ends_with(".rs")
}

/// Records PocketBase's built-in migration history on a Ferrobase-managed DB.
///
/// Go writes one `_migrations` row per file it applies (`file VARCHAR(255)
/// PRIMARY KEY`, `applied INTEGER` holding Unix **microseconds**). Ferrobase
/// creates the same bootstrap schema itself, so it records the same eight rows;
/// otherwise the data directory cannot be opened by PocketBase.
///
/// The seed is conservative:
///
/// * An empty history (a fresh or pre-fix Ferrobase directory) gets all eight
///   rows.
/// * A history made only of Ferrobase `.rs` migrations keeps those rows and
///   gains any missing built-ins — user migrations are never fabricated or
///   rewritten.
/// * A history containing any `.go` row is treated as PocketBase-owned and is
///   left byte-for-byte untouched. Go applies its own missing system
///   migrations, and this keeps "open a Go data directory with Ferrobase"
///   read-only in practice.
///
/// Rows are inserted in [`POCKETBASE_SYSTEM_MIGRATIONS`] order with strictly
/// increasing microsecond timestamps. Returns the file names actually inserted.
pub async fn seed_pocketbase_system_migrations(db: &Database) -> Result<Vec<String>> {
    let existing: Vec<String> = db
        .with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT file FROM {MIGRATIONS_TABLE} ORDER BY applied, file"
            ))?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect()
        })
        .await?;

    if existing.iter().any(|file| !is_ferrobase_migration(file)) {
        return Ok(Vec::new());
    }

    let base = now_unix_micros();
    let mut inserted = Vec::new();
    db.transaction(|tx| {
        for (index, file) in POCKETBASE_SYSTEM_MIGRATIONS.iter().enumerate() {
            let applied = base.saturating_add(index as i64);
            let changed = tx.execute(
                &format!(
                    "INSERT OR IGNORE INTO {MIGRATIONS_TABLE} (file, applied) VALUES (?1, ?2)"
                ),
                params![file, applied],
            )?;
            if changed == 1 {
                inserted.push((*file).to_owned());
            }
        }
        Ok(())
    })
    .await?;

    Ok(inserted)
}

/// Database errors.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Filesystem error while creating the data directory.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// SQLite error.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Connection pool error.
    #[error("sqlite pool error: {0}")]
    Pool(String),
    /// Pool construction error.
    #[error("sqlite pool build error: {0}")]
    Build(String),
    /// Transaction scope error.
    #[error("sqlite transaction error: {0}")]
    Transaction(String),
    /// Migration bookkeeping error.
    #[error("migration error: {0}")]
    Migration(String),
    /// The database handles were closed (e.g. before a backup restore).
    #[error("database is closed")]
    Closed,
    /// A read query exceeded PocketBase's `--queryTimeout` budget.
    ///
    /// The message is the text Go's `database/sql` reports when the per-query
    /// context expires (`context deadline exceeded`); PocketBase appends
    /// `; failed query: <sql>` because its exec hook knows the statement text.
    /// The Rust DB layer does not see the SQL string, so the suffix is omitted.
    #[error("context deadline exceeded")]
    QueryTimeout {
        /// The configured per-query budget that expired.
        timeout: Duration,
    },
    /// A statement was interrupted because its cancellation token fired.
    ///
    /// Unlike [`Error::QueryTimeout`], this is caller-initiated: the owner of
    /// the token asked for the running statement to stop. The interruption goes
    /// through SQLite's progress handler, so it stops CPU-bound statements
    /// (recursive CTEs, cross joins, expensive sorts) rather than only dropping
    /// the future that awaits them.
    #[error("query cancelled")]
    Cancelled,
}

impl Error {
    /// Returns `true` for a query cancelled by the per-query deadline.
    #[must_use]
    pub fn is_query_timeout(&self) -> bool {
        matches!(self, Self::QueryTimeout { .. })
    }

    /// Returns `true` when SQLite could not obtain a lock on the database
    /// (`SQLITE_BUSY` / `SQLITE_LOCKED`).
    ///
    /// PocketBase retries exactly these failures (`core/db_retry.go`); see
    /// [`is_locked_sqlite_error`] and [`retry_on_lock`].
    #[must_use]
    pub fn is_lock_error(&self) -> bool {
        match self {
            Self::Sqlite(error) => is_locked_sqlite_error(error),
            _ => false,
        }
    }

    /// Returns `true` for a query interrupted by a cancellation token.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// Returns `true` when SQLite reports a missing table (`no such table`).
    ///
    /// This is the observable fingerprint of PocketBase's phantom-collection
    /// cache: the collection is still served from the in-memory cache while
    /// its physical table was rolled back by a failed first import save.
    /// Callers use it to reproduce Go's status mapping for that specific state
    /// without turning unrelated database failures into 4xx responses.
    #[must_use]
    pub fn is_missing_table(&self) -> bool {
        match self {
            Self::Sqlite(rusqlite::Error::SqliteFailure(_, Some(message))) => {
                message.contains("no such table")
            }
            _ => false,
        }
    }

    /// Maps a rusqlite error, converting an interrupt produced by the expired
    /// query deadline or a cancellation token into the matching typed error.
    fn from_query_error(
        error: rusqlite::Error,
        timed_out: bool,
        cancelled: bool,
        timeout: Duration,
    ) -> Self {
        if matches!(
            &error,
            rusqlite::Error::SqliteFailure(inner, _)
                if inner.code == ErrorCode::OperationInterrupted
        ) {
            if cancelled {
                return Self::Cancelled;
            }
            if timed_out {
                return Self::QueryTimeout { timeout };
            }
        }
        Self::Sqlite(error)
    }
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Bootstrap schema mirroring PocketBase's `_params`, `_collections` and
/// `_migrations` tables.
///
/// `IF NOT EXISTS` keeps an existing PocketBase `pb_data` directory openable.
/// Field/collection table synchronization lives in `ferrobase-schema`.
const BOOTSTRAP_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS _params (
    id      TEXT PRIMARY KEY DEFAULT ('r'||lower(hex(randomblob(7)))) NOT NULL,
    value   JSON DEFAULT NULL,
    created TEXT DEFAULT (strftime('%Y-%m-%d %H:%M:%fZ')) NOT NULL,
    updated TEXT DEFAULT (strftime('%Y-%m-%d %H:%M:%fZ')) NOT NULL
);

CREATE TABLE IF NOT EXISTS _collections (
    id         TEXT PRIMARY KEY DEFAULT ('r'||lower(hex(randomblob(7)))) NOT NULL,
    system     BOOLEAN DEFAULT FALSE NOT NULL,
    type       TEXT DEFAULT "base" NOT NULL,
    name       TEXT UNIQUE NOT NULL,
    fields     JSON DEFAULT "[]" NOT NULL,
    indexes    JSON DEFAULT "[]" NOT NULL,
    listRule   TEXT DEFAULT NULL,
    viewRule   TEXT DEFAULT NULL,
    createRule TEXT DEFAULT NULL,
    updateRule TEXT DEFAULT NULL,
    deleteRule TEXT DEFAULT NULL,
    options    JSON DEFAULT "{}" NOT NULL,
    created    TEXT DEFAULT (strftime('%Y-%m-%d %H:%M:%fZ')) NOT NULL,
    updated    TEXT DEFAULT (strftime('%Y-%m-%d %H:%M:%fZ')) NOT NULL
);

CREATE INDEX IF NOT EXISTS idx__collections_type ON _collections (type);

CREATE TABLE IF NOT EXISTS _migrations (
    file    VARCHAR(255) PRIMARY KEY NOT NULL,
    applied INTEGER NOT NULL
);
"#;

/// Default SQLite lock wait for callers that do not pass an explicit budget.
///
/// PocketBase hard-codes this in `core/db_connect.go`
/// (`_pragma=busy_timeout(10000)`) and keeps it independent of
/// `--queryTimeout`. It is the time SQLite itself waits for a competing
/// writer before returning `SQLITE_BUSY`; [`retry_on_lock`] then adds the
/// application-level retries on top.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// PocketBase's default SELECT deadline (`core.DefaultQueryTimeout`).
pub const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// PocketBase's read-pool size for `data.db`
/// (`core.DefaultDataMaxOpenConns`).
pub const DEFAULT_READ_POOL_SIZE: usize = 120;

/// PocketBase's read-pool size for `auxiliary.db`
/// (`core.DefaultAuxMaxOpenConns`).
///
/// Wiring the auxiliary database through [`DatabaseOptions::auxiliary`] is a
/// follow-up in the core/CLI layer; the constant and the option exist so that
/// wiring does not need another database-layer change.
pub const DEFAULT_AUX_READ_POOL_SIZE: usize = 20;

/// Warm connections kept for dedicated `BEGIN IMMEDIATE` transaction scopes.
///
/// The fair writer gate already admits one top-level scope at a time, so a
/// single warm connection is enough to serve the record-delete path; a small
/// buffer absorbs the commit/recycle hand-off. Connections are fully
/// configured when opened, so a reused one only pays `BEGIN IMMEDIATE`.
pub const DEFAULT_TRANSACTION_POOL_SIZE: usize = 4;

/// PocketBase's lock-retry backoff table (`defaultRetryIntervals` in
/// `core/db_retry.go`), in milliseconds.
pub const LOCK_RETRY_INTERVALS_MS: [u64; 9] = [50, 100, 150, 200, 300, 400, 500, 700, 1000];

/// Number of retries after the first busy/locked failure
/// (`defaultMaxLockRetries` in `core/db_retry.go`).
///
/// PocketBase therefore executes a statement at most 13 times (the initial
/// attempt plus 12 retries).
pub const LOCK_RETRY_MAX_ATTEMPTS: u32 = 12;

/// PocketBase's delay before retry number `attempt`.
///
/// `attempt` is 1-based, exactly like Go's `baseLockRetry` counter. Go indexes
/// [`LOCK_RETRY_INTERVALS_MS`] with that counter (`getDefaultRetryInterval`),
/// which is why PocketBase's first sleep is **100 ms**, not the 50 ms table
/// entry: index `0` is never reached by the retry loop. Values beyond the
/// table are clamped to the last entry (1 s).
#[must_use]
pub fn lock_retry_delay(attempt: u32) -> Duration {
    let last = LOCK_RETRY_INTERVALS_MS[LOCK_RETRY_INTERVALS_MS.len() - 1];
    let millis = usize::try_from(attempt)
        .ok()
        .and_then(|index| LOCK_RETRY_INTERVALS_MS.get(index))
        .copied()
        .unwrap_or(last);
    Duration::from_millis(millis)
}

/// Returns `true` when `error` is SQLite's busy/locked lock-contention error.
///
/// PocketBase compares the driver error text because codes vary between
/// drivers (`core/db_retry.go`: `database is locked`, `table is locked`).
/// Ferrobase checks both the primary result code and the same two texts so a
/// wrapped/driver-mapped error still retries.
#[must_use]
pub fn is_locked_sqlite_error(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(inner, message) => {
            matches!(
                inner.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) || message.as_deref().is_some_and(|message| {
                message.contains("database is locked") || message.contains("table is locked")
            })
        }
        _ => false,
    }
}

/// The backoff to apply before retrying, or `None` when the failure is
/// terminal for the retry loop.
///
/// This is the single place that decides the retry budget: a busy/locked
/// [`Error`] is retried while fewer than [`LOCK_RETRY_MAX_ATTEMPTS`] retries
/// have been used, with the PocketBase backoff for the next attempt (1-based,
/// exactly like Go's counter). All retry loops in this crate go through it.
fn next_lock_retry(attempt: u32, error: &Error) -> Option<Duration> {
    (attempt < LOCK_RETRY_MAX_ATTEMPTS && error.is_lock_error())
        .then(|| lock_retry_delay(attempt + 1))
}

/// Runs `op`, retrying busy/locked failures with PocketBase's schedule.
///
/// Only [`Error::is_lock_error`] failures are retried; every other error is
/// returned immediately. `op` can run up to
/// `1 + LOCK_RETRY_MAX_ATTEMPTS` times, so it must be side-effect free or
/// idempotent. Async callers that also need to re-acquire a pooled connection
/// should use [`Database::with_conn_retry`] /
/// [`Database::with_write_retry`] instead.
pub async fn retry_on_lock<T>(mut op: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 0;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(error) => {
                let Some(delay) = next_lock_retry(attempt, &error) else {
                    return Err(error);
                };
                attempt += 1;
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// Approximate SQLite VM instructions between two deadline checks.
///
/// Small enough to stop a long query promptly (a recursive CTE executes
/// millions of instructions per second), large enough that the callback is not
/// measurable overhead for short statements.
const QUERY_TIMEOUT_PROGRESS_OPS: i32 = 1000;

/// Cancels the statement currently running on `conn` once `timeout` elapses or
/// `cancellation` fires.
///
/// SQLite's progress handler is invoked every [`QUERY_TIMEOUT_PROGRESS_OPS`]
/// VM instructions; returning `true` makes the statement fail with
/// `SQLITE_INTERRUPT`. The handler is installed on the connection for the
/// duration of one query only and cleared afterwards (also on panic), so a
/// pooled connection can never inherit a stale deadline or token.
///
/// This is the Rust equivalent of Go's per-query
/// `context.WithTimeout` wrapping in `execLockRetry`: it aborts CPU-bound
/// statements (recursive CTEs, cross joins, expensive sorts), not just lock
/// waits. Cancellation is checked in the same handler, so a long statement is
/// interrupted instead of being abandoned when only the waiting future is
/// dropped.
fn with_query_deadline<T>(
    conn: &mut Connection,
    timeout: Option<Duration>,
    cancellation: Option<CancellationToken>,
    f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
) -> Result<T> {
    if cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        // A token that is already cancelled must not run the statement at all;
        // relying on the progress handler would let very short statements slip
        // through before the first callback.
        return Err(Error::Cancelled);
    }
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    with_query_deadline_at(conn, timeout, deadline, cancellation, f)
}

/// Cancels the statement on `conn` once `deadline` elapses or `cancellation`
/// fires.
///
/// `deadline` is passed in so that a retried read keeps PocketBase's single
/// per-query budget across attempts: Go wraps the whole `execLockRetry` loop
/// in one `context.WithTimeout`, so retries cannot extend the deadline.
fn with_query_deadline_at<T>(
    conn: &mut Connection,
    timeout: Option<Duration>,
    deadline: Option<Instant>,
    cancellation: Option<CancellationToken>,
    f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
) -> Result<T> {
    if timeout.is_none() && cancellation.is_none() {
        return f(conn).map_err(Error::Sqlite);
    }

    let deadline = deadline.or_else(|| timeout.map(|timeout| Instant::now() + timeout));
    let timed_out = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let expired = Arc::clone(&timed_out);
    let interrupted = Arc::clone(&cancelled);
    let token = cancellation.clone();
    conn.progress_handler(
        QUERY_TIMEOUT_PROGRESS_OPS,
        Some(move || {
            if token.as_ref().is_some_and(CancellationToken::is_cancelled) {
                interrupted.store(true, Ordering::SeqCst);
                return true;
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                expired.store(true, Ordering::SeqCst);
                return true;
            }
            false
        }),
    )?;

    // Always remove the handler, even if the query closure panics; otherwise a
    // recycled connection could be interrupted by a deadline from the past.
    let outcome = catch_unwind(AssertUnwindSafe(|| f(conn)));
    let _ = conn.progress_handler(0, None::<fn() -> bool>);

    match outcome {
        Ok(result) => result.map_err(|error| {
            Error::from_query_error(
                error,
                timed_out.load(Ordering::SeqCst),
                cancelled.load(Ordering::SeqCst),
                timeout.unwrap_or_default(),
            )
        }),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// A connection borrowed from [`Database`]'s read pool.
///
/// Dereferences to [`Connection`]; return it by dropping it. Creating one
/// directly is only possible through [`Database::acquire_conn`].
pub struct PooledConnection {
    connection: deadpool::managed::Object<SqliteManager>,
}

impl std::ops::Deref for PooledConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}

impl std::fmt::Debug for PooledConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledConnection").finish_non_exhaustive()
    }
}

struct SqliteManager {
    path: PathBuf,
    busy_timeout: Duration,
}

impl Manager for SqliteManager {
    type Type = Connection;
    type Error = rusqlite::Error;

    async fn create(&self) -> std::result::Result<Self::Type, Self::Error> {
        let conn = Connection::open(&self.path)?;
        configure_transaction(&conn, self.busy_timeout)?;
        Ok(conn)
    }

    async fn recycle(
        &self,
        _conn: &mut Self::Type,
        _metrics: &Metrics,
    ) -> RecycleResult<Self::Error> {
        Ok(())
    }
}

/// Applies PocketBase's connection-level operating profile.
///
/// This mirrors `DefaultDBConnect` in `core/db_connect.go`:
///
/// ```text
/// ?_pragma=busy_timeout(10000)
/// &_pragma=journal_mode(WAL)
/// &_pragma=journal_size_limit(200000000)
/// &_pragma=synchronous(NORMAL)
/// &_pragma=foreign_keys(ON)
/// &_pragma=temp_store(MEMORY)
/// &_pragma=cache_size(-32000)
/// &_defensive=1
/// ```
///
/// The order matters in two places:
///
/// * `busy_timeout` is applied **first**. PocketBase's comment explains why: a
///   connection must block on busy before it tries to switch the database to
///   WAL, otherwise a concurrent open can fail instead of waiting.
/// * `_defensive=1` is applied **before any pragma**. Go's modernc driver maps
///   it to `sqlite3_db_config(SQLITE_DBCONFIG_DEFENSIVE, on)` right after
///   `sqlite3_open_v2` and before user pragmas; SQLite then silently ignores
///   dangerous pragmas such as `journal_mode=OFF` and `writable_schema=ON`.
///
/// The per-query deadline is deliberately *not* a pragma: PocketBase's
/// `--queryTimeout` is a context deadline, not the lock-wait budget. See
/// [`with_query_deadline`].
fn configure(conn: &Connection, busy_timeout: Duration) -> rusqlite::Result<()> {
    configure_with_journal(conn, busy_timeout, true)
}

/// Configures a connection that is already attached to an initialised WAL
/// database.
///
/// `PRAGMA journal_mode = WAL` is persistent and is a no-op for a read-only
/// connection, but on a fresh connection it takes a write lock and synchronises
/// the database. Transaction-scope connections (one per standalone DELETE)
/// skip it; the database was already switched to WAL by [`Database::open`].
/// `synchronous`/`foreign_keys`/`temp_store`/`cache_size` remain per-connection
/// and are always applied.
fn configure_transaction(conn: &Connection, busy_timeout: Duration) -> rusqlite::Result<()> {
    configure_with_journal(conn, busy_timeout, false)
}

fn configure_with_journal(
    conn: &Connection,
    busy_timeout: Duration,
    journal: bool,
) -> rusqlite::Result<()> {
    // `_defensive=1`: reference SQLite's defensive mode so a corrupted or
    // tampered schema cannot be rewritten through pragmas/virtual-table shadow
    // rows. rusqlite exposes the same `sqlite3_db_config` entry point Go uses.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;

    conn.busy_timeout(busy_timeout)?;
    if journal {
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
    }
    conn.execute_batch(
        "PRAGMA journal_size_limit = 200000000;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -32000;",
    )?;
    register_math_functions(conn)
}

/// Registers the SQLite math functions PocketBase's `geoDistance` filter
/// function relies on.
///
/// The bundled SQLite is built without `SQLITE_ENABLE_MATH_FUNCTIONS`, while
/// PocketBase's Go driver enables them. Registering the four used by
/// `geoDistance` keeps `strftime`/distance filters byte-compatible.
fn register_math_functions(conn: &Connection) -> rusqlite::Result<()> {
    use rusqlite::functions::FunctionFlags;

    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("radians", 1, flags, |context| {
        let degrees: Option<f64> = context.get(0)?;
        Ok(degrees.map(f64::to_radians))
    })?;
    conn.create_scalar_function("sin", 1, flags, |context| {
        let value: Option<f64> = context.get(0)?;
        Ok(value.map(f64::sin))
    })?;
    conn.create_scalar_function("cos", 1, flags, |context| {
        let value: Option<f64> = context.get(0)?;
        Ok(value.map(f64::cos))
    })?;
    conn.create_scalar_function("acos", 1, flags, |context| {
        let value: Option<f64> = context.get(0)?;
        Ok(value.map(|value| value.clamp(-1.0, 1.0).acos()))
    })?;
    Ok(())
}

/// Connection, timeout and pool profile used by
/// [`Database::open_with_options`].
///
/// The defaults mirror PocketBase's `DefaultDBConnect` DSN and
/// `BaseAppConfig`: a fixed 10 s lock wait ([`DEFAULT_BUSY_TIMEOUT`]), a 30 s
/// per-query deadline ([`DEFAULT_QUERY_TIMEOUT`]) and 120 read connections
/// ([`DEFAULT_READ_POOL_SIZE`]). [`DatabaseOptions::auxiliary`] is the same
/// profile with PocketBase's 20-connection auxiliary pool; the core/CLI layer
/// must pass it explicitly when it opens `auxiliary.db`.
///
/// The lock-wait budget and the query deadline are independent knobs, exactly
/// like `busy_timeout(10000)` and `--queryTimeout` upstream. The writer is
/// always a single connection; only the read pool size is configurable.
#[derive(Debug, Clone)]
pub struct DatabaseOptions {
    /// SQLite lock-wait budget (`PRAGMA busy_timeout`).
    pub busy_timeout: Duration,
    /// Per-read-statement deadline. `None` disables it.
    pub query_timeout: Option<Duration>,
    /// Maximum number of pooled read connections.
    pub read_pool_size: usize,
}

impl Default for DatabaseOptions {
    fn default() -> Self {
        Self {
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
            query_timeout: Some(DEFAULT_QUERY_TIMEOUT),
            read_pool_size: DEFAULT_READ_POOL_SIZE,
        }
    }
}

impl DatabaseOptions {
    /// PocketBase's default data-database profile.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// PocketBase's auxiliary-database profile (20 read connections).
    #[must_use]
    pub fn auxiliary() -> Self {
        Self::default().with_read_pool_size(DEFAULT_AUX_READ_POOL_SIZE)
    }

    /// Sets the SQLite lock-wait budget, leaving the query deadline untouched.
    #[must_use]
    pub fn with_busy_timeout(mut self, busy_timeout: Duration) -> Self {
        self.busy_timeout = busy_timeout;
        self
    }

    /// Sets the per-query deadline. A zero duration disables it, matching
    /// [`Database::open_with_timeouts`].
    #[must_use]
    pub fn with_query_timeout(mut self, query_timeout: Duration) -> Self {
        self.query_timeout = (!query_timeout.is_zero()).then_some(query_timeout);
        self
    }

    /// Disables the per-query deadline (PocketBase's `/api/sql` and backup
    /// snapshot paths run outside `--queryTimeout`).
    #[must_use]
    pub fn without_query_timeout(mut self) -> Self {
        self.query_timeout = None;
        self
    }

    /// Sets the read-pool size. The writer stays a single connection.
    #[must_use]
    pub fn with_read_pool_size(mut self, read_pool_size: usize) -> Self {
        self.read_pool_size = read_pool_size;
        self
    }
}

/// Warm pool of fully configured connections for dedicated transaction scopes.
///
/// A standalone `BEGIN IMMEDIATE` scope (the record-delete path, batch,
/// collection import) used to open and configure a fresh SQLite connection per
/// request. Connections whose transaction committed or rolled back cleanly are
/// returned here instead, so the next scope skips `Connection::open` plus the
/// per-connection pragmas/math-function registration. Only autocommit
/// connections are ever recycled: a live transaction is dropped rather than
/// reused, so a leaked transaction cannot poison the pool.
struct TransactionConnections {
    pool: StdMutex<Vec<Connection>>,
    /// Set by [`Database::close`]; late scope finishes must not repopulate the
    /// pool after the database quiesced for a backup restore.
    closed: AtomicBool,
    /// Number of physical connections opened for scopes. Test-only evidence
    /// that reuse actually happens.
    opened: AtomicUsize,
}

impl TransactionConnections {
    fn new() -> Self {
        Self {
            pool: StdMutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            opened: AtomicUsize::new(0),
        }
    }

    /// Pops a warm connection, or `None` when the pool is empty/closed.
    fn take(&self) -> Option<Connection> {
        if self.is_closed() {
            return None;
        }
        self.pool.lock().ok()?.pop()
    }

    /// Whether [`TransactionConnections::close`] already ran.
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Returns a clean connection to the warm pool.
    fn recycle(&self, connection: Connection) {
        if self.closed.load(Ordering::SeqCst) || !connection.is_autocommit() {
            return;
        }
        if let Ok(mut pool) = self.pool.lock()
            && pool.len() < DEFAULT_TRANSACTION_POOL_SIZE
        {
            pool.push(connection);
        }
    }

    /// Counts one physical connection open (including the initial writer,
    /// which does not go through this pool, so callers compare deltas).
    fn record_open(&self) {
        self.opened.fetch_add(1, Ordering::Relaxed);
    }

    /// Marks the pool closed and drops every warm connection.
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut pool) = self.pool.lock() {
            pool.clear();
        }
    }
}

/// A clonable SQLite handle with a serialized writer and a read pool.
#[derive(Clone)]
pub struct Database {
    path: PathBuf,
    read_pool: Pool<SqliteManager>,
    busy_timeout: Duration,
    /// Per-read-statement deadline (`--queryTimeout`). `None` disables it.
    query_timeout: Option<Duration>,
    read_pool_size: usize,
    /// Number of pooled read connections checked out by this handle.
    ///
    /// Shared by every clone; diagnostic counter used by tests to prove that a
    /// code path goes through the pool instead of opening a private connection.
    read_pool_acquisitions: Arc<AtomicUsize>,
    /// `None` once [`Database::close`] released the writer.
    write: Arc<Mutex<Option<Connection>>>,
    /// Fair async gate shared by every write transaction: [`Database::transaction`]
    /// and top-level [`Database::begin_transaction_scope`] scopes serialize here,
    /// so a dedicated `BEGIN IMMEDIATE` scope and the writer connection's
    /// transaction never race on SQLite's write lock.
    transaction_gate: Arc<tokio::sync::Mutex<()>>,
    /// Warm `BEGIN IMMEDIATE` connections returned by finished scopes.
    transactions: Arc<TransactionConnections>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Database {
    /// Opens (or creates) the SQLite file and ensures the bootstrap schema.
    ///
    /// Uses PocketBase's default profile: 10 s lock wait, 30 s per-query
    /// deadline, 120 read connections.
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with_options(path, DatabaseOptions::default()).await
    }

    /// Opens the database with an explicit SQLite lock-wait budget.
    ///
    /// The per-query deadline stays at PocketBase's
    /// [`DEFAULT_QUERY_TIMEOUT`] and the read pool stays at
    /// [`DEFAULT_READ_POOL_SIZE`].
    pub async fn open_with_busy_timeout(
        path: impl Into<PathBuf>,
        busy_timeout: Duration,
    ) -> Result<Self> {
        Self::open_with_options(
            path,
            DatabaseOptions::default().with_busy_timeout(busy_timeout),
        )
        .await
    }

    /// Opens the database with explicit lock-wait and query budgets.
    ///
    /// `query_timeout` is PocketBase's `--queryTimeout`: every read executed
    /// through [`Database::with_conn`] is cancelled once it elapses. A zero
    /// duration disables the deadline (the CLI/config layer normalizes `0` and
    /// negative values to [`DEFAULT_QUERY_TIMEOUT`] like Go's `BaseAppConfig`).
    /// Passing it here separately from `busy_timeout` is intentional: upstream
    /// `--queryTimeout` never changes the 10 s `busy_timeout` pragma.
    pub async fn open_with_timeouts(
        path: impl Into<PathBuf>,
        busy_timeout: Duration,
        query_timeout: Duration,
    ) -> Result<Self> {
        Self::open_with_options(
            path,
            DatabaseOptions::default()
                .with_busy_timeout(busy_timeout)
                .with_query_timeout(query_timeout),
        )
        .await
    }

    /// Opens the database with an explicit [`DatabaseOptions`] profile.
    ///
    /// This is the single constructor the other `open*` variants delegate to,
    /// and the one the core/CLI layer should use to pass PocketBase's 10 s
    /// lock wait, `--queryTimeout` deadline and 120/20 pool sizes
    /// independently.
    pub async fn open_with_options(
        path: impl Into<PathBuf>,
        options: DatabaseOptions,
    ) -> Result<Self> {
        if options.read_pool_size == 0 {
            return Err(Error::Build(
                "read pool size must be greater than zero".to_owned(),
            ));
        }

        let path = path.into();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let write_conn = Connection::open(&path)?;
        configure(&write_conn, options.busy_timeout)?;
        write_conn.execute_batch(BOOTSTRAP_SCHEMA)?;

        let manager = SqliteManager {
            path: path.clone(),
            busy_timeout: options.busy_timeout,
        };
        let read_pool = Pool::builder(manager)
            .max_size(options.read_pool_size)
            .build()
            .map_err(|err| Error::Build(err.to_string()))?;

        Ok(Self {
            path,
            read_pool,
            busy_timeout: options.busy_timeout,
            query_timeout: options.query_timeout.filter(|timeout| !timeout.is_zero()),
            read_pool_size: options.read_pool_size,
            read_pool_acquisitions: Arc::new(AtomicUsize::new(0)),
            write: Arc::new(Mutex::new(Some(write_conn))),
            transaction_gate: Arc::new(tokio::sync::Mutex::new(())),
            transactions: Arc::new(TransactionConnections::new()),
        })
    }

    /// Path of the SQLite file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// SQLite lock-wait budget applied to new connections.
    #[must_use]
    pub fn busy_timeout(&self) -> Duration {
        self.busy_timeout
    }

    /// Per-read-statement deadline, or `None` when disabled.
    #[must_use]
    pub fn query_timeout(&self) -> Option<Duration> {
        self.query_timeout
    }

    /// Configured maximum number of pooled read connections.
    #[must_use]
    pub fn read_pool_size(&self) -> usize {
        self.read_pool_size
    }

    /// Number of pooled read connections this handle has checked out so far.
    ///
    /// Diagnostic counter shared by every clone of the handle; tests use it to
    /// prove that an operation goes through the pool instead of opening a
    /// private SQLite connection.
    #[must_use]
    pub fn read_pool_acquisitions(&self) -> usize {
        self.read_pool_acquisitions.load(Ordering::Relaxed)
    }

    /// Closes the writer and the read pool.
    ///
    /// This is the quiesce step of a live backup restore: after it returns no
    /// new SQLite connection can be opened and future database calls fail with
    /// [`Error::Closed`]. Connections that are currently checked out stay
    /// usable until they are returned to the closed pool, at which point they
    /// are dropped.
    ///
    /// The call is idempotent. Use [`Database::is_closed`] to observe the
    /// state.
    pub async fn close(&self) {
        self.read_pool.close();
        // Quiesce the transaction pool first: a scope that finishes after this
        // point must not put its connection back into a closed database.
        self.transactions.close();
        let mut guard = self.write.lock().await;
        *guard = None;
    }

    /// Returns `true` once [`Database::close`] released the handles.
    pub async fn is_closed(&self) -> bool {
        self.write.lock().await.is_none()
    }

    /// Runs a short, blocking read against a pooled connection.
    ///
    /// When a [`TransactionScope`] is active in the current task the read is
    /// executed on the scope's connection instead, so that it sees the
    /// uncommitted writes of the surrounding batch transaction.
    ///
    /// The read is bounded by the [`Database::query_timeout`] budget: a long
    /// statement is interrupted (`SQLITE_INTERRUPT`) and reported as
    /// [`Error::QueryTimeout`], mirroring PocketBase's per-SELECT context
    /// deadline. The progress handler is removed before the connection goes
    /// back to the pool.
    ///
    /// Long queries should be wrapped in `tokio::task::spawn_blocking` by the
    /// caller; M1's record layer does that.
    pub async fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        self.with_conn_deadline(self.query_timeout, None, f).await
    }

    /// Runs a read bounded by both the query deadline and `cancellation`.
    ///
    /// `cancellation` is enforced inside SQLite's progress handler, so the
    /// statement is interrupted even when the future waiting for it is not
    /// dropped. A token that is already cancelled fails before the closure
    /// runs. The [`Database::query_timeout`] deadline still applies; the first
    /// of the two to fire wins.
    pub async fn with_conn_until<T>(
        &self,
        cancellation: Option<CancellationToken>,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        self.with_conn_deadline(self.query_timeout, cancellation, f)
            .await
    }

    /// Runs a read against a pooled connection **without** a query deadline.
    ///
    /// Only for internal operations that PocketBase also runs outside the
    /// per-SELECT timeout: the `VACUUM INTO` backup snapshot and the raw
    /// `/api/sql` endpoint (which uses its own 3-minute budget upstream). Do not
    /// use it for API-facing record reads.
    pub async fn with_conn_unbounded<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        self.with_conn_deadline(None, None, f).await
    }

    /// Checks out one pooled connection for the lifetime of the returned
    /// guard.
    ///
    /// Prefer [`Database::with_conn`]/[`Database::with_conn_unbounded`]. This
    /// exists for the two live `VACUUM INTO` snapshots a backup takes: the
    /// archive needs the data and auxiliary connections at the same time, and
    /// PocketBase performs both on its concurrent (pooled) builders
    /// (`ConcurrentDB()`/`AuxConcurrentDB()`), so neither may open a private
    /// connection.
    ///
    /// Like [`Database::with_conn_unbounded`], the borrowed connection has no
    /// per-query deadline. Holding a guard for a long time occupies one of the
    /// pool's slots, so acquire it as late as possible.
    pub async fn acquire_conn(&self) -> Result<PooledConnection> {
        let connection = self.checkout_pooled().await?;
        Ok(PooledConnection { connection })
    }

    async fn with_conn_deadline<T>(
        &self,
        deadline: Option<Duration>,
        cancellation: Option<CancellationToken>,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        if let Some(conn) = self.scoped_connection() {
            let mut conn = conn
                .lock()
                .map_err(|_| Error::Transaction("scoped connection poisoned".to_owned()))?;
            return with_query_deadline(&mut conn, deadline, cancellation, |conn| f(conn));
        }

        let mut conn = self.checkout_pooled().await?;
        with_query_deadline(&mut conn, deadline, cancellation, |conn| f(conn))
    }

    /// Checks out one pooled connection and counts the acquisition.
    async fn checkout_pooled(&self) -> Result<deadpool::managed::Object<SqliteManager>> {
        let connection = self.read_pool.get().await.map_err(|err| match err {
            deadpool::managed::PoolError::Closed => Error::Closed,
            other => Error::Pool(other.to_string()),
        })?;
        self.read_pool_acquisitions.fetch_add(1, Ordering::Relaxed);
        Ok(connection)
    }

    /// Runs a read whose closure returns a non-`rusqlite` error.
    ///
    /// The pool/deadline errors stay in [`Error`]; errors produced by the
    /// closure are returned unchanged in the inner `Result`. This is the
    /// bridge used by the auxiliary/log layer, whose store API has its own
    /// error type.
    pub async fn with_conn_result<T, E>(
        &self,
        f: impl FnOnce(&Connection) -> std::result::Result<T, E>,
    ) -> Result<std::result::Result<T, E>> {
        self.with_conn(|conn| Ok(f(conn))).await
    }

    /// Runs a read with PocketBase's busy/locked retry loop.
    ///
    /// This is [`Database::with_conn`] plus the application-level retry from
    /// PocketBase's `execLockRetry`: a `SQLITE_BUSY`/`SQLITE_LOCKED` failure is
    /// retried with [`lock_retry_delay`] up to [`LOCK_RETRY_MAX_ATTEMPTS`]
    /// times. Because the closure can run more than once it must be a pure
    /// read; for writes use [`Database::with_write_retry`] or
    /// [`Database::transaction`], which retries a unit of work that SQLite
    /// rolled back.
    ///
    /// PocketBase arms one per-query `context.WithTimeout` around the whole
    /// retry loop, so the [`Database::query_timeout`] budget is shared across
    /// attempts here too: a retry cannot extend the deadline. The pooled
    /// connection is returned before each backoff sleep, so a retry never pins
    /// a pool slot while waiting.
    pub async fn with_conn_retry<T>(
        &self,
        mut f: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        let deadline = self.query_timeout.map(|timeout| Instant::now() + timeout);
        let mut attempt = 0;
        loop {
            let result = self
                .with_conn_attempt(self.query_timeout, deadline, &mut f)
                .await;
            match result {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let Some(delay) = next_lock_retry(attempt, &error) else {
                        return Err(error);
                    };
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn with_conn_attempt<T>(
        &self,
        timeout: Option<Duration>,
        deadline: Option<Instant>,
        f: &mut impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        if let Some(conn) = self.scoped_connection() {
            let mut conn = conn
                .lock()
                .map_err(|_| Error::Transaction("scoped connection poisoned".to_owned()))?;
            return with_query_deadline_at(&mut conn, timeout, deadline, None, |conn| f(conn));
        }

        let mut conn = self.checkout_pooled().await?;
        with_query_deadline_at(&mut conn, timeout, deadline, None, |conn| f(conn))
    }

    /// Runs a closure against the single serialized write connection.
    ///
    /// When a [`TransactionScope`] is active in the current task the write is
    /// executed on the scope's connection instead.
    pub async fn with_write<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        self.with_write_until(None, f).await
    }

    /// Runs a closure against the single serialized write connection,
    /// interrupted when `cancellation` fires.
    ///
    /// Writes are not bounded by [`Database::query_timeout`] (PocketBase only
    /// applies `--queryTimeout` to SELECTs), but a cancellation token still
    /// stops a long statement through the same SQLite progress handler. An
    /// already-cancelled token fails before the writer lock is acquired.
    pub async fn with_write_until<T>(
        &self,
        cancellation: Option<CancellationToken>,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        if cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(Error::Cancelled);
        }
        if let Some(conn) = self.scoped_connection() {
            let mut conn = conn
                .lock()
                .map_err(|_| Error::Transaction("scoped connection poisoned".to_owned()))?;
            return with_query_deadline(&mut conn, None, cancellation, f);
        }

        let mut guard = self.write.lock().await;
        let conn = guard.as_mut().ok_or(Error::Closed)?;
        with_query_deadline(conn, None, cancellation, f)
    }

    /// Runs a write with PocketBase's busy/locked retry loop.
    ///
    /// The closure can run more than once, so it must be a single statement
    /// (autocommit makes a retried single statement atomic) or an idempotent
    /// operation. For a multi-statement unit of work use
    /// [`Database::transaction`]: it rolls the whole transaction back before a
    /// retry, so nothing is applied twice.
    ///
    /// Inside a [`TransactionScope`] the closure runs exactly once: a busy
    /// statement usually dooms the surrounding transaction, which only the
    /// scope owner can retry as a unit (matching PocketBase, where the batch
    /// transaction is rolled back and retried by its caller).
    ///
    /// The writer lock is released before each backoff sleep, so a 1 s retry
    /// delay does not stall unrelated writers.
    pub async fn with_write_retry<T>(
        &self,
        mut f: impl FnMut(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        if self.in_transaction_scope() {
            return self.with_write(f).await;
        }

        let mut attempt = 0;
        loop {
            let result = {
                let mut guard = self.write.lock().await;
                let conn = guard.as_mut().ok_or(Error::Closed)?;
                f(conn).map_err(Error::Sqlite)
            };
            match result {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let Some(delay) = next_lock_retry(attempt, &error) else {
                        return Err(error);
                    };
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    /// Runs a multi-statement unit of work inside a transaction, retrying
    /// busy/locked failures as a whole.
    ///
    /// This is the multi-statement counterpart of
    /// [`Database::with_write_retry`]: the closure may issue several statements
    /// (a row write plus hook rows, a row plus a follow-up read, a table sync
    /// plus a metadata upsert, ...) and is executed inside `BEGIN`/`COMMIT`.
    /// When SQLite reports `SQLITE_BUSY`/`SQLITE_LOCKED`, the transaction is
    /// rolled back before the backoff sleep and the whole closure runs again,
    /// so an attempt can never apply a partial unit of work.
    ///
    /// Inside a [`TransactionScope`] the closure runs exactly once on the
    /// scope's connection: the surrounding transaction owns rollback and
    /// retry (matching PocketBase, where the batch transaction is retried by
    /// its caller).
    ///
    /// The writer lock is released before each backoff sleep.
    pub async fn with_write_transaction<T>(
        &self,
        mut f: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        if self.in_transaction_scope() {
            return self.with_write(|conn| f(conn)).await;
        }

        let mut attempt = 0;
        loop {
            let result = {
                // Gate first, then the writer mutex, matching `transaction` and
                // the transaction-scope path so the three cannot deadlock.
                let _gate = self.transaction_gate.lock().await;
                let mut guard = self.write.lock().await;
                let conn = guard.as_mut().ok_or(Error::Closed)?;
                let tx = conn.transaction()?;
                match f(&tx) {
                    Ok(value) => tx.commit().map(|()| value).map_err(Error::Sqlite),
                    Err(error) => {
                        // `tx` drops here and rolls back before the retry, so
                        // the next attempt starts from a clean database.
                        drop(tx);
                        Err(Error::Sqlite(error))
                    }
                }
            };

            match result {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let Some(delay) = next_lock_retry(attempt, &error) else {
                        return Err(error);
                    };
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    /// Reports whether the current task already runs inside a
    /// [`TransactionScope`] **for this database**.
    ///
    /// Callers that need a transaction for a multi-statement operation (e.g.
    /// the record delete cascade) must not open a nested `BEGIN IMMEDIATE`
    /// while a batch transaction is active: they should reuse the surrounding
    /// scope instead. The check is per database, because PocketBase can keep a
    /// data transaction and an auxiliary transaction open at the same time
    /// (`AuxRunInTransaction` wrapping `RunInTransaction`).
    #[must_use]
    pub fn in_transaction_scope(&self) -> bool {
        self.scoped_connection().is_some()
    }

    /// Returns the connection of the current task's scope for this database.
    fn scoped_connection(&self) -> Option<Arc<StdMutex<Connection>>> {
        SCOPED_CONNECTION
            .try_with(|scoped| scoped.get(&self.path))
            .ok()
            .flatten()
    }

    /// Starts a dedicated `BEGIN IMMEDIATE` transaction.
    ///
    /// The returned scope can be used with [`TransactionScope::run`] to route
    /// all nested database calls through the transaction and then be committed
    /// or rolled back explicitly. This mirrors PocketBase's `RunInTransaction`
    /// for the batch endpoint, where a sequence of independent HTTP handlers
    /// must share one transaction.
    pub async fn begin_transaction_scope(&self) -> Result<TransactionScope> {
        if self.is_closed().await {
            return Err(Error::Closed);
        }
        // Nested scopes keep the historical behaviour (they are used to test
        // task-local routing): no gate, and a fresh connection instead of the
        // warm pool, because the outer scope's connection is the one holding
        // SQLite's write lock. Only top-level scopes take the fair gate. The
        // gate is shared with `Database::transaction`, so a scope and the
        // writer connection's transaction never race on SQLite's write lock.
        let nested = self.in_transaction_scope();
        let gate = if nested {
            None
        } else {
            Some(Arc::clone(&self.transaction_gate).lock_owned().await)
        };
        // `close()` may have run while this scope waited for the gate; never
        // open (or reuse) a connection after the database quiesced.
        if self.transactions.is_closed() {
            return Err(Error::Closed);
        }
        let connection = self.begin_immediate_connection(!nested)?;
        Ok(TransactionScope {
            path: self.path.clone(),
            connection: StdMutex::new(Some(Arc::new(StdMutex::new(connection)))),
            gate: StdMutex::new(gate),
            transactions: Arc::clone(&self.transactions),
        })
    }

    /// Starts `BEGIN IMMEDIATE` on a warm connection, falling back to a freshly
    /// opened and configured one.
    ///
    /// Reusing the connection skips `Connection::open` plus the per-connection
    /// pragmas and function registration that a standalone DELETE used to pay
    /// on every request. A warm connection that fails `BEGIN IMMEDIATE` is
    /// treated as stale and dropped, never returned to the caller half-started.
    /// Nested scopes pass `reuse_warm = false`: the outer scope owns the only
    /// warm connection and would hold SQLite's write lock anyway.
    fn begin_immediate_connection(&self, reuse_warm: bool) -> Result<Connection> {
        if reuse_warm && let Some(connection) = self.transactions.take() {
            match connection.execute_batch("BEGIN IMMEDIATE") {
                Ok(()) => return Ok(connection),
                Err(error) => {
                    tracing::debug!(%error, "discarding stale transaction connection");
                }
            }
        }
        self.transactions.record_open();
        let connection = Connection::open(&self.path)?;
        configure_transaction(&connection, self.busy_timeout)?;
        connection.execute_batch("BEGIN IMMEDIATE")?;
        Ok(connection)
    }

    /// Runs a closure inside a transaction on the write connection.
    ///
    /// The transaction shares the fair writer gate with
    /// [`Database::begin_transaction_scope`]: an `/api/sql` write script and a
    /// record-delete/batch scope serialize on the same async gate instead of
    /// racing `BEGIN IMMEDIATE` for SQLite's write lock. [`Database::with_write`]
    /// deliberately stays outside the gate — it is a single statement that the
    /// writer mutex already serializes, and callers rely on a competing scope
    /// surfacing `SQLITE_BUSY`.
    ///
    /// The closure returns [`Result`]; an `Err` rolls the transaction back.
    ///
    /// When the current task already runs inside a [`TransactionScope`] the
    /// unit of work is nested as a `SAVEPOINT` on the scope connection. It
    /// neither takes the gate again (the scope holds it, so waiting would
    /// deadlock) nor starts a second SQLite transaction. An `Err` rolls back
    /// only the savepoint; the outer scope still decides whether to commit.
    ///
    /// A `SQLITE_BUSY`/`SQLITE_LOCKED` failure is retried with PocketBase's
    /// schedule ([`lock_retry_delay`], up to [`LOCK_RETRY_MAX_ATTEMPTS`]).
    /// Retrying is safe because the transaction is dropped (and therefore
    /// rolled back) before the backoff sleep, so a failed attempt leaves no
    /// partial write behind; the closure can run more than once and must not
    /// have non-database side effects. The writer lock and the fair gate are
    /// released between attempts. A failed `COMMIT` is rolled back by
    /// rusqlite's drop handler as well, so it is retried as a whole rather than
    /// half-applied.
    pub async fn transaction<T>(&self, f: impl FnMut(&Connection) -> Result<T>) -> Result<T> {
        self.transaction_with_behavior(TransactionBehavior::Deferred, f)
            .await
    }

    /// Runs a multi-statement unit of work in a `BEGIN IMMEDIATE` transaction.
    ///
    /// Behaves like [`Database::transaction`] (retry/rollback/`TransactionScope`
    /// nesting are identical), but takes SQLite's write lock up front instead of
    /// lazily on the first write. That makes a read-then-write sequence atomic
    /// against other connections: a deferred transaction that has already read
    /// cannot be upgraded safely when another connection commits in between
    /// (`SQLITE_BUSY_SNAPSHOT`), and even when it can, the check and the write
    /// may no longer describe the same database state. Use this for
    /// check-then-insert/update units of work such as migration bookkeeping.
    ///
    /// A competing writer waits up to the configured `busy_timeout` (10 s by
    /// default) before failing; `SQLITE_BUSY`/`SQLITE_LOCKED` retries follow the
    /// same schedule as [`Database::transaction`].
    pub async fn transaction_immediate<T>(
        &self,
        f: impl FnMut(&Connection) -> Result<T>,
    ) -> Result<T> {
        self.transaction_with_behavior(TransactionBehavior::Immediate, f)
            .await
    }

    async fn transaction_with_behavior<T>(
        &self,
        behavior: TransactionBehavior,
        mut f: impl FnMut(&Connection) -> Result<T>,
    ) -> Result<T> {
        if self.in_transaction_scope() {
            let connection = self
                .scoped_connection()
                .ok_or_else(|| Error::Transaction("transaction scope disappeared".to_owned()))?;
            let mut connection = connection
                .lock()
                .map_err(|_| Error::Transaction("scoped connection poisoned".to_owned()))?;
            // Savepoints inherit the surrounding transaction's mode, so the
            // requested behavior is irrelevant while a scope is active.
            let savepoint = connection.savepoint()?;
            return match f(&savepoint) {
                Ok(value) => savepoint.commit().map(|()| value).map_err(Error::Sqlite),
                Err(error) => {
                    // Dropping the savepoint rolls back to it, leaving the
                    // surrounding scope's earlier writes untouched.
                    drop(savepoint);
                    Err(error)
                }
            };
        }

        let mut attempt = 0;
        loop {
            let result = {
                // Gate first, then the writer mutex everywhere, so the two
                // transaction paths can never form a lock cycle.
                let _gate = self.transaction_gate.lock().await;
                let mut guard = self.write.lock().await;
                let conn = guard.as_mut().ok_or(Error::Closed)?;
                let tx = conn.transaction_with_behavior(behavior)?;
                match f(&tx) {
                    Ok(value) => tx.commit().map(|()| value).map_err(Error::Sqlite),
                    Err(error) => {
                        // `tx` drops here and rolls back, including the
                        // implicit rollback rusqlite performs when a
                        // statement already aborted the transaction.
                        drop(tx);
                        Err(error)
                    }
                }
            };

            match result {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let Some(delay) = next_lock_retry(attempt, &error) else {
                        return Err(error);
                    };
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    /// Returns the SQLite version string.
    pub async fn sqlite_version(&self) -> Result<String> {
        self.with_conn(|conn| conn.query_row("SELECT sqlite_version()", [], |row| row.get(0)))
            .await
    }

    /// Verifies the connection is usable.
    pub async fn ping(&self) -> Result<()> {
        self.with_conn(|conn| conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0)))
            .await?;
        Ok(())
    }
}

/// A dedicated connection with an open transaction.
///
/// Created with [`Database::begin_transaction_scope`]. The transaction is not
/// tied to a Rust borrow, so asynchronous handler calls can be executed inside
/// [`TransactionScope::run`] and the transaction can then be committed or
/// rolled back explicitly.
pub struct TransactionScope {
    /// Database the scope belongs to. [`TransactionScope::run`] only routes the
    /// operations of this database through the transaction connection, so a
    /// data transaction and an auxiliary transaction can be open at the same
    /// time (PocketBase's `RunInTransaction` inside `AuxRunInTransaction`).
    path: PathBuf,
    /// `None` once the scope finished; [`TransactionScope::run`] then no longer
    /// routes the current task through it. Holding the slot in an `Option` is
    /// what lets commit/rollback/drop hand the connection back to the warm pool
    /// exactly once.
    connection: StdMutex<Option<Arc<StdMutex<Connection>>>>,
    /// Released on commit/rollback (and on drop), so only one top-level
    /// dedicated transaction competes for SQLite's write lock at a time.
    /// Nested scopes inside an existing task-local scope skip it.
    gate: StdMutex<Option<tokio::sync::OwnedMutexGuard<()>>>,
    /// Warm pool the connection returns to after a clean commit/rollback.
    transactions: Arc<TransactionConnections>,
}

impl std::fmt::Debug for TransactionScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionScope").finish_non_exhaustive()
    }
}

impl TransactionScope {
    /// Runs `future` with all [`Database`] operations of the current task on
    /// this scope's database routed through the scope's connection.
    ///
    /// Scopes of other databases stay routable while this one is active: the
    /// routing table is keyed by database path, so nesting an auxiliary
    /// transaction around a data transaction keeps `app.db()` on the data
    /// connection and `app.aux_db()` on the auxiliary one.
    ///
    /// After the scope committed or rolled back there is nothing to route
    /// through and the future simply runs unscoped.
    pub async fn run<T>(&self, future: impl Future<Output = T>) -> T {
        let connection = match self.connection.lock() {
            Ok(slot) => slot.as_ref().map(Arc::clone),
            Err(poisoned) => poisoned.into_inner().as_ref().map(Arc::clone),
        };
        match connection {
            Some(connection) => {
                let scoped = ScopedConnections::with(&self.path, connection);
                SCOPED_CONNECTION.scope(scoped, future).await
            }
            None => future.await,
        }
    }

    /// Commits the transaction and recycles its connection.
    pub fn commit(&self) -> Result<()> {
        self.finish("COMMIT")
    }

    /// Rolls the transaction back and recycles its connection.
    pub fn rollback(&self) -> Result<()> {
        self.finish("ROLLBACK")
    }

    /// Ends the transaction once, releasing the fair gate as soon as no SQLite
    /// lock is held anymore (even if the scope value outlives the call).
    fn finish(&self, sql: &'static str) -> Result<()> {
        let Some(connection) = self.take_connection() else {
            return Err(Error::Transaction(
                "transaction scope already finished".to_owned(),
            ));
        };
        let result = match connection.lock() {
            Ok(guard) => guard.execute_batch(sql).map_err(Error::Sqlite),
            Err(_) => Err(Error::Transaction("scoped connection poisoned".to_owned())),
        };
        if result.is_err() && sql == "COMMIT" {
            // A failed COMMIT leaves the transaction open; roll it back so the
            // connection can still be recycled (otherwise it is dropped).
            if let Ok(guard) = connection.lock() {
                let _ = guard.execute_batch("ROLLBACK");
            }
        }
        // Recycle before releasing the gate so the next scope can take the warm
        // connection immediately; a connection with an open transaction is
        // dropped by `recycle` instead of being cached.
        self.recycle(connection);
        self.release_gate();
        result
    }

    fn take_connection(&self) -> Option<Arc<StdMutex<Connection>>> {
        match self.connection.lock() {
            Ok(mut slot) => slot.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    fn release_gate(&self) {
        if let Ok(mut gate) = self.gate.lock() {
            gate.take();
        }
    }

    fn recycle(&self, connection: Arc<StdMutex<Connection>>) {
        if let Ok(mutex) = Arc::try_unwrap(connection) {
            let connection = mutex
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.transactions.recycle(connection);
        }
    }
}

impl Drop for TransactionScope {
    fn drop(&mut self) {
        // A scope dropped without commit/rollback must not leak an open
        // transaction into the warm pool: roll it back first, then recycle the
        // now-autocommit connection. If another clone still exists (task-local
        // scope not finished), `recycle` falls back to dropping it, and SQLite
        // rolls the transaction back on close.
        let connection = match self.connection.get_mut() {
            Ok(slot) => slot.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        let Some(connection) = connection else {
            return;
        };
        if let Ok(guard) = connection.lock()
            && !guard.is_autocommit()
        {
            let _ = guard.execute_batch("ROLLBACK");
        }
        self.recycle(connection);
    }
}

/// One registered migration.
///
/// PocketBase's system migrations are Go functions; Ferrobase registers the
/// equivalent Rust functions under the same file name so an existing
/// `_migrations` history is not replayed.
#[derive(Clone, Copy)]
pub struct Migration {
    /// File name recorded in `_migrations` (e.g. `1640988000_init.go`).
    pub file: &'static str,
    /// Forward migration.
    pub up: fn(&Connection) -> rusqlite::Result<()>,
    /// Reverse migration.
    pub down: fn(&Connection) -> rusqlite::Result<()>,
}

impl std::fmt::Debug for Migration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Migration")
            .field("file", &self.file)
            .finish()
    }
}

/// Applies registered migrations in registration order.
#[derive(Default)]
pub struct MigrationsRunner {
    migrations: Vec<Migration>,
}

impl MigrationsRunner {
    /// Creates an empty runner.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a migration. Duplicate file names are ignored.
    pub fn register(&mut self, migration: Migration) {
        if self
            .migrations
            .iter()
            .any(|existing| existing.file == migration.file)
        {
            return;
        }
        self.migrations.push(migration);
    }

    /// Registered migrations, in order.
    #[must_use]
    pub fn migrations(&self) -> &[Migration] {
        &self.migrations
    }

    /// Returns the applied migration file names.
    pub async fn applied(&self, db: &Database) -> Result<Vec<String>> {
        db.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT file FROM {MIGRATIONS_TABLE} ORDER BY applied, file"
            ))?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect()
        })
        .await
    }

    /// Applies all pending migrations in a single transaction per migration.
    ///
    /// The `_migrations` lookup, the migration function and the history insert
    /// run inside one `BEGIN IMMEDIATE` transaction per migration, so two
    /// concurrent runners apply each migration exactly once instead of checking
    /// a stale snapshot and racing the insert.
    ///
    /// Returns the file names that were applied. A failing migration is rolled
    /// back (its DDL and its history row) and reported with its file name;
    /// migrations committed by earlier iterations stay applied.
    pub async fn up(&self, db: &Database) -> Result<Vec<String>> {
        let mut applied_names = Vec::new();
        for migration in &self.migrations {
            // `IMMEDIATE` serializes the "is it applied?" check with every
            // other writer, so a second process cannot act on a pre-commit
            // snapshot. The closure may run again after a lock retry, which is
            // safe: the whole transaction (DDL + history row) was rolled back.
            let applied = db
                .transaction_immediate(|tx| {
                    let exists: Option<i64> = tx
                        .query_row(
                            &format!("SELECT applied FROM {MIGRATIONS_TABLE} WHERE file = ?1"),
                            [migration.file],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if exists.is_some() {
                        return Ok(false);
                    }

                    (migration.up)(tx)?;
                    tx.execute(
                        &format!("INSERT INTO {MIGRATIONS_TABLE} (file, applied) VALUES (?1, ?2)"),
                        params![migration.file, now_unix_micros()],
                    )?;
                    Ok(true)
                })
                .await
                .map_err(|error| Error::Migration(format!("{}: {error}", migration.file)))?;

            if applied {
                applied_names.push(migration.file.to_owned());
            }
        }
        Ok(applied_names)
    }

    /// Reverts the last `steps` applied migrations (reverse registration order).
    pub async fn down(&self, db: &Database, steps: usize) -> Result<Vec<String>> {
        if steps == 0 {
            return Ok(Vec::new());
        }

        let applied = self.applied(db).await?;
        let mut reverted = Vec::new();

        for migration in self.migrations.iter().rev() {
            if reverted.len() >= steps {
                break;
            }
            if !applied.iter().any(|file| file == migration.file) {
                continue;
            }

            db.transaction(|tx| {
                (migration.down)(tx)?;
                tx.execute(
                    &format!("DELETE FROM {MIGRATIONS_TABLE} WHERE file = ?1"),
                    [migration.file],
                )?;
                Ok(())
            })
            .await?;
            reverted.push(migration.file.to_owned());
        }

        Ok(reverted)
    }

    /// Returns the set of registered but unapplied file names.
    pub async fn pending(&self, db: &Database) -> Result<Vec<String>> {
        let applied: HashSet<String> = self.applied(db).await?.into_iter().collect();
        Ok(self
            .migrations
            .iter()
            .filter(|migration| !applied.contains(migration.file))
            .map(|migration| migration.file.to_owned())
            .collect())
    }
}

/// Current Unix time in microseconds.
///
/// This is the unit PocketBase v0.42 writes to `_migrations.applied`
/// (`time.Now().UnixMicro()`), so Ferrobase uses it too and the history table
/// is byte-compatible in both directions.
fn now_unix_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-db-{name}-{}-{}",
            std::process::id(),
            now_unix_micros()
        ))
    }

    #[tokio::test]
    async fn registers_the_math_functions_used_by_geo_distance_filters() {
        let dir = temp_dir("math");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");

        let (acos, cos, sin, radians, null_value) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT acos(1.0), cos(0.0), sin(0.0), radians(180.0), radians(NULL)",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, f64>(0)?,
                            row.get::<_, f64>(1)?,
                            row.get::<_, f64>(2)?,
                            row.get::<_, f64>(3)?,
                            row.get::<_, Option<f64>>(4)?,
                        ))
                    },
                )
            })
            .await
            .expect("math query");
        assert!(acos.abs() < 1e-12);
        assert!((cos - 1.0).abs() < 1e-12);
        assert!(sin.abs() < 1e-12);
        assert!((radians - std::f64::consts::PI).abs() < 1e-12);
        assert!(null_value.is_none());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn acquire_conn_borrows_from_the_pool_and_counts_acquisitions() {
        let dir = temp_dir("acquire");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db =
            Database::open_with_options(dir.join("auxiliary.db"), DatabaseOptions::auxiliary())
                .await
                .expect("open db");
        assert_eq!(db.read_pool_size(), 20);
        assert_eq!(db.read_pool_acquisitions(), 0);

        // The counter is shared by clones, so a `Database` moved into another
        // owner (the cron runtime, the request-log writer) is still observable
        // through the app's handle.
        let clone = db.clone();
        {
            let connection = clone.acquire_conn().await.expect("pooled connection");
            connection
                .execute_batch("CREATE TABLE borrowed (id INTEGER)")
                .expect("write through the pooled connection");
        }
        assert_eq!(db.read_pool_acquisitions(), 1);

        let rows = db
            .with_conn(|connection| {
                connection.query_row("SELECT count(*) FROM borrowed", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .await
            .expect("pooled read");
        assert_eq!(rows, 0);
        assert_eq!(db.read_pool_acquisitions(), 2);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn missing_table_error_predicate_is_specific() {
        let dir = temp_dir("missing-table");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");

        let missing_table = db
            .with_conn(|conn| {
                conn.query_row("SELECT 1 FROM ghost_table", [], |row| row.get::<_, i64>(0))
            })
            .await
            .expect_err("missing table must fail");
        assert!(missing_table.is_missing_table(), "{missing_table:?}");

        // A different SQL failure (here a missing column) must keep the
        // generic 500 policy; only the phantom-cache fingerprint maps to 4xx.
        let missing_column = db
            .with_conn(|conn| {
                conn.query_row("SELECT nope FROM _params", [], |row| row.get::<_, i64>(0))
            })
            .await
            .expect_err("missing column must fail");
        assert!(!missing_column.is_missing_table(), "{missing_column:?}");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn opens_and_creates_system_tables() {
        let dir = temp_dir("open");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");

        db.ping().await.expect("ping");
        let tables: Vec<String> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?;
                let rows = stmt.query_map([], |row| row.get(0))?;
                rows.collect()
            })
            .await
            .expect("query tables");

        assert!(tables.iter().any(|t| t == "_params"));
        assert!(tables.iter().any(|t| t == "_collections"));
        assert!(tables.iter().any(|t| t == "_migrations"));
        assert!(db.sqlite_version().await.expect("version").starts_with('3'));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn explicit_busy_timeout_is_applied_to_connections() {
        let dir = temp_dir("busy-timeout");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open_with_busy_timeout(dir.join("data.db"), Duration::from_secs(3))
            .await
            .expect("open db");

        assert_eq!(db.busy_timeout(), Duration::from_secs(3));
        let timeout: i64 = db
            .with_conn(|conn| conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0)))
            .await
            .expect("read busy_timeout");
        assert_eq!(timeout, 3000);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn write_is_visible_to_read_pool() {
        let dir = temp_dir("rw");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");

        db.with_write(|conn| {
            conn.execute(
                "INSERT INTO _params (id, value) VALUES ('test', '{\"ok\":true}')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("insert");

        let value: String = db
            .with_conn(|conn| {
                conn.query_row("SELECT value FROM _params WHERE id = 'test'", [], |row| {
                    row.get(0)
                })
            })
            .await
            .expect("read");
        assert_eq!(value, "{\"ok\":true}");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn close_releases_both_pools_and_is_idempotent() {
        let dir = temp_dir("close");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");
        assert!(!db.is_closed().await);

        db.close().await;
        assert!(db.is_closed().await);
        assert!(matches!(db.ping().await, Err(Error::Closed)));
        assert!(matches!(
            db.with_write(|_| Ok(())).await,
            Err(Error::Closed)
        ));
        assert!(db.begin_transaction_scope().await.is_err());

        // Closing twice is a no-op.
        db.close().await;
        assert!(db.is_closed().await);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn transaction_scope_routes_reads_and_writes() {
        let dir = temp_dir("scope");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");
        db.with_write(|conn| {
            conn.execute_batch("CREATE TABLE scope_test (id INTEGER PRIMARY KEY)")
        })
        .await
        .expect("create table");

        let scope = db.begin_transaction_scope().await.expect("begin scope");
        scope
            .run(async {
                db.with_write(|conn| conn.execute("INSERT INTO scope_test (id) VALUES (1)", []))
                    .await
                    .expect("scoped insert");
                db.with_conn(|conn| {
                    conn.query_row("SELECT COUNT(*) FROM scope_test", [], |row| {
                        row.get::<_, i64>(0)
                    })
                })
                .await
                .expect("scoped read")
            })
            .await;

        // Uncommitted writes are invisible to the shared read pool.
        let outside: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM scope_test", [], |row| row.get(0))
            })
            .await
            .expect("outside read");
        assert_eq!(outside, 0);

        scope.rollback().expect("rollback");
        let after: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM scope_test", [], |row| row.get(0))
            })
            .await
            .expect("post rollback read");
        assert_eq!(after, 0);

        // A committed scope is visible to the pool.
        let scope = db.begin_transaction_scope().await.expect("begin scope");
        scope
            .run(async {
                db.with_write(|conn| conn.execute("INSERT INTO scope_test (id) VALUES (2)", []))
                    .await
                    .expect("scoped insert")
            })
            .await;
        scope.commit().expect("commit");
        let after: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM scope_test", [], |row| row.get(0))
            })
            .await
            .expect("post commit read");
        assert_eq!(after, 1);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Two transaction scopes on different databases can be open at the same
    /// time and each routes only its own database.
    ///
    /// PocketBase's migration runner does exactly this: it wraps the whole run
    /// in an auxiliary transaction (`AuxRunInTransaction`) and each migration
    /// body in a data transaction (`RunInTransaction`). Before the routing table
    /// was keyed by database path, the inner data scope hijacked every
    /// `aux_db()` call, so an aux write landed on `data.db`.
    #[tokio::test]
    async fn transaction_scopes_are_keyed_by_database() {
        let dir = temp_dir("scope-per-db");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let data = Database::open(dir.join("data.db"))
            .await
            .expect("open data");
        let aux = Database::open(dir.join("auxiliary.db"))
            .await
            .expect("open aux");
        data.with_write(|conn| conn.execute_batch("CREATE TABLE data_t (id TEXT PRIMARY KEY)"))
            .await
            .expect("create data table");
        aux.with_write(|conn| conn.execute_batch("CREATE TABLE aux_t (id TEXT PRIMARY KEY)"))
            .await
            .expect("create aux table");

        let aux_scope = aux.begin_transaction_scope().await.expect("aux scope");
        let result = aux_scope
            .run(async {
                let data_scope = data.begin_transaction_scope().await.expect("data scope");
                let routed = data_scope
                    .run(async {
                        // Each write must reach its own database inside the
                        // nested scopes, and each must be visible to the other
                        // scope's connection (same SQLite file per database).
                        data.with_write(|conn| {
                            conn.execute("INSERT INTO data_t (id) VALUES ('data')", [])
                        })
                        .await
                        .expect("data insert");
                        aux.with_write(|conn| {
                            conn.execute("INSERT INTO aux_t (id) VALUES ('aux')", [])
                        })
                        .await
                        .expect("aux insert");
                        (data.in_transaction_scope(), aux.in_transaction_scope())
                    })
                    .await;
                (data_scope, routed)
            })
            .await;

        let (data_scope, (data_scoped, aux_scoped)) = result;
        assert!(data_scoped, "data scope must be active for data.db");
        assert!(aux_scoped, "aux scope must stay active for auxiliary.db");

        // The data write is uncommitted and invisible through the read pool,
        // while the aux write is equally uncommitted in its own transaction.
        let data_outside: i64 = data
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM data_t", [], |row| row.get(0)))
            .await
            .expect("data read");
        let aux_outside: i64 = aux
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM aux_t", [], |row| row.get(0)))
            .await
            .expect("aux read");
        assert_eq!((data_outside, aux_outside), (0, 0));

        data_scope.commit().expect("commit data");
        aux_scope.commit().expect("commit aux");
        let data_outside: i64 = data
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM data_t", [], |row| row.get(0)))
            .await
            .expect("data read after commit");
        let aux_outside: i64 = aux
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM aux_t", [], |row| row.get(0)))
            .await
            .expect("aux read after commit");
        assert_eq!((data_outside, aux_outside), (1, 1));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A dedicated transaction scope holds the fair writer gate; a
    /// [`Database::transaction`] started while it is open must wait on that
    /// gate (not enter the writer connection's transaction) and then complete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transaction_waits_for_the_shared_fair_gate() {
        let dir = temp_dir("gate-waits");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");
        db.with_write(|conn| conn.execute_batch("CREATE TABLE gate_test (id INTEGER PRIMARY KEY)"))
            .await
            .expect("create table");

        let scope = db.begin_transaction_scope().await.expect("begin scope");
        scope
            .run(async {
                db.with_write(|conn| conn.execute("INSERT INTO gate_test (id) VALUES (1)", []))
                    .await
                    .expect("scoped insert");
            })
            .await;

        let entered = Arc::new(tokio::sync::Notify::new());
        let writer = {
            let db = db.clone();
            let entered = Arc::clone(&entered);
            tokio::spawn(async move {
                db.transaction(move |conn| {
                    entered.notify_one();
                    conn.execute("INSERT INTO gate_test (id) VALUES (2)", [])?;
                    Ok(())
                })
                .await
            })
        };

        // The closure must not start while the scope owns the gate. Before the
        // fix the transaction took only the writer mutex (a different
        // connection), so it entered immediately and then raced BEGIN
        // IMMEDIATE for SQLite's write lock.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), entered.notified())
                .await
                .is_err(),
            "transaction entered while a transaction scope held the fair gate"
        );

        scope.commit().expect("commit scope");
        tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("the gated transaction must run after the scope released the gate")
            .expect("join writer")
            .expect("writer transaction");

        let rows: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM gate_test", [], |row| row.get(0))
            })
            .await
            .expect("count rows");
        assert_eq!(rows, 2);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// The reverse order: a writer transaction holds the gate and a scope from
    /// another task waits for it instead of deadlocking.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scope_waits_for_a_writer_transaction_without_deadlock() {
        let dir = temp_dir("gate-reverse");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");
        db.with_write(|conn| {
            conn.execute_batch("CREATE TABLE gate_reverse (id INTEGER PRIMARY KEY)")
        })
        .await
        .expect("create table");

        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let entered = Arc::new(tokio::sync::Notify::new());
        let writer = {
            let db = db.clone();
            let entered = Arc::clone(&entered);
            tokio::spawn(async move {
                db.transaction(move |conn| {
                    entered.notify_one();
                    // Block the closure (and therefore the gate) until the test
                    // has observed that the competing scope is waiting.
                    release_rx.recv().expect("release signal");
                    conn.execute("INSERT INTO gate_reverse (id) VALUES (1)", [])?;
                    Ok(())
                })
                .await
            })
        };
        entered.notified().await;

        let scope_started = Arc::new(tokio::sync::Notify::new());
        let scope = {
            let db = db.clone();
            let scope_started = Arc::clone(&scope_started);
            tokio::spawn(async move {
                let scope = db.begin_transaction_scope().await?;
                scope_started.notify_one();
                scope
                    .run(async {
                        db.with_write(|conn| {
                            conn.execute("INSERT INTO gate_reverse (id) VALUES (2)", [])
                        })
                        .await
                    })
                    .await?;
                scope.commit()
            })
        };

        assert!(
            tokio::time::timeout(Duration::from_millis(300), scope_started.notified())
                .await
                .is_err(),
            "scope started while a writer transaction held the fair gate"
        );

        release_tx.send(()).expect("release writer");
        tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("writer must finish")
            .expect("join writer")
            .expect("writer transaction");
        tokio::time::timeout(Duration::from_secs(5), scope)
            .await
            .expect("scope must run after the writer released the gate")
            .expect("join scope")
            .expect("scoped write");

        let rows: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM gate_reverse", [], |row| row.get(0))
            })
            .await
            .expect("count rows");
        assert_eq!(rows, 2);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A failed transaction rolls back, and a committed/rolled-back scope
    /// returns its connection to the warm pool with no open transaction.
    #[tokio::test]
    async fn rollback_leaves_no_rows_and_scope_connection_is_reused() {
        let dir = temp_dir("scope-reuse");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");
        db.with_write(|conn| {
            conn.execute_batch("CREATE TABLE reuse_test (id INTEGER PRIMARY KEY)")
        })
        .await
        .expect("create table");
        let opened_before = db.transactions.opened.load(Ordering::SeqCst);

        let scope = db.begin_transaction_scope().await.expect("begin scope");
        timeout_scope(&scope, async {
            db.with_write(|conn| conn.execute("INSERT INTO reuse_test (id) VALUES (1)", []))
                .await
                .expect("scoped insert");
        })
        .await;
        scope.rollback().expect("rollback");

        let rows: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM reuse_test", [], |row| row.get(0))
            })
            .await
            .expect("count after rollback");
        assert_eq!(rows, 0, "a rolled-back scope must not persist rows");

        let scope = db.begin_transaction_scope().await.expect("begin scope");
        timeout_scope(&scope, async {
            db.with_write(|conn| conn.execute("INSERT INTO reuse_test (id) VALUES (2)", []))
                .await
                .expect("scoped insert");
        })
        .await;
        scope.commit().expect("commit");
        let rows: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM reuse_test", [], |row| row.get(0))
            })
            .await
            .expect("count after commit");
        assert_eq!(rows, 1);

        // Both scopes reused one physical connection: open + configure is paid
        // once, not per transaction.
        assert_eq!(
            db.transactions.opened.load(Ordering::SeqCst) - opened_before,
            1,
            "the second scope must reuse the warm connection"
        );
        {
            let pool = db.transactions.pool.lock().expect("pool");
            assert_eq!(pool.len(), 1, "the committed connection must be warm");
            assert!(
                pool.iter().all(Connection::is_autocommit),
                "a recycled connection must not carry an open transaction"
            );
        }

        // The warm connection is actually usable for another transaction.
        let scope = db.begin_transaction_scope().await.expect("begin scope");
        timeout_scope(&scope, async {
            let count: i64 = db
                .with_conn(|conn| {
                    conn.query_row("SELECT COUNT(*) FROM reuse_test", [], |row| row.get(0))
                })
                .await
                .expect("scoped read");
            assert_eq!(count, 1);
        })
        .await;
        scope.commit().expect("commit reused connection");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Dropping a scope without commit/rollback rolls the transaction back and
    /// still recycles a clean connection.
    #[tokio::test]
    async fn dropped_scope_rolls_back_and_recycles_a_clean_connection() {
        let dir = temp_dir("scope-drop");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");
        db.with_write(|conn| conn.execute_batch("CREATE TABLE drop_test (id INTEGER PRIMARY KEY)"))
            .await
            .expect("create table");

        {
            let scope = db.begin_transaction_scope().await.expect("begin scope");
            timeout_scope(&scope, async {
                db.with_write(|conn| conn.execute("INSERT INTO drop_test (id) VALUES (1)", []))
                    .await
                    .expect("scoped insert");
            })
            .await;
            // No commit/rollback: Drop owns the cleanup.
        }

        let rows: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM drop_test", [], |row| row.get(0))
            })
            .await
            .expect("count after drop");
        assert_eq!(rows, 0, "a dropped scope must roll its transaction back");

        {
            let pool = db.transactions.pool.lock().expect("pool");
            assert!(
                pool.iter().all(Connection::is_autocommit),
                "a dropped scope must not cache an open transaction"
            );
        }

        // The recycled connection is usable and the writer is not stuck.
        let scope = db.begin_transaction_scope().await.expect("begin scope");
        timeout_scope(&scope, async {
            db.with_write(|conn| conn.execute("INSERT INTO drop_test (id) VALUES (2)", []))
                .await
                .expect("scoped insert");
        })
        .await;
        scope.commit().expect("commit");
        let rows: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM drop_test", [], |row| row.get(0))
            })
            .await
            .expect("count after reused commit");
        assert_eq!(rows, 1);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A [`Database::transaction`] nested in a scope must not wait on the gate
    /// the scope itself holds; it runs as a savepoint so the failed unit rolls
    /// back alone and the outer transaction can still commit.
    #[tokio::test]
    async fn nested_transaction_runs_as_a_savepoint_inside_a_scope() {
        let dir = temp_dir("nested-savepoint");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");
        db.with_write(|conn| {
            conn.execute_batch("CREATE TABLE nested_test (id INTEGER PRIMARY KEY)")
        })
        .await
        .expect("create table");

        let scope = db.begin_transaction_scope().await.expect("begin scope");
        let visible = tokio::time::timeout(
            Duration::from_secs(5),
            scope.run(async {
                db.with_write(|conn| conn.execute("INSERT INTO nested_test (id) VALUES (1)", []))
                    .await
                    .expect("outer insert");
                db.transaction(|conn| {
                    conn.execute("INSERT INTO nested_test (id) VALUES (2)", [])?;
                    Ok(())
                })
                .await
                .expect("nested transaction");

                let failed = db
                    .transaction(|conn| {
                        conn.execute("INSERT INTO nested_test (id) VALUES (3)", [])?;
                        Err::<(), Error>(Error::Transaction("nested failure".to_owned()))
                    })
                    .await;
                assert!(failed.is_err(), "the nested unit must report its error");

                // The failed savepoint rolled back only id 3.
                db.with_conn(|conn| {
                    conn.query_row("SELECT COUNT(*) FROM nested_test", [], |row| {
                        row.get::<_, i64>(0)
                    })
                })
                .await
                .expect("scoped read")
            }),
        )
        .await
        .expect("nested transaction inside a scope must not deadlock");
        assert_eq!(visible, 2, "savepoint rollback must keep outer rows");

        scope.commit().expect("commit scope");
        let rows: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM nested_test", [], |row| row.get(0))
            })
            .await
            .expect("count after commit");
        assert_eq!(rows, 2);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Runs a scoped future under a timeout so a gate deadlock fails the test
    /// instead of hanging the harness.
    async fn timeout_scope<T>(scope: &TransactionScope, future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), scope.run(future))
            .await
            .expect("scoped future must not deadlock")
    }

    fn create_a(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch("CREATE TABLE mig_a (id INTEGER PRIMARY KEY)")
    }

    fn drop_a(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch("DROP TABLE IF EXISTS mig_a")
    }

    fn create_b(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch("CREATE TABLE mig_b (id INTEGER PRIMARY KEY)")
    }

    fn drop_b(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch("DROP TABLE IF EXISTS mig_b")
    }

    fn failing(_conn: &Connection) -> rusqlite::Result<()> {
        Err(rusqlite::Error::ExecuteReturnedResults)
    }

    #[tokio::test]
    async fn migrations_apply_once_in_order_and_rollback_on_failure() {
        let dir = temp_dir("migrations");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.expect("open db");

        let mut runner = MigrationsRunner::new();
        runner.register(Migration {
            file: "1_init.go",
            up: create_a,
            down: drop_a,
        });
        runner.register(Migration {
            file: "2_b.go",
            up: create_b,
            down: drop_b,
        });

        assert_eq!(
            runner.pending(&db).await.unwrap(),
            vec!["1_init.go", "2_b.go"]
        );
        assert_eq!(runner.up(&db).await.unwrap(), vec!["1_init.go", "2_b.go"]);
        assert!(runner.up(&db).await.unwrap().is_empty());
        assert_eq!(runner.applied(&db).await.unwrap().len(), 2);

        assert_eq!(runner.down(&db, 1).await.unwrap(), vec!["2_b.go"]);
        assert_eq!(runner.applied(&db).await.unwrap(), vec!["1_init.go"]);

        // A failing migration must not be recorded.
        runner.register(Migration {
            file: "3_bad.go",
            up: failing,
            down: |_| Ok(()),
        });
        assert!(runner.up(&db).await.is_err());
        // 2_b was re-applied before 3_bad failed; the failed migration is not recorded.
        assert_eq!(
            runner.applied(&db).await.unwrap(),
            vec!["1_init.go", "2_b.go"]
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A recursive CTE that outlives any test-scale deadline by a wide margin.
    const LONG_QUERY: &str = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100000000) \
         SELECT COUNT(*) FROM cnt";

    async fn timeout_db(name: &str, timeout: Duration) -> (PathBuf, Database) {
        let dir = temp_dir(name);
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db =
            Database::open_with_timeouts(dir.join("data.db"), Duration::from_millis(500), timeout)
                .await
                .expect("open db");
        (dir, db)
    }

    #[tokio::test]
    async fn long_query_is_cancelled_near_the_deadline() {
        let timeout = Duration::from_millis(150);
        let (dir, db) = timeout_db("query-deadline", timeout).await;

        let started = Instant::now();
        let error = db
            .with_conn(|conn| conn.query_row(LONG_QUERY, [], |row| row.get::<_, i64>(0)))
            .await
            .expect_err("long query must be cancelled");
        let elapsed = started.elapsed();

        assert!(
            matches!(error, Error::QueryTimeout { .. }),
            "expected a query timeout, got {error:?}"
        );
        assert!(error.is_query_timeout());
        // Go's error text for an expired per-query context.
        assert_eq!(error.to_string(), "context deadline exceeded");
        assert!(
            elapsed >= timeout,
            "query returned before the deadline: {elapsed:?}"
        );
        assert!(
            elapsed < timeout + Duration::from_secs(2),
            "query slept past the deadline: {elapsed:?}"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn pre_cancelled_token_is_a_typed_cancellation() {
        let (dir, db) = timeout_db("cancel-early", Duration::from_secs(30)).await;

        let token = CancellationToken::new();
        token.cancel();
        let error = db
            .with_conn_until(Some(token), |_conn| Ok(()))
            .await
            .expect_err("pre-cancelled read must fail");
        assert!(matches!(error, Error::Cancelled), "{error:?}");
        assert!(error.is_cancelled());
        assert!(!error.is_query_timeout());

        // Writes reject an already-cancelled token before taking the lock.
        let token = CancellationToken::new();
        token.cancel();
        let error = db
            .with_write_until(Some(token), |_conn| Ok(()))
            .await
            .expect_err("pre-cancelled write must fail");
        assert!(matches!(error, Error::Cancelled), "{error:?}");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_token_interrupts_a_long_read() {
        let (dir, db) = timeout_db("cancel-running", Duration::from_secs(30)).await;

        let token = CancellationToken::new();
        let observed = token.clone();
        let reader = {
            let db = db.clone();
            tokio::spawn(async move {
                db.with_conn_until(Some(observed), |conn| {
                    conn.query_row(LONG_QUERY, [], |row| row.get::<_, i64>(0))
                })
                .await
            })
        };

        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();

        let error = tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("cancellation must stop the query promptly")
            .expect("join reader")
            .expect_err("long query must be cancelled");
        assert!(matches!(error, Error::Cancelled), "{error:?}");

        // The interrupted connection returns to the pool usable.
        let value: i64 = db
            .with_conn(|conn| conn.query_row("SELECT 5", [], |row| row.get(0)))
            .await
            .expect("read after cancellation");
        assert_eq!(value, 5);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn normal_reads_are_unaffected_by_the_deadline() {
        let (dir, db) = timeout_db("query-fast", Duration::from_secs(5)).await;

        for _ in 0..5 {
            let value: i64 = db
                .with_conn(|conn| conn.query_row("SELECT 42", [], |row| row.get(0)))
                .await
                .expect("short query");
            assert_eq!(value, 42);
        }
        let tables: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("schema query");
        assert!(tables >= 3);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn pooled_connection_is_reusable_after_a_timeout() {
        let timeout = Duration::from_millis(100);
        let (dir, db) = timeout_db("query-pool-reuse", timeout).await;

        // The pool starts with a single object and hands the same connection
        // back to sequential callers, so this exercises the reset path on the
        // actual connection that was interrupted.
        for _ in 0..3 {
            let error = db
                .with_conn(|conn| conn.query_row(LONG_QUERY, [], |row| row.get::<_, i64>(0)))
                .await
                .expect_err("long query must be cancelled");
            assert!(matches!(error, Error::QueryTimeout { .. }), "{error:?}");

            let value: i64 = db
                .with_conn(|conn| conn.query_row("SELECT 7", [], |row| row.get(0)))
                .await
                .expect("connection must be usable after an interrupt");
            assert_eq!(value, 7);
        }

        // A scoped transaction reader also resets its deadline and stays usable.
        let scope = db.begin_transaction_scope().await.expect("begin scope");
        scope
            .run(async {
                let error = db
                    .with_conn(|conn| conn.query_row(LONG_QUERY, [], |row| row.get::<_, i64>(0)))
                    .await
                    .expect_err("scoped long query must be cancelled");
                assert!(matches!(error, Error::QueryTimeout { .. }), "{error:?}");

                let value: i64 = db
                    .with_conn(|conn| conn.query_row("SELECT 9", [], |row| row.get(0)))
                    .await
                    .expect("scoped connection must be usable after an interrupt");
                assert_eq!(value, 9);
            })
            .await;
        scope.rollback().expect("rollback");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_queries_cancel_only_the_slow_ones() {
        let timeout = Duration::from_millis(150);
        let (_dir, db) = timeout_db("query-concurrent", timeout).await;

        let mut tasks = Vec::new();
        for index in 0..8 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                if index % 2 == 0 {
                    let result = db
                        .with_conn(|conn| {
                            conn.query_row(LONG_QUERY, [], |row| row.get::<_, i64>(0))
                        })
                        .await;
                    assert!(
                        matches!(result, Err(Error::QueryTimeout { .. })),
                        "slot {index}: {result:?}"
                    );
                } else {
                    let value: i64 = db
                        .with_conn(|conn| conn.query_row("SELECT 11", [], |row| row.get(0)))
                        .await
                        .expect("fast query");
                    assert_eq!(value, 11);
                }
            }));
        }
        for task in tasks {
            task.await.expect("task");
        }

        // Every worker and pool slot still answers normally afterwards.
        for _ in 0..8 {
            let value: i64 = db
                .with_conn(|conn| conn.query_row("SELECT 13", [], |row| row.get(0)))
                .await
                .expect("fast query after concurrency");
            assert_eq!(value, 13);
        }

        let _ = tokio::fs::remove_dir_all(&_dir).await;
    }

    #[tokio::test]
    async fn zero_query_timeout_disables_the_deadline() {
        let dir = temp_dir("query-timeout-zero");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open_with_timeouts(
            dir.join("data.db"),
            Duration::from_millis(500),
            Duration::ZERO,
        )
        .await
        .expect("open db");

        assert_eq!(db.query_timeout(), None);
        // A small CTE that would exceed a 1ms budget still completes, proving
        // no progress handler is armed.
        let value: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 200000) \
                     SELECT COUNT(*) FROM cnt",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("query without a deadline");
        assert_eq!(value, 200_000);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn unbounded_reads_ignore_the_query_deadline() {
        // Backup snapshots and `/api/sql` run outside `--queryTimeout`
        // upstream, so their Ferrobase entry point must not arm a deadline.
        let dir = temp_dir("query-timeout-unbounded");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open_with_timeouts(
            dir.join("data.db"),
            Duration::from_millis(500),
            Duration::from_millis(1),
        )
        .await
        .expect("open db");

        let value: i64 = db
            .with_conn_unbounded(|conn| {
                conn.query_row(
                    "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 200000) \
                     SELECT COUNT(*) FROM cnt",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("unbounded query");
        assert_eq!(value, 200_000);

        // The bounded variant on the same database still times out.
        let error = db
            .with_conn(|conn| conn.query_row(LONG_QUERY, [], |row| row.get::<_, i64>(0)))
            .await
            .expect_err("bounded query must time out");
        assert!(matches!(error, Error::QueryTimeout { .. }), "{error:?}");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    fn busy_sqlite_error() -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: ErrorCode::DatabaseBusy,
                extended_code: 5, // SQLITE_BUSY
            },
            Some("database is locked".to_owned()),
        )
    }

    #[test]
    fn lock_retry_policy_matches_pocketbase() {
        // `defaultMaxLockRetries = 12`, and Go's 1-based counter means the
        // first sleep is 100 ms (intervals[1]).
        assert_eq!(LOCK_RETRY_MAX_ATTEMPTS, 12);
        assert_eq!(lock_retry_delay(1), Duration::from_millis(100));
        assert_eq!(lock_retry_delay(2), Duration::from_millis(150));
        assert_eq!(lock_retry_delay(3), Duration::from_millis(200));
        assert_eq!(lock_retry_delay(4), Duration::from_millis(300));
        assert_eq!(lock_retry_delay(5), Duration::from_millis(400));
        assert_eq!(lock_retry_delay(6), Duration::from_millis(500));
        assert_eq!(lock_retry_delay(7), Duration::from_millis(700));
        assert_eq!(lock_retry_delay(8), Duration::from_millis(1000));
        assert_eq!(lock_retry_delay(12), Duration::from_millis(1000));

        let busy = Error::Sqlite(busy_sqlite_error());
        assert!(busy.is_lock_error());
        // Retry 1 (attempt counter 0) sleeps 100 ms, ... retry 11 sleeps 1 s,
        // and the 13th call is terminal: 12 retries after the first attempt.
        assert_eq!(next_lock_retry(0, &busy), Some(Duration::from_millis(100)));
        assert_eq!(next_lock_retry(1, &busy), Some(Duration::from_millis(150)));
        assert_eq!(next_lock_retry(6, &busy), Some(Duration::from_millis(700)));
        assert_eq!(next_lock_retry(7, &busy), Some(Duration::from_millis(1000)));
        assert_eq!(
            next_lock_retry(11, &busy),
            Some(Duration::from_millis(1000))
        );
        assert_eq!(next_lock_retry(12, &busy), None);

        // Only busy/locked errors are retried.
        assert!(!Error::Closed.is_lock_error());
        assert!(
            !Error::QueryTimeout {
                timeout: Duration::from_secs(1)
            }
            .is_lock_error()
        );
        assert_eq!(next_lock_retry(0, &Error::Closed), None);
    }

    #[test]
    fn lock_error_detection_covers_codes_and_driver_text() {
        assert!(is_locked_sqlite_error(&busy_sqlite_error()));
        assert!(is_locked_sqlite_error(&rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: ErrorCode::DatabaseLocked,
                extended_code: 6, // SQLITE_LOCKED
            },
            None,
        )));
        // PocketBase matches the driver text too; a differing code must still
        // be treated as contention.
        assert!(is_locked_sqlite_error(&rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: ErrorCode::InternalMalfunction,
                extended_code: 1,
            },
            Some("table is locked".to_owned()),
        )));
        assert!(!is_locked_sqlite_error(&rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: ErrorCode::InternalMalfunction,
                extended_code: 1,
            },
            Some("no such table: ghost".to_owned()),
        )));
    }

    #[tokio::test]
    async fn retry_on_lock_does_not_retry_non_lock_errors() {
        // The 12-retry budget itself is pinned by the policy test above; this
        // asserts the terminal branch runs `op` exactly once.
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let error = retry_on_lock(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(Error::Closed)
        })
        .await
        .expect_err("non-lock errors are terminal");
        assert!(matches!(error, Error::Closed));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
