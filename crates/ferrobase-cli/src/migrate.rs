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
//! apply them (`serve`, `superuser`, `migrate up|down|history`) refuses to run
//! when the selected directory contains `.js`/`.ts` files (the explicit
//! `--migrationsDir` when given, otherwise the default
//! `<dataDir>/../pb_migrations`). Empty directories and non-JavaScript files
//! (including Ferrobase's `.rs` stubs) are accepted because PocketBase ignores
//! them too. This is a deliberate, loud failure instead of a silent no-op.
//!
//! `migrate down` mirrors PocketBase's interactive `(y/N)` prompt. When there
//! is no compiled Rust migration to revert it cannot fake Go's reversion of a
//! built-in migration: on confirmation it fails with an explicit explanation,
//! while an empty answer/EOF cancels with PocketBase's exact wording. The other
//! commands never prompt and are safe to use from scripts. `migrate` without
//! an action behaves like `up`, matching PocketBase.
//!
//! # App-aware migrations
//!
//! PocketBase applies `core.AppMigrations` (migrations whose body receives
//! `core.App`) **after** the SQL ones. Ferrobase does the same when the
//! registry returned by [`crate::migrations::app_migrations`] is non-empty:
//! `up`/`down` bootstrap a full [`ferrobase_core::App`] (so a step can use the
//! collection/record API and `auxiliary.db`) and keep the SQL-only path (bare
//! [`Database`], no settings decryption) when nothing app-aware is registered.
//!
//! # Automigrate
//!
//! [`Automigrate`] is Ferrobase's port of `plugins/migratecmd/automigrate.go`:
//! bound to the collection create/update/delete request hooks, it writes one
//! snapshot migration per change into `pb_migrations/` (in Ferrobase's compiled
//! Rust form, because there is no JavaScript loader) and records it in
//! `_migrations` so a replay does not run it twice.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use ferrobase_core::app::{AppMigrations, Collection};
use ferrobase_core::{App, BoxHookFuture, ChainEvent, CollectionRequestEvent};
use ferrobase_db::{Database, MigrationsRunner, POCKETBASE_SYSTEM_MIGRATIONS};

use crate::migrations::{app_migrations, system_migrations};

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

/// Rejects unsupported user JavaScript migrations for a command that would
/// apply them.
///
/// An explicit `--migrationsDir` replaces PocketBase's default
/// `<dataDir>/../pb_migrations` directory, exactly like Go. Either way only
/// `.js`/`.ts` files are a problem: empty directories and other files (such as
/// Ferrobase's `.rs` stubs) are accepted because PocketBase ignores them.
pub fn reject_user_js_migrations(
    data_dir: &Path,
    migrations_dir: Option<&Path>,
) -> anyhow::Result<()> {
    match migrations_dir.filter(|dir| !dir.as_os_str().is_empty()) {
        Some(dir) => reject_js_migrations_in_dir(dir, Some(dir)),
        None => reject_js_migrations_in_dir(&default_migrations_dir(data_dir), None),
    }
}

/// Rejects JavaScript/TypeScript migration files in `dir`.
///
/// `explicit` carries the `--migrationsDir` value when the directory came from
/// the flag, so the error can name the flag like PocketBase's own diagnostics.
fn reject_js_migrations_in_dir(dir: &Path, explicit: Option<&Path>) -> anyhow::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // Go's jsvm accepts a missing migrations directory (nothing to load).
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

    let files = files.join(", ");
    match explicit {
        Some(dir) => bail!(
            "--migrationsDir={} contains user JavaScript migrations ({files}): Ferrobase has no \
             JavaScript migration loader and will not apply them. Refusing to continue rather \
             than silently skipping schema changes; port these migrations to compiled Rust \
             migrations (`ferrobase migrate create ...`) or run PocketBase for the migration step.",
            dir.display()
        ),
        None => bail!(
            "user JavaScript migrations found in {} ({files}): Ferrobase has no JavaScript \
             migration loader and will not apply them. Refusing to continue rather than silently \
             skipping schema changes; port these migrations to compiled Rust migrations \
             (`ferrobase migrate create ...`) or run PocketBase for the migration step.",
            dir.display()
        ),
    }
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
    /// Captures PocketBase migration actions Ferrobase does not implement
    /// (`collections`, `history-sync`, or anything else) so they fail with
    /// Go's "unsupported command" wording and exit code instead of clap's.
    #[command(external_subcommand)]
    External(Vec<String>),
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
    let action = match args.action.unwrap_or(MigrateAction::Up) {
        MigrateAction::External(args) => {
            // PocketBase's runner prints `unsupported command: "<cmd>"` to
            // stderr and exits 1 for unknown actions.
            let name = args.first().map(String::as_str).unwrap_or_default();
            eprintln!("unsupported command: {name:?}");
            std::process::exit(1);
        }
        action => action,
    };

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

    let sql_runner = system_migrations();
    let app_registry = app_migrations();

    // SQL-only deployments keep the lightweight path: open the database
    // directly instead of bootstrapping a full `App`, because migrations are
    // plain `fn(&Connection)` and `Database::open` already ensures the
    // bootstrap schema (including `_migrations`). System collections are
    // created too, so a fresh directory matches the state `serve` would
    // produce. Settings are intentionally skipped: the current loader cannot
    // decode the BLOB-encoded `_params.value` written by PocketBase v0.42, and
    // migrations do not need settings. Skipping it also lets `history`/`down`
    // inspect a real PocketBase data directory.
    if app_registry.is_empty() {
        let db = Database::open(data_dir.join("data.db")).await?;
        ferrobase_core::system::bootstrap(&db).await?;
        return match action {
            MigrateAction::Up => up(&db, &sql_runner).await,
            MigrateAction::Down(down) => down_action(&db, &sql_runner, down.steps).await,
            MigrateAction::History => history(&db).await.map(|_| ()),
            MigrateAction::Create(_) => unreachable!("handled above"),
            MigrateAction::External(_) => unreachable!("handled above"),
        };
    }

    // An app-aware migration receives the transaction-bound `App`, so the
    // command needs a bootstrapped app (settings included). PocketBase's
    // `migrate` command always runs inside a full app for the same reason.
    let app = bootstrap_migration_app(&data_dir).await?;
    match action {
        MigrateAction::Up => {
            // PocketBase registers its SQL system migrations and the
            // app-aware ones in one list; Ferrobase keeps two registries and
            // applies SQL first, then the app-aware steps.
            up(app.db(), &sql_runner).await?;
            up_app(&app, &app_registry).await
        }
        MigrateAction::Down(down) => {
            // App-aware migrations were applied last, so they are reverted
            // first; the remaining steps fall through to the SQL registry.
            let reverted = down_app(&app, &app_registry, down.steps).await?;
            let remaining = down.steps.saturating_sub(reverted.len());
            if remaining == 0 {
                Ok(())
            } else {
                down_action(app.db(), &sql_runner, remaining).await
            }
        }
        MigrateAction::History => history(app.db()).await.map(|_| ()),
        MigrateAction::Create(_) => unreachable!("handled above"),
        MigrateAction::External(_) => unreachable!("handled above"),
    }
}

/// Bootstraps the app `migrate up|down` needs to run app-aware migrations.
///
/// The app is created with a throwaway listener address because migrations
/// never bind a socket, and the returned handle carries the self handle so a
/// migration that fires an event sees the same app.
async fn bootstrap_migration_app(data_dir: &Path) -> anyhow::Result<Arc<App>> {
    let addr = "127.0.0.1:0".parse().expect("valid loopback address");
    let config = ferrobase_core::Config::new(data_dir, addr, false);
    let mut app = App::new(config);
    app.bootstrap()
        .await
        .context("bootstrap the app for app-aware migrations")?;
    let app = Arc::new(app);
    app.install_self_handle(&app);
    Ok(app)
}

/// Runs `migrate down` with PocketBase's interactive confirmation semantics.
///
/// Ferrobase has no compiled `down` for PocketBase's built-in system
/// migrations. When the binary has nothing it can revert, mirror Go: show the
/// migrations that *would* be reverted and ask for confirmation. EOF (or any
/// non-answer, e.g. a script/CI invocation) cancels with PocketBase's exact
/// wording and exit code 0. Confirming cannot be faked, so it fails with an
/// explicit explanation instead of claiming a reversion that did not happen.
async fn down_action(db: &Database, runner: &MigrationsRunner, steps: usize) -> anyhow::Result<()> {
    // `MigrationsRunner::applied` lists every `_migrations` row; only files
    // registered in this binary can actually be reverted by Ferrobase.
    let registered: std::collections::HashSet<&str> = runner
        .migrations()
        .iter()
        .map(|migration| migration.file)
        .collect();
    let has_registered_applied = runner
        .applied(db)
        .await?
        .iter()
        .any(|file| registered.contains(file.as_str()));
    if has_registered_applied {
        return down(db, runner, steps).await;
    }

    let names = last_applied_system_migrations(db, steps).await?;
    let message = format!(
        "\n{}\nDo you really want to revert the last {steps} applied migration(s)?",
        names.join("\n")
    );
    if !prompt_yes_no(&message)? {
        println!("The command has been cancelled");
        return Ok(());
    }

    bail!(
        "cannot revert {}: Ferrobase has no compiled down migration for PocketBase's built-in \
         system migrations and no JavaScript migration loader. Run PocketBase for this step.",
        if names.is_empty() {
            "the requested migration(s)".to_owned()
        } else {
            names.join(", ")
        }
    )
}

/// Returns up to `limit` applied PocketBase system migration names, newest
/// first, exactly like Go's `lastAppliedMigrations` (which orders by `applied`
/// then file descending and only considers names known to the binary).
async fn last_applied_system_migrations(
    db: &Database,
    limit: usize,
) -> anyhow::Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let rows: Vec<(String, i64)> = db
        .with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT file, applied FROM _migrations ORDER BY applied DESC, file DESC",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect()
        })
        .await?;

    Ok(rows
        .into_iter()
        .map(|(file, _)| file)
        .filter(|file| POCKETBASE_SYSTEM_MIGRATIONS.contains(&file.as_str()))
        .take(limit)
        .collect())
}

/// PocketBase's `osutils.YesNoPrompt` (without colour): `(y/N)` on stderr, an
/// empty answer uses the `false` fallback, and EOF behaves like an empty
/// answer. Unknown answers are re-prompted.
fn prompt_yes_no(message: &str) -> anyhow::Result<bool> {
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        eprint!("{message} (y/N) ");
        std::io::stderr()
            .flush()
            .context("flush confirmation prompt")?;

        line.clear();
        if stdin
            .read_line(&mut line)
            .context("read confirmation answer")?
            == 0
        {
            return Ok(false);
        }

        match line.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(false),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => {}
        }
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

/// Applies all pending app-aware migrations (PocketBase's `AppMigrations.Up`).
///
/// Prints one `Applied <file>` line per migration; the empty case is already
/// reported by [`up`], which runs the SQL registry first.
pub async fn up_app(app: &Arc<App>, registry: &AppMigrations) -> anyhow::Result<()> {
    let applied = registry
        .up(app)
        .await
        .context("apply app-aware migrations")?;
    for file in applied {
        println!("Applied {file}");
    }
    Ok(())
}

/// Reverts the last `steps` applied app-aware migrations and returns them.
pub async fn down_app(
    app: &Arc<App>,
    registry: &AppMigrations,
    steps: usize,
) -> anyhow::Result<Vec<String>> {
    let reverted = registry
        .down(app, steps)
        .await
        .context("revert app-aware migrations")?;
    for file in &reverted {
        println!("Reverted {file}");
    }
    Ok(reverted)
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

// ---------------------------------------------------------------------------
// Automigrate (PocketBase's `plugins/migratecmd/automigrate.go`)
// ---------------------------------------------------------------------------

/// The collection lifecycle action an automigration snapshot covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomigrateAction {
    /// The collection was created.
    Create,
    /// The collection was updated.
    Update,
    /// The collection was deleted.
    Delete,
}

impl AutomigrateAction {
    /// PocketBase's file-name action prefix (`automigrate.go:60-68`).
    #[must_use]
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Create => "created",
            Self::Update => "updated",
            Self::Delete => "deleted",
        }
    }
}

/// Generates one snapshot migration file per collection change.
///
/// Port of `plugins/migratecmd/automigrate.go`: bound to
/// `OnCollectionCreate/Update/DeleteRequest` when PocketBase's
/// `Config{Automigrate: true}` is set, it captures the collection **after** the
/// change and writes `<unix>_<created|updated|deleted>_<name>.<lang>` plus the
/// matching `_migrations` history row, so the change is a replayable migration
/// instead of a schema edit that only lives in `data.db`.
///
/// Ferrobase has no JavaScript migration loader, so the snapshot is written in
/// Ferrobase's compiled Rust form (the shape `migrate create` emits): the
/// `_collections` JSON is embedded as a constant and the generated stub
/// documents the `AppMigrations` registration whose body calls
/// [`apply_automigration`]. `dry_run` performs the full computation and logs the
/// would-be file, but writes neither the file nor the history row.
#[derive(Debug, Clone)]
pub struct Automigrate {
    dir: PathBuf,
    dry_run: bool,
}

impl Automigrate {
    /// Creates the configuration for migrations under `dir` (PocketBase's
    /// `--migrationsDir`, default `<dataDir>/../pb_migrations`).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            dry_run: false,
        }
    }

    /// Generates and logs the migration but persists nothing.
    #[must_use]
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// The directory generated migrations are written to.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether files and history rows are skipped.
    #[must_use]
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// Binds PocketBase's three collection change hooks.
    ///
    /// The hooks run *after* the default handler (`event.next()`), so the
    /// snapshot is taken from the committed collection, exactly like Go's
    /// post-`e.Next()` `FindCollectionByNameOrId`.
    pub fn install(self, app: &mut App) {
        let config = Arc::new(self);
        for action in [
            AutomigrateAction::Create,
            AutomigrateAction::Update,
            AutomigrateAction::Delete,
        ] {
            let handler = automigrate_handler(Arc::clone(&config), action);
            let hooks = app.hooks_mut();
            match action {
                AutomigrateAction::Create => {
                    hooks.on_collection_create_request.bind(handler);
                }
                AutomigrateAction::Update => {
                    hooks.on_collection_update_request.bind(handler);
                }
                AutomigrateAction::Delete => {
                    hooks.on_collection_delete_request.bind(handler);
                }
            }
        }
    }

    /// Builds and (unless [`Automigrate::is_dry_run`]) persists the snapshot of
    /// one collection change.
    ///
    /// `old` is the collection before the change and `new` the committed one,
    /// mirroring the two `FindCollectionByNameOrId` calls in
    /// `automigrateOnCollectionChange`. An update that changed nothing produces
    /// no file (Go's `ErrEmptyTemplate`). A delete has no `new` value: the
    /// snapshot records the state that was removed.
    ///
    /// Returns the written path, or `None` when there was nothing to record.
    pub async fn record(
        &self,
        app: &App,
        action: AutomigrateAction,
        old: Option<&Collection>,
        new: Option<&Collection>,
    ) -> anyhow::Result<Option<PathBuf>> {
        if action == AutomigrateAction::Update && old == new {
            return Ok(None);
        }
        let collection = match (action, new, old) {
            (AutomigrateAction::Delete, _, Some(old)) => old,
            (_, Some(new), _) => new,
            (_, None, Some(old)) => old,
            (_, None, None) => return Ok(None),
        };

        let file = format!(
            "{}_{}_{}.rs",
            unix_seconds()?,
            action.prefix(),
            normalize_collection_name(&collection.name)
        );
        // `collection` is the state the change produced (for a delete, the
        // state it removed); `old` is what it replaced.
        let previous = old.filter(|old| !std::ptr::eq(*old, collection));
        let content = automigration_stub(&file, action, collection, previous)?;

        if self.dry_run {
            println!(
                "Automigrate dry run: would write {} ({} bytes)",
                self.dir.join(&file).display(),
                content.len()
            );
            return Ok(None);
        }

        fs::create_dir_all(&self.dir)
            .with_context(|| format!("create migrations directory {}", self.dir.display()))?;
        let path = self.dir.join(&file);
        fs::write(&path, content)
            .with_context(|| format!("write automigration {}", path.display()))?;

        // PocketBase records the snapshot inside the same transaction as the
        // collection change, so a later `migrate up` does not replay it.
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO _migrations (file, applied) VALUES (?1, ?2)",
                    rusqlite::params![file, unix_micros()],
                )
            })
            .await
            .with_context(|| format!("record automigration {file} in _migrations"))?;

        Ok(Some(path))
    }
}

/// Builds the hook body that turns one collection request into a snapshot.
fn automigrate_handler(
    config: Arc<Automigrate>,
    action: AutomigrateAction,
) -> impl Fn(&mut CollectionRequestEvent) -> BoxHookFuture<'_> + Send + Sync + 'static {
    move |event| {
        let config = Arc::clone(&config);
        Box::pin(async move {
            // PocketBase reads the old value before `e.Next()` (the create
            // hook has no old value) and the committed one afterwards.
            let old = event.collection.clone();
            let key = old
                .as_ref()
                .map(|collection| collection.id.clone())
                .filter(|id| !id.is_empty())
                .or_else(|| old.as_ref().map(|collection| collection.name.clone()));

            event.next().await?;

            let Some(app) = event
                .app
                .as_ref()
                .and_then(ferrobase_core::AppHandle::upgrade)
            else {
                return Ok(());
            };
            let new = match action {
                AutomigrateAction::Delete => None,
                _ => key
                    .as_deref()
                    .and_then(|key| app.collection(key))
                    .map(|collection| (*collection).clone()),
            };

            config
                .record(&app, action, old.as_ref(), new.as_ref())
                .await
                .map_err(|error| ferrobase_core::Error::Hook(error.to_string()))?;
            Ok(())
        })
    }
}

/// Replays one generated automigration snapshot.
///
/// The generated stub calls this from its `up`/`down` body:
///
/// ```ignore
/// fn up(app: Arc<App>) -> AppMigrationFuture {
///     Box::pin(async move {
///         crate::migrate::apply_automigration(&app, SNAPSHOT, ACTION).await.map(|_| ())
///     })
/// }
/// ```
///
/// A create/update snapshot is decoded into a [`Collection`] and saved through
/// the collection pipeline (PocketBase's generated JS `app.save(collection)`);
/// a delete snapshot removes the collection when it exists. Returns the
/// collection that was written, or `None` for a delete/no-op replay.
//
// The only callers are registered automigration stubs, so a checkout that has
// not registered a generated snapshot yet has no caller in the binary.
#[allow(dead_code)]
pub async fn apply_automigration(
    app: &Arc<App>,
    snapshot: &str,
    action: AutomigrateAction,
) -> anyhow::Result<Option<Collection>> {
    let value: serde_json::Value =
        serde_json::from_str(snapshot).context("decode the automigration snapshot")?;
    let mut collection: Collection =
        serde_json::from_value(value).context("decode the snapshot into a collection")?;

    if action == AutomigrateAction::Delete {
        let existing = app
            .collection(&collection.id)
            .map(|stored| (*stored).clone())
            .or_else(|| {
                app.collection(&collection.name)
                    .map(|stored| (*stored).clone())
            });
        if let Some(existing) = existing {
            app.delete_collection(&existing)
                .await
                .context("delete the collection recorded by the snapshot")?;
        }
        return Ok(None);
    }

    let old = app
        .collection(&collection.id)
        .map(|stored| (*stored).clone());
    app.save_collection(&mut collection, old.as_ref())
        .await
        .context("save the collection recorded by the snapshot")?;
    Ok(Some(collection))
}

/// PocketBase's `normalizeCollectionName`: guards against a collection named
/// `...test` producing a `_test.rs` file that cargo would treat as a test
/// target.
fn normalize_collection_name(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with("test") {
        format!("{name}_")
    } else {
        name.to_owned()
    }
}

/// Renders the Rust migration stub for one snapshot.
///
/// The file is a *replayable* migration, not just a comment dump: `SNAPSHOT`
/// is the state the change produced, `PREVIOUS` the state it replaced (empty
/// for a create), and the documented `up`/`down` bodies replay the action and
/// its inverse through [`apply_automigration`].
fn automigration_stub(
    file: &str,
    action: AutomigrateAction,
    snapshot: &Collection,
    previous: Option<&Collection>,
) -> anyhow::Result<String> {
    let snapshot_json = serde_json::to_string_pretty(&snapshot.to_db_value())
        .context("encode the collection snapshot")?;
    let previous_json = match previous {
        Some(collection) => serde_json::to_string_pretty(&collection.to_db_value())
            .context("encode the previous collection")?,
        None => String::new(),
    };
    let (verb, variant, down_body) = match action {
        AutomigrateAction::Create => (
            "created",
            "Create",
            "crate::migrate::apply_automigration(&app, SNAPSHOT, AutomigrateAction::Delete)",
        ),
        AutomigrateAction::Update => (
            "updated",
            "Update",
            "crate::migrate::apply_automigration(&app, PREVIOUS, AutomigrateAction::Update)",
        ),
        AutomigrateAction::Delete => (
            "deleted",
            "Delete",
            "crate::migrate::apply_automigration(&app, SNAPSHOT, AutomigrateAction::Create)",
        ),
    };
    let name = &snapshot.name;
    // `r##` because the generated file embeds its JSON in `r#"..."#`.
    Ok(format!(
        r##"//! Ferrobase automigration `{file}`.
//!
//! Generated by `ferrobase serve --automigrate` when collection `{name}` was
//! {verb} through the API. Ferrobase has no JavaScript migration loader, so the
//! snapshot is Rust instead of PocketBase's `pb_migrations/*.js`: the
//! `_collections` row is embedded below and replayed through the collection API.
//!
//! To apply it: move this file under `crates/ferrobase-cli/src/`, declare its
//! module, and register it (keeping this exact `file` value) in
//! `crate::migrations::app_migrations`:
//!
//! ```ignore
//! registry.register(ferrobase_core::app::AppMigration {{
//!     file: "{file}",
//!     up: |app| {{
//!         Box::pin(async move {{
//!             apply_automigration(&app, SNAPSHOT, ACTION).await?;
//!             Ok(())
//!         }})
//!     }},
//!     down: |app| {{
//!         Box::pin(async move {{
//!             {down_body}.await?;
//!             Ok(())
//!         }})
//!     }},
//! }});
//! ```

use crate::migrate::{{AutomigrateAction, apply_automigration}};

/// Collection name the snapshot describes.
pub const COLLECTION: &str = "{name}";

/// The change this snapshot replays.
pub const ACTION: AutomigrateAction = AutomigrateAction::{variant};

/// The `_collections` row captured after the change.
pub const SNAPSHOT: &str = r#"{snapshot_json}"#;

/// The `_collections` row the change replaced (empty for a create).
pub const PREVIOUS: &str = r#"{previous_json}"#;
"##
    ))
}

/// Unix timestamp in seconds, the unit PocketBase uses in migration file names.
fn unix_seconds() -> anyhow::Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_secs())
}

/// Unix timestamp in microseconds, the unit `_migrations.applied` stores.
fn unix_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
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
    fn empty_and_non_js_migration_dirs_are_accepted() {
        let base = temp_dir("mig-dirs");
        let data = base.join("pb_data");
        let empty = base.join("empty");
        let rust_only = base.join("rust-only");
        let missing = base.join("missing");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&rust_only).unwrap();
        std::fs::write(rust_only.join("1_add_widgets.rs"), "// stub\n").unwrap();

        // PocketBase accepts every one of these; only `.js`/`.ts` matter.
        reject_user_js_migrations(&data, Some(&empty)).unwrap();
        reject_user_js_migrations(&data, Some(&rust_only)).unwrap();
        reject_user_js_migrations(&data, Some(&missing)).unwrap();
        // The default `<dataDir>/../pb_migrations` is absent as well.
        reject_user_js_migrations(&data, None).unwrap();

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn explicit_js_migration_dir_names_the_flag_and_files() {
        let base = temp_dir("mig-js");
        let data = base.join("pb_data");
        let js = base.join("js");
        std::fs::create_dir_all(&js).unwrap();
        std::fs::write(js.join("2_b.js"), "// js\n").unwrap();
        std::fs::write(js.join("1_a.ts"), "// ts\n").unwrap();
        std::fs::write(js.join("keep.rs"), "// stub\n").unwrap();
        std::fs::create_dir_all(js.join("nested")).unwrap();
        std::fs::write(js.join("nested/ignored.js"), "// nested\n").unwrap();

        let err = reject_user_js_migrations(&data, Some(&js)).unwrap_err();
        let message = err.to_string();
        assert!(message.contains(&format!("--migrationsDir={}", js.display())));
        assert!(message.contains("no JavaScript migration loader"));
        assert!(message.contains("1_a.ts, 2_b.js"), "{message}");
        assert!(!message.contains("ignored.js"), "nested files are ignored");
        assert!(!message.contains("keep.rs"), "{message}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn last_applied_system_migrations_are_newest_first_and_limited() {
        let dir = temp_dir("last-applied");
        let db = Database::open(dir.join("data.db")).await.unwrap();
        ferrobase_core::system::bootstrap(&db).await.unwrap();

        let all = last_applied_system_migrations(&db, 99).await.unwrap();
        assert_eq!(all.len(), POCKETBASE_SYSTEM_MIGRATIONS.len());
        assert_eq!(all.first().unwrap(), "1778828400_normalize_indexes.go");

        let two = last_applied_system_migrations(&db, 2).await.unwrap();
        assert_eq!(
            two,
            vec![
                "1778828400_normalize_indexes.go".to_owned(),
                "1763020353_update_default_auth_alert_templates.go".to_owned(),
            ]
        );

        assert!(
            last_applied_system_migrations(&db, 0)
                .await
                .unwrap()
                .is_empty()
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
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

    // ---------------------------------------------------------------
    // Automigrate (PocketBase's `plugins/migratecmd/automigrate.go`)
    // ---------------------------------------------------------------

    /// Extracts the embedded `_collections` JSON from a generated stub, so the
    /// test replays exactly what a user would register.
    fn snapshot_from_stub(stub: &str) -> &str {
        const MARKER: &str = "pub const SNAPSHOT: &str = r#\"";
        let start = stub.find(MARKER).expect("snapshot constant") + MARKER.len();
        let end = stub[start..].find("\"#;").expect("snapshot terminator") + start;
        &stub[start..end]
    }

    #[tokio::test]
    async fn automigrate_writes_a_replayable_snapshot_and_honours_dry_run() {
        let dir = temp_dir("automigrate");
        let migrations_dir = dir.join("pb_migrations");
        let config =
            ferrobase_core::Config::new(dir.clone(), "127.0.0.1:0".parse().expect("addr"), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        let app = Arc::new(app);
        app.install_self_handle(&app);

        let mut collection = Collection::new_base("posts");
        app.save_collection(&mut collection, None)
            .await
            .expect("create posts");

        // A create writes `<unix>_created_posts.rs`, embeds the snapshot and
        // records the history row so a replay does not apply it twice.
        let automigrate = Automigrate::new(&migrations_dir);
        let path = automigrate
            .record(&app, AutomigrateAction::Create, None, Some(&collection))
            .await
            .expect("record create")
            .expect("a create always produces a snapshot");
        let file = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("file name")
            .to_owned();
        assert!(file.ends_with("_created_posts.rs"), "{file}");
        assert!(path.starts_with(&migrations_dir));

        let stub = std::fs::read_to_string(&path).expect("read snapshot");
        assert!(stub.contains("pub const COLLECTION: &str = \"posts\""));
        assert!(stub.contains("AutomigrateAction::Create"));
        assert!(stub.contains("apply_automigration"));
        assert!(
            stub.contains("\"name\": \"posts\""),
            "the snapshot must carry the collection JSON"
        );

        let recorded: Vec<String> = app
            .db()
            .with_conn(|conn| {
                let mut stmt = conn.prepare("SELECT file FROM _migrations WHERE file = ?1")?;
                let rows = stmt.query_map([&file], |row| row.get(0))?;
                rows.collect()
            })
            .await
            .expect("read history");
        assert_eq!(recorded, vec![file.clone()]);

        // An update that changed nothing produces no file (Go's
        // `ErrEmptyTemplate`).
        assert!(
            automigrate
                .record(
                    &app,
                    AutomigrateAction::Update,
                    Some(&collection),
                    Some(&collection)
                )
                .await
                .expect("record no-op update")
                .is_none()
        );

        // `--automigrateDryRun` logs the would-be file but writes nothing.
        let dry_run = Automigrate::new(&migrations_dir).with_dry_run(true);
        assert!(dry_run.is_dry_run());
        let mut pages = Collection::new_base("pages");
        app.save_collection(&mut pages, None)
            .await
            .expect("create pages");
        assert!(
            dry_run
                .record(&app, AutomigrateAction::Create, None, Some(&pages))
                .await
                .expect("dry run")
                .is_none()
        );
        let generated: Vec<_> = std::fs::read_dir(&migrations_dir)
            .expect("read migrations dir")
            .collect();
        assert_eq!(generated.len(), 1, "dry run must not write a second file");

        // A delete records the state that was removed.
        app.delete_collection(&collection)
            .await
            .expect("delete posts");
        assert!(app.collection("posts").is_none());
        let deleted = automigrate
            .record(&app, AutomigrateAction::Delete, Some(&collection), None)
            .await
            .expect("record delete")
            .expect("a delete always produces a snapshot");
        assert!(
            deleted
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("_deleted_posts.rs")),
            "{deleted:?}"
        );

        // Replaying the create snapshot from the generated file recreates the
        // collection, exactly like a registered migration would.
        let replayed =
            apply_automigration(&app, snapshot_from_stub(&stub), AutomigrateAction::Create)
                .await
                .expect("replay create snapshot")
                .expect("the create snapshot returns the collection");
        assert_eq!(replayed.name, "posts");
        assert_eq!(replayed.id, collection.id);
        assert!(app.collection("posts").is_some());

        // Replaying the delete snapshot removes it again.
        let deleted_stub = std::fs::read_to_string(&deleted).expect("read delete snapshot");
        let replayed = apply_automigration(
            &app,
            snapshot_from_stub(&deleted_stub),
            AutomigrateAction::Delete,
        )
        .await
        .expect("replay delete snapshot");
        assert!(replayed.is_none());
        assert!(app.collection("posts").is_none());

        // `normalize_collection_name` keeps a `...test` name from producing a
        // cargo test target (`_test.rs`).
        assert_eq!(normalize_collection_name("posts"), "posts");
        assert_eq!(normalize_collection_name("contest"), "contest_");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
