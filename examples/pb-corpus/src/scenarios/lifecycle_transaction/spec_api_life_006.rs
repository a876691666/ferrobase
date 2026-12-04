// id: life-006
// source: magooney-loon/pb-ext
//         https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/core/alerts/migrations.go#L20-L56
//         (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// license: MIT, commit a70d3f1d0bf95f6a35934f228cfc092e51835b83
// pb_ref: core/alerts/migrations.go:20-56 (`&core.Migration{File, Up, Down,
//         ReapplyCondition: func(txApp core.App, runner *core.MigrationsRunner,
//         fileName string) (bool, error) { return !txApp.AuxHasTable(TableName),
//         nil }}` + `core.AppMigrations.Add(migration)` + `txApp.AuxDB().NewQuery(
//         createTableSQL).Execute()`).
//
// design intent (from the PocketBase source): the alerts extension keeps its
// own table in `auxiliary.db`, so its migration body must reach the aux
// database. `AuxHasTable` makes the Up idempotent, and `ReapplyCondition`
// re-runs the migration when `auxiliary.db` was reset even though `_migrations`
// (which lives in `data.db`) still says it is applied.
//
// Ferrobase mapping: `AppMigration` gives the body a `txApp`-like `Arc<App>`
// bound to both the data and auxiliary transactions (via
// `aux_transaction_scoped` wrapping `transaction_scoped`), `App::aux_db()` is
// the `AuxDB()` equivalent, and `App::aux_table_exists(name)` is `AuxHasTable`.
// The Up body checks before creating, so it is idempotent like the Go one.
//
// deferred: `ReapplyCondition` itself has no counterpart in `AppMigration`
// (only `file`/`up`/`down`), so re-running after `auxiliary.db` was deleted
// cannot be triggered through the registry; the table-existence check and the
// aux write are asserted below.

use std::sync::Arc;

use ferrobase_core::App;
use ferrobase_core::app::{AppMigration, AppMigrationFuture, AppMigrations};

use super::*;

const TABLE: &str = "alerts_events";

fn aux_up(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        assert!(app.is_transactional(), "the data view is transactional");
        // `if !txApp.AuxHasTable(TableName) { create }`
        if !app.aux_table_exists(TABLE).await? {
            app.aux_db()
                .with_write(|conn| {
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS `alerts_events` \
                         (id TEXT PRIMARY KEY, payload TEXT NOT NULL DEFAULT '')",
                    )
                })
                .await?;
        }
        Ok(())
    })
}

fn aux_down(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        app.aux_db()
            .with_write(|conn| conn.execute_batch("DROP TABLE IF EXISTS `alerts_events`"))
            .await?;
        Ok(())
    })
}

#[tokio::test]
async fn life_006_app_migration_creates_a_table_in_the_auxiliary_database() {
    let app = crate::boot().await;
    let mut registry = AppMigrations::new();
    registry.register(AppMigration {
        file: "1796034486_alerts.go",
        up: aux_up,
        down: aux_down,
    });

    assert!(!app.app().aux_table_exists(TABLE).await.expect("aux state"));
    assert_eq!(
        registry.up(&app.app_arc()).await.expect("apply"),
        ["1796034486_alerts.go"]
    );

    // The table really lives in `auxiliary.db`.
    assert!(app.app().aux_table_exists(TABLE).await.expect("aux has"));
    assert_eq!(
        aux_scalar(
            app.app(),
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='alerts_events'",
        )
        .await
        .expect("aux sqlite_master"),
        1
    );
    // ... and the history row lives in `data.db`, like PocketBase.
    assert!(
        registry
            .applied(&app.app_arc())
            .await
            .expect("applied")
            .iter()
            .any(|file| file == "1796034486_alerts.go")
    );

    // `AuxHasTable`/`CREATE TABLE IF NOT EXISTS` keep Up idempotent; a second
    // `up` is a no-op because the history row already exists.
    assert!(registry.up(&app.app_arc()).await.expect("noop").is_empty());
    assert!(app.app().aux_table_exists(TABLE).await.expect("aux kept"));

    // `down` drops the auxiliary table and clears the history row.
    assert_eq!(
        registry.down(&app.app_arc(), 1).await.expect("revert"),
        ["1796034486_alerts.go"]
    );
    assert!(!app.app().aux_table_exists(TABLE).await.expect("aux gone"));
    assert!(
        registry
            .pending(&app.app_arc())
            .await
            .expect("pending")
            .contains(&"1796034486_alerts.go".to_owned())
    );
}
