//! Startup migration behavior (`serve` parity).
//!
//! PocketBase applies the application migration registry at the top of
//! `apis.Serve`, after bootstrap and before the router/listener exist. These
//! tests exercise the Ferrobase equivalent (`migrations_startup::apply_on_start`)
//! against a real bootstrapped [`App`], plus the concurrency guarantees of
//! `MigrationsRunner::up`.
//!
//! The CLI is a binary-only crate, so the modules under test are compiled into
//! this integration test with `#[path]`. That keeps the production files in
//! `src/` untouched by test-only wiring.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferrobase_core::app::{AppMigration, AppMigrationFuture, AppMigrations};
use ferrobase_core::{App, Config};
use ferrobase_db::{Database, Migration, MigrationsRunner};
use rusqlite::Connection;

#[path = "../src/migrate.rs"]
mod migrate;
#[path = "../src/migrations.rs"]
mod migrations;
#[path = "../src/migrations_startup.rs"]
mod migrations_startup;

fn unique_dir(label: &str) -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-cli-startup-migrations-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

/// Bootstraps an app in a unique temp directory (bootstrap seeds the eight
/// PocketBase system history rows, exactly like `serve` before migrations).
async fn test_app(label: &str) -> (std::path::PathBuf, Arc<App>) {
    let dir = unique_dir(label);
    let config = Config::new(dir.clone(), "127.0.0.1:0".parse().expect("addr"), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");
    let app = Arc::new(app);
    app.install_self_handle(&app);
    (dir, app)
}

/// The empty app-aware registry for tests that only exercise SQL migrations.
fn no_app_migrations() -> AppMigrations {
    AppMigrations::new()
}

/// History rows written by this test suite (system rows are filtered out).
async fn test_history(db: &Database) -> Vec<String> {
    db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT file FROM _migrations WHERE file LIKE 'test\\_%' ESCAPE '\\' ORDER BY file",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect()
    })
    .await
    .expect("read _migrations")
}

async fn table_exists(db: &Database, table: &str) -> bool {
    let table = table.to_owned();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get::<_, i64>(0),
        )
    })
    .await
    .expect("read sqlite_master")
        > 0
}

fn create_alpha(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("CREATE TABLE mig_alpha (id INTEGER PRIMARY KEY)")
}

fn create_beta(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("CREATE TABLE mig_beta (id INTEGER PRIMARY KEY)")
}

fn create_gamma(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("CREATE TABLE mig_gamma (id INTEGER PRIMARY KEY)")
}

/// Creates its own table and then fails: the transaction must roll the DDL
/// back, not just skip the history insert.
fn create_gamma_then_fail(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("CREATE TABLE mig_gamma (id INTEGER PRIMARY KEY)")?;
    Err(rusqlite::Error::ExecuteReturnedResults)
}

fn drop_alpha(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("DROP TABLE IF EXISTS mig_alpha")
}

fn drop_beta(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("DROP TABLE IF EXISTS mig_beta")
}

fn drop_gamma(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("DROP TABLE IF EXISTS mig_gamma")
}

fn standard_runner() -> MigrationsRunner {
    let mut runner = MigrationsRunner::new();
    runner.register(Migration {
        file: "test_0001_alpha.rs",
        up: create_alpha,
        down: drop_alpha,
    });
    runner.register(Migration {
        file: "test_0002_beta.rs",
        up: create_beta,
        down: drop_beta,
    });
    runner
}

fn failing_runner() -> MigrationsRunner {
    let mut runner = standard_runner();
    runner.register(Migration {
        file: "test_0003_gamma.rs",
        up: create_gamma_then_fail,
        down: drop_gamma,
    });
    runner
}

#[tokio::test]
async fn pending_migrations_are_applied_once_and_the_second_call_is_a_noop() {
    let (dir, app) = test_app("apply-once").await;
    let runner = standard_runner();

    let applied = migrations_startup::apply_on_start(&app, &runner, &no_app_migrations())
        .await
        .expect("apply pending migrations");
    assert_eq!(
        applied,
        vec!["test_0001_alpha.rs", "test_0002_beta.rs"],
        "registration order is preserved"
    );
    assert_eq!(
        test_history(app.db()).await,
        vec!["test_0001_alpha.rs", "test_0002_beta.rs"]
    );
    assert!(table_exists(app.db(), "mig_alpha").await);
    assert!(table_exists(app.db(), "mig_beta").await);

    // A second startup (e.g. restarting `serve`) is a silent no-op.
    let applied = migrations_startup::apply_on_start(&app, &runner, &no_app_migrations())
        .await
        .expect("second apply");
    assert!(applied.is_empty());
    assert_eq!(
        test_history(app.db()).await,
        vec!["test_0001_alpha.rs", "test_0002_beta.rs"],
        "history must not gain duplicates"
    );

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn failing_migration_rolls_back_its_ddl_and_names_the_file() {
    let (dir, app) = test_app("failure").await;
    let runner = failing_runner();

    let error = migrations_startup::apply_on_start(&app, &runner, &no_app_migrations())
        .await
        .expect_err("the failing migration must fail startup");

    // The error is actionable: `serve` can print it and exit before binding.
    let message = format!("{error:#}");
    assert!(
        message.contains("test_0003_gamma.rs"),
        "error must name the failing migration: {message}"
    );

    // Earlier migrations committed independently and remain applied...
    assert_eq!(
        test_history(app.db()).await,
        vec!["test_0001_alpha.rs", "test_0002_beta.rs"],
        "already committed migrations stay applied"
    );
    assert!(table_exists(app.db(), "mig_alpha").await);
    assert!(table_exists(app.db(), "mig_beta").await);
    // ...while the failed migration left neither its table nor a history row.
    assert!(
        !table_exists(app.db(), "mig_gamma").await,
        "the failed migration's DDL must be rolled back"
    );
    assert!(
        !test_history(app.db())
            .await
            .contains(&"test_0003_gamma.rs".to_owned()),
        "a failed migration must not be recorded"
    );

    // A later startup retries only the migration that failed.
    let retried = migrations_startup::apply_on_start(&app, &failing_runner(), &no_app_migrations())
        .await
        .expect_err("still failing");
    assert!(format!("{retried:#}").contains("test_0003_gamma.rs"));

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn migrate_up_then_startup_is_a_noop() {
    let (dir, app) = test_app("migrate-up-then-serve").await;
    let runner = standard_runner();

    // The explicit command writes the same registry/history as startup.
    migrate::up(app.db(), &runner).await.expect("migrate up");
    assert_eq!(
        test_history(app.db()).await,
        vec!["test_0001_alpha.rs", "test_0002_beta.rs"]
    );

    let applied = migrations_startup::apply_on_start(&app, &runner, &no_app_migrations())
        .await
        .expect("startup after migrate up");
    assert!(
        applied.is_empty(),
        "serve must not replay migrations already applied by `migrate up`"
    );
    assert_eq!(test_history(app.db()).await.len(), 2);

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn js_migrations_are_rejected_before_any_database_change() {
    let base = unique_dir("js-rejection");
    let data_dir = base.join("pb_data");
    let migrations_dir = base.join("pb_migrations");
    std::fs::create_dir_all(&migrations_dir).expect("create migrations dir");
    std::fs::write(
        migrations_dir.join("1700000000_add_widgets.js"),
        "migrate(() => {});\n",
    )
    .expect("write js migration");

    // This is exactly the order `serve` uses: reject JS first, only then
    // bootstrap/migrate. The rejection means no data directory is opened, so
    // no schema change and no `_migrations` row can exist.
    let error = migrate::reject_user_js_migrations(&data_dir, Some(&migrations_dir))
        .expect_err("JS migrations must be rejected");
    let message = error.to_string();
    assert!(message.contains("1700000000_add_widgets.js"), "{message}");
    assert!(
        message.contains("no JavaScript migration loader"),
        "{message}"
    );
    assert!(
        !data_dir.join("data.db").exists(),
        "rejection must happen before the database is opened"
    );

    // A directory holding only `.rs` stubs is accepted (no false rejection).
    std::fs::remove_file(migrations_dir.join("1700000000_add_widgets.js")).unwrap();
    std::fs::write(
        migrations_dir.join("1700000000_add_widgets.rs"),
        "// stub\n",
    )
    .unwrap();
    migrate::reject_user_js_migrations(&data_dir, Some(&migrations_dir))
        .expect("Rust migration stubs are not JS migrations");

    let _ = std::fs::remove_dir_all(&base);
}

/// Set by [`slow_create_alpha`] so the test can start the second runner only
/// after the first one holds SQLite's write lock.
static SLOW_MIGRATION_STARTED: AtomicBool = AtomicBool::new(false);

fn slow_create_alpha(conn: &Connection) -> rusqlite::Result<()> {
    SLOW_MIGRATION_STARTED.store(true, Ordering::SeqCst);
    // Hold `BEGIN IMMEDIATE` long enough for the competing runner to attempt
    // its own transaction and block on the write lock.
    std::thread::sleep(Duration::from_millis(200));
    conn.execute_batch("CREATE TABLE mig_alpha (id INTEGER PRIMARY KEY)")
}

fn concurrent_runner() -> MigrationsRunner {
    let mut runner = MigrationsRunner::new();
    runner.register(Migration {
        file: "test_0001_alpha.rs",
        up: slow_create_alpha,
        down: drop_alpha,
    });
    runner.register(Migration {
        file: "test_0002_beta.rs",
        up: create_beta,
        down: drop_beta,
    });
    runner.register(Migration {
        file: "test_0003_gamma.rs",
        up: create_gamma,
        down: drop_gamma,
    });
    runner
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_concurrent_runners_apply_each_migration_once() {
    let dir = unique_dir("concurrent");
    let db_path = dir.join("data.db");
    // Two independent handles emulate two processes: separate writer
    // connections, separate transaction gates, same SQLite file.
    let db1 = Database::open(&db_path).await.expect("open db1");
    let db2 = Database::open(&db_path).await.expect("open db2");

    let runner = Arc::new(concurrent_runner());

    SLOW_MIGRATION_STARTED.store(false, Ordering::SeqCst);

    let first = {
        let runner = Arc::clone(&runner);
        let db = db1.clone();
        tokio::spawn(async move { runner.up(&db).await })
    };

    // Wait until the first runner is inside its (slow) first migration and
    // holds the write lock, then start the competitor.
    while !SLOW_MIGRATION_STARTED.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let second = {
        let runner = Arc::clone(&runner);
        let db = db2.clone();
        tokio::spawn(async move { runner.up(&db).await })
    };

    let (first, second) = tokio::join!(first, second);
    let first = first.expect("first task").expect("first runner");
    let second = second.expect("second task").expect("second runner");

    let mut applied: Vec<String> = first.into_iter().chain(second).collect();
    applied.sort();
    assert_eq!(
        applied,
        vec![
            "test_0001_alpha.rs",
            "test_0002_beta.rs",
            "test_0003_gamma.rs"
        ],
        "each migration must be applied exactly once across both runners"
    );

    assert_eq!(
        test_history(&db1).await,
        vec![
            "test_0001_alpha.rs",
            "test_0002_beta.rs",
            "test_0003_gamma.rs"
        ],
        "history must not contain duplicates"
    );

    let tables: i64 = db1
        .with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name IN ('mig_alpha', 'mig_beta', 'mig_gamma')",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("count tables");
    assert_eq!(tables, 3);
    assert_eq!(
        test_history(&db1).await.len(),
        3,
        "one history row per migration"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// App-aware migrations (PocketBase's `core.AppMigrations`)
// ---------------------------------------------------------------------------

fn create_app_marker(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        app.db()
            .with_write(|conn| {
                conn.execute_batch("CREATE TABLE IF NOT EXISTS mig_app_marker (id TEXT)")
            })
            .await?;
        Ok(())
    })
}

fn create_aux_marker(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        app.aux_db()
            .with_write(|conn| {
                conn.execute_batch("CREATE TABLE IF NOT EXISTS mig_aux_marker (id TEXT)")
            })
            .await?;
        Ok(())
    })
}

fn drop_app_marker(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        app.db()
            .with_write(|conn| conn.execute_batch("DROP TABLE IF EXISTS mig_app_marker"))
            .await?;
        Ok(())
    })
}

fn drop_aux_marker(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        app.aux_db()
            .with_write(|conn| conn.execute_batch("DROP TABLE IF EXISTS mig_aux_marker"))
            .await?;
        Ok(())
    })
}

fn app_aware_registry() -> AppMigrations {
    let mut registry = AppMigrations::new();
    registry.register(AppMigration {
        file: "test_0004_app_aware.rs",
        up: |app| {
            Box::pin(async move {
                create_app_marker(Arc::clone(&app)).await?;
                create_aux_marker(app).await
            })
        },
        down: |app| {
            Box::pin(async move {
                drop_app_marker(Arc::clone(&app)).await?;
                drop_aux_marker(app).await
            })
        },
    });
    registry
}

#[tokio::test]
async fn startup_applies_app_aware_migrations_after_the_sql_registry() {
    let (dir, app) = test_app("app-aware").await;
    let sql = standard_runner();
    let registry = app_aware_registry();

    let applied = migrations_startup::apply_on_start(&app, &sql, &registry)
        .await
        .expect("apply both registries");
    assert_eq!(
        applied,
        vec![
            "test_0001_alpha.rs".to_owned(),
            "test_0002_beta.rs".to_owned(),
            "test_0004_app_aware.rs".to_owned(),
        ],
        "SQL migrations run first, then the app-aware ones"
    );

    // The step really wrote to both databases and recorded one history row in
    // `data.db` (PocketBase keeps `_migrations` there even for a step wrapped
    // in an auxiliary transaction).
    assert!(table_exists(app.db(), "mig_app_marker").await);
    assert!(
        app.aux_table_exists("mig_aux_marker")
            .await
            .expect("aux table check"),
        "the app-aware step must be able to create auxiliary tables"
    );
    assert_eq!(
        test_history(app.db()).await,
        vec![
            "test_0001_alpha.rs".to_owned(),
            "test_0002_beta.rs".to_owned(),
            "test_0004_app_aware.rs".to_owned(),
        ]
    );

    // A second startup is a no-op: the app-aware step is skipped from history.
    let applied = migrations_startup::apply_on_start(&app, &sql, &app_aware_registry())
        .await
        .expect("second startup");
    assert!(applied.is_empty());

    // Reverting goes through the same app-aware transaction wrapper.
    let reverted = migrate::down_app(&app, &registry, 1)
        .await
        .expect("revert app-aware migration");
    assert_eq!(reverted, vec!["test_0004_app_aware.rs".to_owned()]);
    assert!(!table_exists(app.db(), "mig_app_marker").await);
    assert!(
        !app.aux_table_exists("mig_aux_marker")
            .await
            .expect("aux table check")
    );

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}
