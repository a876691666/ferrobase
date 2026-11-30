//! SQLite access for Ferrobase.
//!
//! Uses native SQLite (via `rusqlite` + `bundled`) rather than a pure-Go
//! implementation. The pool is intentionally explicit: PocketBase separates
//! read and write connections, and later milestones mirror that with two
//! pools. M0 exposes a single pool plus the bootstrap schema.

use std::path::{Path, PathBuf};

use deadpool::managed::{Manager, Metrics, Pool, RecycleResult};
use rusqlite::Connection;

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
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Bootstrap schema mirroring PocketBase's `_params`, `_collections` and
/// `_migrations` tables.
///
/// `IF NOT EXISTS` keeps an existing PocketBase `pb_data` directory openable.
/// Field/collection table synchronization is implemented in M1.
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

struct SqliteManager {
    path: PathBuf,
}

impl Manager for SqliteManager {
    type Type = Connection;
    type Error = rusqlite::Error;

    async fn create(&self) -> std::result::Result<Self::Type, Self::Error> {
        let conn = Connection::open(&self.path)?;
        configure(&conn)?;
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
fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA busy_timeout = 10000;
         PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;",
    )
}

/// A clonable SQLite handle backed by a connection pool.
#[derive(Clone)]
pub struct Database {
    path: PathBuf,
    pool: Pool<SqliteManager>,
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
        let path = path.into();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let manager = SqliteManager { path: path.clone() };
        let pool = Pool::builder(manager)
            .max_size(8)
            .build()
            .map_err(|err| Error::Build(err.to_string()))?;

        let db = Self { path, pool };
        db.init_schema().await?;
        Ok(db)
    }

    /// Path of the SQLite file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Runs a short, blocking read against a pooled connection.
    ///
    /// M1 moves long queries behind `spawn_blocking`; short bootstrap queries
    /// are fine on the async worker during startup.
    pub async fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|err| Error::Pool(err.to_string()))?;
        f(&conn).map_err(Error::Sqlite)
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

    async fn init_schema(&self) -> Result<()> {
        self.with_conn(|conn| conn.execute_batch(BOOTSTRAP_SCHEMA))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn opens_and_creates_system_tables() {
        let dir = std::env::temp_dir().join(format!("ferrobase-db-test-{}", std::process::id()));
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
}
