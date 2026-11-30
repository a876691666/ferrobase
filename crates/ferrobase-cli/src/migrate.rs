//! PocketBase-compatible `migrate` command.
//!
//! Go PocketBase exposes `migrate up|down [number]|create name|collections|
//! history-sync`. Ferrobase keeps the meaningful subset for compile-time Rust
//! migrations and adds a read-only `history` listing (PocketBase has no
//! `history` action; `history-sync` only prunes orphaned entries, which cannot
//! happen when migration names are compiled in):
//!
//! - `up` applies every registered migration that is not in `_migrations`;
//! - `down [steps]` reverts the last `steps` **registered** migrations;
//! - `history` lists rows of `_migrations` (works on real PocketBase data
//!   directories too);
//! - `create <name>` writes a Rust migration stub into the directory given by
//!   the global `--migrationsDir` (default `<dataDir>/../pb_migrations`, like
//!   PocketBase). The stub is not applied until it is registered in
//!   [`crate::migrations::system_migrations`] and the binary is rebuilt, because
//!   Ferrobase has no JavaScript migration loader.
//!
//! PocketBase's `--migrationsDir` normally points at user JavaScript
//! migrations. Ferrobase cannot execute those, so every command that would
//! apply them (`serve`, `superuser`, `migrate up|down|history`) rejects the
//! flag and refuses to start when the default migrations directory contains
//! `.js`/`.ts` files. Only `migrate create` accepts the flag (it writes a Rust
//! stub). This is a deliberate, loud failure instead of a silent no-op.
//!
//! Unlike Go's interactive `down`/`create` prompts, the commands never prompt:
//! they are safe to use from scripts. `migrate` without an action behaves like
//! `up`, matching PocketBase.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use ferrobase_db::{Database, MigrationsRunner};

use crate::migrations::system_migrations;

/// Directory name for generated migration stubs (PocketBase's default).
pub const DEFAULT_MIGRATIONS_DIR: &str = "pb_migrations";

/// Resolves PocketBase's default user-migrations directory.
///
/// `plugins/migratecmd` and `plugins/jsvm` both default to
/// `filepath.Join(app.DataDir(), "../pb_migrations")`, i.e. a sibling of the
/// data directory (next to the executable when `--dir` is omitted).
#[must_use]
pub fn default_migrations_dir(data_dir: &Path) -> PathBuf {
    match data_dir.parent() {
        Some(parent) => parent.join(DEFAULT_MIGRATIONS_DIR),
        None => PathBuf::from(DEFAULT_MIGRATIONS_DIR),
    }
}

/// Rejects an explicitly provided `--migrationsDir`.
///
/// Go accepts this flag and loads JS/TS migrations from it. Ferrobase has no
/// JavaScript runtime, so accepting it silently would skip the user's schema
/// changes. `migrate create` is the only command that still uses the value.
pub fn reject_explicit_migrations_dir(migrations_dir: Option<&Path>) -> anyhow::Result<()> {
    let Some(dir) = migrations_dir.filter(|dir| !dir.as_os_str().is_empty()) else {
        return Ok(());
    };
    bail!(
        "--migrationsDir={} is not supported: Ferrobase has no JavaScript migration loader, \
         so user JS/TS migrations cannot be applied. Port them to compiled Rust migrations \
         (`ferrobase migrate create ...`) or run PocketBase for the migration step.",
        dir.display()
    );
}

/// Rejects unsupported user JavaScript migrations for a command that would
/// apply them.
///
/// This covers both an explicit `--migrationsDir` (Ferrobase cannot load it)
/// and `.js`/`.ts` files sitting in the default `<dataDir>/../pb_migrations`
/// directory.
pub fn reject_user_js_migrations(
    data_dir: &Path,
    migrations_dir: Option<&Path>,
) -> anyhow::Result<()> {
    reject_explicit_migrations_dir(migrations_dir)?;
    reject_js_migrations_in(&default_migrations_dir(data_dir))
}

/// Rejects JavaScript/TypeScript migration files in `dir`.
pub fn reject_js_migrations_in(dir: &Path) -> anyhow::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => bail!(
            "failed to read user migrations directory {}: {err}",
            dir.display()
        ),
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        // Go's jsvm skips directories and matches `^.*(\.js|\.ts)$`.
        if entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".js") || name.ends_with(".ts") {
            files.push(name);
        }
    }
    files.sort();

    if files.is_empty() {
        return Ok(());
    }
    bail!(
        "user JavaScript migrations found in {} ({}): Ferrobase has no JavaScript migration \
         loader and will not apply them. Refusing to continue rather than silently skipping \
         schema changes; port these migrations to compiled Rust migrations (`ferrobase migrate \
         create ...`) or run PocketBase for the migration step.",
        dir.display(),
        files.join(", ")
    );
}

/// Arguments of the `migrate` command.
#[derive(Debug, Args)]
pub struct MigrateArgs {
    /// Action to run; defaults to `up` when omitted (PocketBase behavior).
    #[command(subcommand)]
    pub action: Option<MigrateAction>,
}

/// `migrate` actions.
#[derive(Debug, Subcommand)]
pub enum MigrateAction {
    /// Applies all pending migrations.
    Up,
    /// Reverts the last [steps] applied migrations.
    Down(DownArgs),
    /// Lists the migrations recorded in `_migrations`.
    History,
    /// Creates a new Rust migration stub.
    Create(CreateArgs),
}

/// Arguments of `migrate down`.
#[derive(Debug, Args)]
pub struct DownArgs {
    /// Number of applied migrations to revert.
    #[arg(default_value_t = 1, value_name = "STEPS")]
    pub steps: usize,
}

/// Arguments of `migrate create`.
#[derive(Debug, Args)]
pub struct CreateArgs {
    /// Migration name used in the generated file name.
    pub name: String,
}

/// One row of `_migrations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedMigration {
    /// Migration file name recorded in `_migrations`.
    pub file: String,
    /// Application timestamp. PocketBase v0.42 stores Unix **microseconds**;
    /// older binaries used seconds, so both are accepted when formatting.
    pub applied: i64,
}

impl AppliedMigration {
    /// Human-readable UTC application time.
    #[must_use]
    pub fn applied_at(&self) -> String {
        format_applied(self.applied)
    }
}

/// Runs the `migrate` command.
pub async fn run(
    data_dir: PathBuf,
    migrations_dir: Option<PathBuf>,
    args: MigrateArgs,
) -> anyhow::Result<()> {
    let action = args.action.unwrap_or(MigrateAction::Up);

    let migrations_dir = migrations_dir.filter(|dir| !dir.as_os_str().is_empty());

    if let MigrateAction::Create(create) = action {
        // `migrate create` is the one Ferrobase-native use of the flag: it
        // writes a Rust stub. Keep PocketBase's default directory anchor.
        let dir = migrations_dir.unwrap_or_else(|| default_migrations_dir(&data_dir));
        let path = create_migration(&dir, &create.name)?;
        println!("Successfully created file \"{}\"", path.display());
        return Ok(());
    }

    // Every other action would apply (or revert) user JS migrations in Go.
    reject_user_js_migrations(&data_dir, migrations_dir.as_deref())?;

    // Open the database directly instead of bootstrapping a full `App`:
    // migrations are plain `fn(&Connection)` and `Database::open` already
    // ensures the bootstrap schema (including `_migrations`). System
    // collections are created too, so a fresh directory matches the state
    // `serve` would produce. Settings are intentionally skipped: the current
    // loader cannot decode the BLOB-encoded `_params.value` written by
    // PocketBase v0.42, and migrations do not need settings. Skipping it also
    // lets `history`/`down` inspect a real PocketBase data directory.
    let db = Database::open(data_dir.join("data.db")).await?;
    ferrobase_core::system::bootstrap(&db).await?;
    let runner = system_migrations();
    match action {
        MigrateAction::Up => up(&db, &runner).await,
        MigrateAction::Down(down) => self::down(&db, &runner, down.steps).await,
        MigrateAction::History => history(&db).await.map(|_| ()),
        MigrateAction::Create(_) => unreachable!("handled above"),
    }
}

/// Applies all pending registered migrations.
///
/// Prints PocketBase's wording for the empty case and one `Applied <file>` line
/// per migration otherwise. Idempotent: a second run has nothing to do.
pub async fn up(db: &Database, runner: &MigrationsRunner) -> anyhow::Result<()> {
    let applied = runner.up(db).await?;
    if applied.is_empty() {
        println!("No new migrations to apply.");
    } else {
        for file in applied {
            println!("Applied {file}");
        }
    }
    Ok(())
}

/// Reverts the last `steps` applied registered migrations.
///
/// Migrations present in `_migrations` but absent from the binary (for example
/// Go system migrations from a real PocketBase directory) cannot be reverted
/// and are reported instead of being faked.
pub async fn down(db: &Database, runner: &MigrationsRunner, steps: usize) -> anyhow::Result<()> {
    let applied = runner.applied(db).await?;
    let reverted = runner.down(db, steps).await?;

    if !reverted.is_empty() {
        for file in reverted {
            println!("Reverted {file}");
        }
        return Ok(());
    }

    if applied.is_empty() {
        println!("No migrations to revert.");
    } else {
        println!(
            "No registered migrations to revert ({} applied migration(s) have no Rust counterpart in this binary).",
            applied.len()
        );
    }
    Ok(())
}

/// Lists the applied migrations ordered by application time then file name.
pub async fn history(db: &Database) -> anyhow::Result<Vec<AppliedMigration>> {
    let rows: Vec<AppliedMigration> = db
        .with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT file, applied FROM _migrations ORDER BY applied, file")?;
            let rows = stmt.query_map([], |row| -> rusqlite::Result<AppliedMigration> {
                Ok(AppliedMigration {
                    file: row.get(0)?,
                    applied: row.get(1)?,
                })
            })?;
            rows.collect()
        })
        .await?;

    if rows.is_empty() {
        println!("No migrations have been applied.");
    } else {
        println!("Applied migrations ({}):", rows.len());
        for migration in &rows {
            println!("  {}  {}", migration.file, migration.applied_at());
        }
    }
    Ok(rows)
}

/// Writes a Rust migration stub and returns its path.
///
/// The generated file follows PocketBase naming (`<unix>_<name>.rs`), mirrors
/// the `up`/`down` shape of Go's template and documents how to register it.
/// Existing files are never overwritten.
pub fn create_migration(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let name = name.trim();
    if name.is_empty() {
        bail!("migration name must not be empty");
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        bail!("invalid migration name `{name}`: use only ASCII letters, digits, `_` and `-`");
    }

    fs::create_dir_all(dir)
        .with_context(|| format!("create migrations directory {}", dir.display()))?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_secs();
    let file = format!("{stamp}_{name}.rs");
    let path = dir.join(&file);

    let mut handle = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| format!("create migration file {}", path.display()))?;
    handle
        .write_all(migration_stub(&file).as_bytes())
        .with_context(|| format!("write migration file {}", path.display()))?;
    Ok(path)
}

/// Template for `migrate create`, modelled on PocketBase's `create` template.
fn migration_stub(file: &str) -> String {
    format!(
        r#"//! Ferrobase migration `{file}`.
//!
//! Generated by `ferrobase migrate create`. Ferrobase migrations are Rust
//! functions compiled into the binary (there is no JavaScript migration
//! loader), so this file is inert until it is registered in
//! `crates/ferrobase-cli/src/migrations.rs`:
//!
//! 1. Move this file under `crates/ferrobase-cli/src/` with a valid Rust
//!    module name (a name starting with a digit is not a valid `mod`), for
//!    example `add_widgets.rs`.
//! 2. Declare `mod add_widgets;` in `main.rs`.
//! 3. Register it, keeping this exact `file` value:
//!
//!    ```ignore
//!    runner.register(ferrobase_db::Migration {{
//!        file: "{file}",
//!        up: add_widgets::up,
//!        down: add_widgets::down,
//!    }});
//!    ```

use rusqlite::Connection;

/// Applies the migration.
pub fn up(conn: &Connection) -> rusqlite::Result<()> {{
    // add up queries...
    let _ = conn;
    Ok(())
}}

/// Reverts the migration.
pub fn down(conn: &Connection) -> rusqlite::Result<()> {{
    // add down queries...
    let _ = conn;
    Ok(())
}}
"#
    )
}

/// Formats a `_migrations.applied` value (seconds, milliseconds or
/// microseconds since the Unix epoch) as PocketBase's UTC timestamp.
fn format_applied(value: i64) -> String {
    let micros = if value >= 100_000_000_000_000 {
        value
    } else if value >= 100_000_000_000 {
        value.saturating_mul(1_000)
    } else {
        value.saturating_mul(1_000_000)
    };

    match DateTime::<Utc>::from_timestamp_micros(micros) {
        Some(time) => time.format("%Y-%m-%d %H:%M:%S%.3fZ").to_string(),
        None => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrobase_db::Migration;
    use rusqlite::Connection;

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-cli-migrate-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn demo_up(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch(
            "CREATE TABLE demo_migration (id TEXT PRIMARY KEY);
             INSERT INTO demo_migration (id) VALUES ('first');",
        )
    }

    fn demo_down(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch("DROP TABLE demo_migration")
    }

    fn demo_runner() -> MigrationsRunner {
        let mut runner = MigrationsRunner::new();
        runner.register(Migration {
            file: "1796034486_demo.go",
            up: demo_up,
            down: demo_down,
        });
        runner
    }

    #[tokio::test]
    async fn up_is_idempotent_and_down_reverts() {
        let dir = temp_dir("up-down");
        let db = Database::open(dir.join("data.db")).await.unwrap();
        let runner = demo_runner();

        assert_eq!(runner.pending(&db).await.unwrap(), ["1796034486_demo.go"]);

        up(&db, &runner).await.unwrap();
        assert!(runner.pending(&db).await.unwrap().is_empty());

        // The up function really ran once.
        let count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM demo_migration", [], |row| row.get(0))
            })
            .await
            .unwrap();
        assert_eq!(count, 1);

        // Second run is a no-op.
        up(&db, &runner).await.unwrap();
        let count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM demo_migration", [], |row| row.get(0))
            })
            .await
            .unwrap();
        assert_eq!(count, 1);

        assert_eq!(runner.applied(&db).await.unwrap(), ["1796034486_demo.go"]);

        down(&db, &runner, 1).await.unwrap();
        assert!(runner.applied(&db).await.unwrap().is_empty());
        let table_count: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master \
                     WHERE type = 'table' AND name = 'demo_migration'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .unwrap();
        assert_eq!(table_count, 0);

        // Nothing left to revert, including an over-large step count.
        down(&db, &runner, 1).await.unwrap();
        down(&db, &runner, 99).await.unwrap();

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn history_lists_applied_rows_with_timestamps() {
        let dir = temp_dir("history");
        let db = Database::open(dir.join("data.db")).await.unwrap();
        let runner = demo_runner();

        assert!(history(&db).await.unwrap().is_empty());

        up(&db, &runner).await.unwrap();
        let rows = history(&db).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file, "1796034486_demo.go");
        assert!(rows[0].applied_at().ends_with('Z'));

        // A real PocketBase v0.42 row (Unix microseconds) is formatted too.
        let pb = AppliedMigration {
            file: "1640988000_init.go".to_owned(),
            applied: 1_796_034_479_689_225,
        };
        let base = format_applied(1_796_034_479);
        assert_eq!(
            pb.applied_at(),
            format!("{}689Z", base.trim_end_matches("000Z"))
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn formats_epoch_and_units() {
        assert_eq!(format_applied(0), "1970-01-01 00:00:00.000Z");
        assert_eq!(format_applied(1_000), "1970-01-01 00:16:40.000Z");
        // Values below 1e11 are Unix seconds (1970-01-12 is 1,000,000 s).
        assert_eq!(format_applied(1_000_000), "1970-01-12 13:46:40.000Z");
        // 1e11 <= value < 1e14 is Unix milliseconds.
        assert_eq!(
            format_applied(1_000_000_000_000),
            "2001-09-09 01:46:40.000Z"
        );
        assert_eq!(
            format_applied(1_796_034_479_689_225),
            format!(
                "{}689Z",
                format_applied(1_796_034_479).trim_end_matches("000Z")
            )
        );
    }

    #[test]
    fn create_writes_a_rust_stub_once() {
        let dir = temp_dir("create");
        let path = create_migration(&dir.join("pb_migrations"), "hello_world").unwrap();

        assert!(path.exists());
        let file = path.file_name().unwrap().to_str().unwrap();
        assert!(file.ends_with("_hello_world.rs"), "unexpected file {file}");
        let stub = std::fs::read_to_string(&path).unwrap();
        assert!(stub.contains("pub fn up(conn: &Connection)"));
        assert!(stub.contains("pub fn down(conn: &Connection)"));
        assert!(stub.contains(file));

        // Same name within the same second must not overwrite the stub; a
        // later second legitimately creates a second timestamped file.
        if let Ok(second) = create_migration(&dir.join("pb_migrations"), "hello_world") {
            assert_ne!(second, path, "same-second create must not overwrite");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_rejects_unsafe_names() {
        let dir = temp_dir("create-invalid");
        assert!(create_migration(&dir, "").is_err());
        assert!(create_migration(&dir, "nested/evil").is_err());
        assert!(create_migration(&dir, "..").is_err());
        assert!(!dir.exists());
    }
}
