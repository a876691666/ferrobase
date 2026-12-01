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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deadpool::managed::{Manager, Metrics, Pool, RecycleResult};
use rusqlite::{Connection, ErrorCode, Transaction, params};
use tokio::sync::Mutex;

tokio::task_local! {
    /// Connection override installed by [`TransactionScope::run`].
    ///
    /// While set, every [`Database::with_conn`]/[`Database::with_write`] call in
    /// the current task is routed through this connection so that a sequence of
    /// handler calls shares one SQLite transaction (PocketBase's `txApp`).
    static SCOPED_CONNECTION: Arc<StdMutex<Connection>>;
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
}

impl Error {
    /// Returns `true` for a query cancelled by the per-query deadline.
    #[must_use]
    pub fn is_query_timeout(&self) -> bool {
        matches!(self, Self::QueryTimeout { .. })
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
    /// query deadline into [`Error::QueryTimeout`].
    fn from_query_error(error: rusqlite::Error, timed_out: bool, timeout: Duration) -> Self {
        if timed_out
            && matches!(
                &error,
                rusqlite::Error::SqliteFailure(inner, _)
                    if inner.code == ErrorCode::OperationInterrupted
            )
        {
            Self::QueryTimeout { timeout }
        } else {
            Self::Sqlite(error)
        }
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
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// PocketBase's default SELECT deadline (`core.DefaultQueryTimeout`).
pub const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Approximate SQLite VM instructions between two deadline checks.
///
/// Small enough to stop a long query promptly (a recursive CTE executes
/// millions of instructions per second), large enough that the callback is not
/// measurable overhead for short statements.
const QUERY_TIMEOUT_PROGRESS_OPS: i32 = 1000;

/// Cancels the statement currently running on `conn` once `timeout` elapses.
///
/// SQLite's progress handler is invoked every [`QUERY_TIMEOUT_PROGRESS_OPS`]
/// VM instructions; returning `true` makes the statement fail with
/// `SQLITE_INTERRUPT`. The handler is installed on the connection for the
/// duration of one query only and cleared afterwards (also on panic), so a
/// pooled connection can never inherit a stale deadline.
///
/// This is the Rust equivalent of Go's per-query
/// `context.WithTimeout` wrapping in `execLockRetry`: it aborts CPU-bound
/// statements (recursive CTEs, cross joins, expensive sorts), not just lock
/// waits.
fn with_query_deadline<T>(
    conn: &mut Connection,
    timeout: Option<Duration>,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<T> {
    let Some(timeout) = timeout else {
        return f(conn).map_err(Error::Sqlite);
    };

    let deadline = Instant::now() + timeout;
    let timed_out = Arc::new(AtomicBool::new(false));
    let expired = Arc::clone(&timed_out);
    conn.progress_handler(
        QUERY_TIMEOUT_PROGRESS_OPS,
        Some(move || {
            if Instant::now() >= deadline {
                expired.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        }),
    )?;

    // Always remove the handler, even if the query closure panics; otherwise a
    // recycled connection could be interrupted by a deadline from the past.
    let outcome = catch_unwind(AssertUnwindSafe(|| f(conn)));
    let _ = conn.progress_handler(0, None::<fn() -> bool>);

    match outcome {
        Ok(result) => result.map_err(|error| {
            Error::from_query_error(error, timed_out.load(Ordering::SeqCst), timeout)
        }),
        Err(panic) => std::panic::resume_unwind(panic),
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
        configure(&conn, self.busy_timeout)?;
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

/// Applies the connection-level PRAGMAs PocketBase relies on.
///
/// `busy_timeout` bounds how long a statement waits for a competing writer
/// before returning `SQLITE_BUSY`. PocketBase keeps this at 10s independently
/// of `--queryTimeout`; Ferrobase derives it from the same flag for historical
/// reasons. The per-query cancellation budget is enforced separately by
/// [`with_query_deadline`].
fn configure(conn: &Connection, busy_timeout: Duration) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;",
    )?;
    register_math_functions(conn)?;
    conn.busy_timeout(busy_timeout)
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

/// A clonable SQLite handle with a serialized writer and a read pool.
#[derive(Clone)]
pub struct Database {
    path: PathBuf,
    read_pool: Pool<SqliteManager>,
    busy_timeout: Duration,
    /// Per-read-statement deadline (`--queryTimeout`). `None` disables it.
    query_timeout: Option<Duration>,
    /// `None` once [`Database::close`] released the writer.
    write: Arc<Mutex<Option<Connection>>>,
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
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with_timeouts(path, DEFAULT_BUSY_TIMEOUT, DEFAULT_QUERY_TIMEOUT).await
    }

    /// Opens the database with an explicit SQLite lock-wait budget.
    ///
    /// The per-query deadline stays at PocketBase's
    /// [`DEFAULT_QUERY_TIMEOUT`].
    pub async fn open_with_busy_timeout(
        path: impl Into<PathBuf>,
        busy_timeout: Duration,
    ) -> Result<Self> {
        Self::open_with_timeouts(path, busy_timeout, DEFAULT_QUERY_TIMEOUT).await
    }

    /// Opens the database with explicit lock-wait and query budgets.
    ///
    /// `query_timeout` is PocketBase's `--queryTimeout`: every read executed
    /// through [`Database::with_conn`] is cancelled once it elapses. A zero
    /// duration disables the deadline (the CLI/config layer normalizes `0` and
    /// negative values to [`DEFAULT_QUERY_TIMEOUT`] like Go's `BaseAppConfig`).
    pub async fn open_with_timeouts(
        path: impl Into<PathBuf>,
        busy_timeout: Duration,
        query_timeout: Duration,
    ) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let write_conn = Connection::open(&path)?;
        configure(&write_conn, busy_timeout)?;
        write_conn.execute_batch(BOOTSTRAP_SCHEMA)?;

        let manager = SqliteManager {
            path: path.clone(),
            busy_timeout,
        };
        let read_pool = Pool::builder(manager)
            .max_size(8)
            .build()
            .map_err(|err| Error::Build(err.to_string()))?;

        Ok(Self {
            path,
            read_pool,
            busy_timeout,
            query_timeout: (!query_timeout.is_zero()).then_some(query_timeout),
            write: Arc::new(Mutex::new(Some(write_conn))),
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
        self.with_conn_deadline(self.query_timeout, f).await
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
        self.with_conn_deadline(None, f).await
    }

    async fn with_conn_deadline<T>(
        &self,
        deadline: Option<Duration>,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        if let Ok(conn) = SCOPED_CONNECTION.try_with(Arc::clone) {
            let mut conn = conn
                .lock()
                .map_err(|_| Error::Transaction("scoped connection poisoned".to_owned()))?;
            return with_query_deadline(&mut conn, deadline, f);
        }

        let mut conn = self.read_pool.get().await.map_err(|err| match err {
            deadpool::managed::PoolError::Closed => Error::Closed,
            other => Error::Pool(other.to_string()),
        })?;
        with_query_deadline(&mut conn, deadline, f)
    }

    /// Runs a closure against the single serialized write connection.
    ///
    /// When a [`TransactionScope`] is active in the current task the write is
    /// executed on the scope's connection instead.
    pub async fn with_write<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        if let Ok(conn) = SCOPED_CONNECTION.try_with(Arc::clone) {
            let mut conn = conn
                .lock()
                .map_err(|_| Error::Transaction("scoped connection poisoned".to_owned()))?;
            return f(&mut conn).map_err(Error::Sqlite);
        }

        let mut guard = self.write.lock().await;
        let conn = guard.as_mut().ok_or(Error::Closed)?;
        f(conn).map_err(Error::Sqlite)
    }

    /// Reports whether the current task already runs inside a
    /// [`TransactionScope`].
    ///
    /// Callers that need a transaction for a multi-statement operation (e.g.
    /// the record delete cascade) must not open a nested `BEGIN IMMEDIATE`
    /// while a batch transaction is active: they should reuse the surrounding
    /// scope instead.
    #[must_use]
    pub fn in_transaction_scope(&self) -> bool {
        SCOPED_CONNECTION.try_with(|_| ()).is_ok()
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
        let conn = Connection::open(&self.path)?;
        configure(&conn, self.busy_timeout)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(TransactionScope {
            connection: Arc::new(StdMutex::new(conn)),
        })
    }

    /// Runs a closure inside an immediate transaction on the write connection.
    ///
    /// The closure returns [`Result`]; an `Err` rolls the transaction back.
    pub async fn transaction<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut guard = self.write.lock().await;
        let conn = guard.as_mut().ok_or(Error::Closed)?;
        let tx = conn.transaction()?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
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
    connection: Arc<StdMutex<Connection>>,
}

impl std::fmt::Debug for TransactionScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionScope").finish_non_exhaustive()
    }
}

impl TransactionScope {
    /// Runs `future` with all [`Database`] operations of the current task
    /// routed through this scope's connection.
    pub async fn run<T>(&self, future: impl Future<Output = T>) -> T {
        SCOPED_CONNECTION
            .scope(Arc::clone(&self.connection), future)
            .await
    }

    /// Commits the transaction.
    pub fn commit(&self) -> Result<()> {
        self.execute("COMMIT")
    }

    /// Rolls the transaction back.
    pub fn rollback(&self) -> Result<()> {
        self.execute("ROLLBACK")
    }

    fn execute(&self, sql: &str) -> Result<()> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| Error::Transaction("scoped connection poisoned".to_owned()))?;
        conn.execute_batch(sql)?;
        Ok(())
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
    /// Returns the file names that were applied.
    pub async fn up(&self, db: &Database) -> Result<Vec<String>> {
        let mut applied_names = Vec::new();
        for migration in &self.migrations {
            let exists: Option<i64> = db
                .with_conn(|conn| {
                    conn.query_row(
                        &format!("SELECT applied FROM {MIGRATIONS_TABLE} WHERE file = ?1"),
                        [migration.file],
                        |row| row.get(0),
                    )
                    .map(Some)
                    .or_else(|err| match err {
                        rusqlite::Error::QueryReturnedNoRows => Ok(None),
                        other => Err(other),
                    })
                })
                .await?;

            if exists.is_some() {
                continue;
            }

            db.transaction(|tx| {
                (migration.up)(tx)?;
                tx.execute(
                    &format!("INSERT INTO {MIGRATIONS_TABLE} (file, applied) VALUES (?1, ?2)"),
                    params![migration.file, now_unix_micros()],
                )?;
                Ok(())
            })
            .await?;
            applied_names.push(migration.file.to_owned());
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
}
