//! Compile-time registry of Ferrobase migrations.
//!
//! Ferrobase keeps PocketBase's `_migrations` history semantics, but its
//! migrations are Rust functions compiled into the binary instead of
//! JavaScript files loaded from `pb_migrations/`. This module is the single
//! place where those functions are registered; `ferrobase migrate up|down`
//! operates on exactly this list.
//!
//! v0.42.3 ships eight Go system migrations (`1640988000_init.go`, the four
//! `171723355x_v0.23_migrate*.go` rewrites, ...). They have no Rust counterpart
//! because `ferrobase_db::Database::open` creates the bootstrap schema
//! (`_params`, `_collections`, `_migrations`) idempotently and
//! `ferrobase_core::system::bootstrap` creates the system collections, so a
//! fresh Ferrobase data directory already matches the schema those migrations
//! produce. To keep that directory openable by Go, bootstrap records the same
//! eight file names as applied history (see
//! `ferrobase_db::POCKETBASE_SYSTEM_MIGRATIONS`) instead of registering no-op
//! Rust migrations here — the registry stays reserved for Ferrobase-native
//! schema evolution (`.rs` files), which remains opt-in.
//!
//! Registering a migration here marks it pending; it is only recorded in
//! `_migrations` after [`MigrationsRunner::up`] actually runs it. Bootstrap
//! never inspects `pb_migrations/`, so a user migration file on disk is never
//! marked applied.
//!
//! [`MigrationsRunner::up`]: ferrobase_db::MigrationsRunner::up

use ferrobase_core::app::AppMigrations;
use ferrobase_db::MigrationsRunner;

/// Returns Ferrobase's registered migrations, in apply order.
#[must_use]
pub fn system_migrations() -> MigrationsRunner {
    #[allow(unused_mut)] // becomes `mut` as soon as a migration is registered below
    let mut runner = MigrationsRunner::new();

    // Register compile-time migrations here, for example:
    //
    // runner.register(ferrobase_db::Migration {
    //     file: "1796034486_add_widgets.go",
    //     up: |conn| {
    //         conn.execute_batch("CREATE TABLE widgets (id TEXT PRIMARY KEY)")?;
    //         Ok(())
    //     },
    //     down: |conn| {
    //         conn.execute_batch("DROP TABLE widgets")?;
    //         Ok(())
    //     },
    // });
    //
    // `file` is recorded verbatim in `_migrations` and is the identity used
    // for skipping. When reproducing a PocketBase system migration, reuse its
    // exact `.go` name so an existing PocketBase history is not replayed;
    // Ferrobase-native migrations use the `.rs` name produced by
    // `ferrobase migrate create`.

    runner
}

/// Returns Ferrobase's **app-aware** migrations, in apply order.
///
/// PocketBase's `core.AppMigrations`: unlike [`system_migrations`], whose `up`
/// and `down` only receive a `rusqlite::Connection`, these steps run inside a
/// data transaction wrapped by an auxiliary one and receive the
/// transaction-bound [`ferrobase_core::App`]. That is what lets a migration use
/// the collection/record API and the auxiliary database, mirroring
/// `m.register(func(app core.App) error, ...)`.
///
/// Register migrations here, for example:
///
/// ```ignore
/// registry.register(ferrobase_core::app::AppMigration {
///     file: "1796034486_add_widgets.go",
///     up: add_widgets::up,     // fn(Arc<App>) -> AppMigrationFuture
///     down: add_widgets::down,
/// });
/// ```
///
/// The two registries share the `_migrations` table, so a file name must be
/// unique across both.
#[must_use]
pub fn app_migrations() -> AppMigrations {
    #[allow(unused_mut)] // becomes `mut` as soon as a migration is registered below
    let mut registry = AppMigrations::new();

    // `ferrobase_core::app::AppMigration` needs a function per direction with
    // the signature `fn(Arc<App>) -> AppMigrationFuture`; see
    // `ferrobase_core::app::AppMigrationFuture`.

    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_well_formed() {
        let runner = system_migrations();
        let mut files: Vec<&str> = runner.migrations().iter().map(|m| m.file).collect();
        let total = files.len();
        files.sort_unstable();
        files.dedup();
        assert_eq!(files.len(), total, "migration file names must be unique");
    }

    #[test]
    fn app_registry_is_well_formed_and_shares_no_file_with_the_sql_registry() {
        let registry = app_migrations();
        let mut files: Vec<&str> = registry.migrations().iter().map(|m| m.file).collect();
        let total = files.len();
        files.sort_unstable();
        files.dedup();
        assert_eq!(files.len(), total, "migration file names must be unique");

        // Both registries record into `_migrations`, so a file name registered
        // in one form must not appear in the other.
        for file in files {
            assert!(
                !system_migrations()
                    .migrations()
                    .iter()
                    .any(|sql| sql.file == file),
                "{file} is registered as both a SQL and an app-aware migration"
            );
        }
    }
}
