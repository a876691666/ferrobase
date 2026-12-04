// id: life-013
// source: magooney-loon/pb-ext https://github.com/magooney-loon/pb-ext (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// go:
//   func applyOwnMigrations(app core.App) error {
//       list := core.MigrationsList{}
//       for _, m := range ownMigrations() {
//           list.Add(m)
//       }
//
//       applied, err := core.NewMigrationsRunner(app, list).Up()
//       if err != nil {
//           return fmt.Errorf("apply pb-ext migrations: %w", err)
//       }
//
//       for _, file := range applied {
//           app.Logger().Info("Applied pb-ext migration", "file", file)
//       }
//
//       return nil
//   }
//
// Mapping: `core.NewMigrationsRunner(app, list).Up()` →
// `MigrationsRunner::new()` + `register(Migration)` + `up(&db)`. The runner only
// knows the files registered on it, and `_migrations` is the shared history, so
// applying an extension's own list leaves every other extension's (and
// PocketBase's system) migrations exactly as they were.

use ferrobase_db::{Migration, MigrationsRunner};

use super::scalar;
use crate::boot;

#[tokio::test]
async fn life_013() {
    let app = boot().await;
    let db = app.app().db();

    let mut own = MigrationsRunner::new();
    own.register(Migration {
        file: "1796034486_pb_ext_0001.rs",
        up: |conn| conn.execute_batch("CREATE TABLE pb_ext_items (id TEXT PRIMARY KEY)"),
        down: |conn| conn.execute_batch("DROP TABLE pb_ext_items"),
    });

    let applied = own.up(db).await.expect("apply only pb-ext migrations");
    assert_eq!(
        applied,
        ["1796034486_pb_ext_0001.rs"],
        "only the extension's registered migration runs"
    );
    assert_eq!(
        scalar(
            app.app(),
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'pb_ext_items'"
        )
        .await
        .expect("query schema"),
        1
    );

    // A different extension's migration is not in pb-ext's list: it stays
    // pending and unapplied even though it shares the same `_migrations` table.
    let mut other = MigrationsRunner::new();
    other.register(Migration {
        file: "1796034487_other_0001.rs",
        up: |conn| conn.execute_batch("CREATE TABLE other_items (id TEXT PRIMARY KEY)"),
        down: |conn| conn.execute_batch("DROP TABLE other_items"),
    });
    assert_eq!(
        other.pending(db).await.expect("read pending"),
        ["1796034487_other_0001.rs"],
        "the other extension's migration was not applied by pb-ext's runner"
    );
    let history = own.applied(db).await.expect("read _migrations");
    assert!(
        !history.contains(&"1796034487_other_0001.rs".to_owned()),
        "no foreign history row was written: {history:?}"
    );
    assert_eq!(
        scalar(
            app.app(),
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'other_items'"
        )
        .await
        .expect("query schema"),
        0
    );
}
