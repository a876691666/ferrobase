//! Startup migration step for `serve`.
//!
//! PocketBase applies application migrations at the top of `apis.Serve`
//! (`apis/serve.go`: `RunAllMigrations` before `BuildMux`/`net.Listen`); a
//! failure exits the process non-zero and the server never listens. Ferrobase
//! keeps that lifecycle order: [`apply_on_start`] runs right after
//! `App::bootstrap()` (which creates the bootstrap schema and the system
//! collections) and before the router is built or any socket is bound.
//!
//! JavaScript/TypeScript migrations stay rejected by
//! `migrate::reject_user_js_migrations` *before* bootstrap and before this
//! step: this module only runs the compiled Rust registry and never inspects
//! `pb_migrations/`. Keeping the two concerns separate means a failed
//! rejection cannot leave a half-migrated database behind.
//!
//! # Transaction semantics
//!
//! Ferrobase uses **one transaction per migration**, and each one commits
//! independently (`MigrationsRunner::up`). PocketBase instead wraps the whole
//! pending list in a single transaction (`MigrationsRunner.Up` in
//! `core/migrations_runner.go`), so Go is all-or-nothing across the set while
//! Ferrobase is all-or-nothing per file. The observable startup contract is
//! the same: either every migration succeeds or `serve` exits non-zero before
//! listening. With Ferrobase's semantics a failing migration rolls back its
//! own DDL and history row, while migrations committed earlier in the same run
//! stay applied — exactly what `ferrobase migrate up` does.

use std::sync::Arc;

use anyhow::Context as _;
use ferrobase_core::App;
use ferrobase_core::app::AppMigrations;
use ferrobase_db::MigrationsRunner;

/// Applies every pending compiled migration before the server starts
/// listening.
///
/// Returns the file names applied by this call, in registration order; an
/// empty vector means nothing was pending and nothing is logged.
///
/// Call this after [`App::bootstrap`] and before building the router/binding
/// the listener. The caller must run the JavaScript migration rejection first
/// (`migrate::reject_user_js_migrations`), as `serve` already does before
/// bootstrap.
///
/// Errors are returned with the failing migration's file name, so `serve` can
/// abort with an actionable message. The failed migration's transaction —
/// DDL and `_migrations` row — is rolled back by the runner.
pub async fn apply_on_start(
    app: &Arc<App>,
    runner: &MigrationsRunner,
    app_registry: &AppMigrations,
) -> anyhow::Result<Vec<String>> {
    let mut applied = runner
        .up(app.db())
        .await
        .context("failed to apply pending migrations at startup")?;

    for file in &applied {
        tracing::info!(migration = %file, "applied migration");
    }

    // PocketBase applies its `AppMigrations` in the same startup step; the
    // app-aware steps run after the SQL registry and each one owns a data
    // transaction wrapped in an auxiliary one (`AppMigrations::up`).
    let app_applied = app_registry
        .up(app)
        .await
        .context("failed to apply pending app-aware migrations at startup")?;
    for file in &app_applied {
        tracing::info!(migration = %file, "applied app-aware migration");
    }
    applied.extend(app_applied);

    Ok(applied)
}
