// id: life-025
// source: pocketonehq/pocketone https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/extkit/migrate.go#L28-L38 (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go:
//   // Migration is one step of an extension's schema. Up and Down get the transaction's app.
//   type Migration struct {
//       Name string // unique in the extension; applied in name order ("0001_chats", "0002_meta_index")
//       Up   func(txApp core.App) error
//       Down func(txApp core.App) error // nil: the migration can't be reverted
//   }
//
//   // Migrator is an extension with migrations.
//   type Migrator interface {
//       Migrations() []Migration
//   }
//
// Mapping: `Migration{Name, Up, Down}` → `ferrobase_db::Migration{file, up, down}`;
// the extension applies them through `MigrationsRunner::register` + `up`, which
// runs them in registration order (the extension registers its `Name`s in name
// order). `down` reverts the most recently applied file first. Ferrobase's
// `down` is mandatory, unlike Go's nil (a Ferrobase migration always states its
// reverse).

use ferrobase_db::{Migration, MigrationsRunner};

use super::scalar;
use crate::boot;

#[tokio::test]
async fn life_025() {
    let app = boot().await;
    let db = app.app().db();

    let mut runner = MigrationsRunner::new();
    runner.register(Migration {
        file: "0001_chats",
        up: |conn| conn.execute_batch("CREATE TABLE chats (id TEXT PRIMARY KEY)"),
        down: |conn| conn.execute_batch("DROP TABLE chats"),
    });
    runner.register(Migration {
        file: "0002_meta_index",
        up: |conn| conn.execute_batch("CREATE TABLE meta_index (id TEXT PRIMARY KEY)"),
        down: |conn| conn.execute_batch("DROP TABLE meta_index"),
    });

    let applied = runner.up(db).await.expect("apply the extension migrations");
    assert_eq!(
        applied,
        ["0001_chats", "0002_meta_index"],
        "migrations run in the extension's registration (name) order"
    );
    assert!(
        runner.up(db).await.expect("re-run").is_empty(),
        "already-applied files are skipped through _migrations"
    );

    let reverted = runner.down(db, 1).await.expect("revert one step");
    assert_eq!(
        reverted,
        ["0002_meta_index"],
        "down reverts the most recently applied migration first"
    );
    assert_eq!(
        scalar(
            app.app(),
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'chats'"
        )
        .await
        .expect("query schema"),
        1,
        "the earlier migration stays applied"
    );
    assert_eq!(
        scalar(
            app.app(),
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'meta_index'"
        )
        .await
        .expect("query schema"),
        0,
        "the reverted migration's table is gone"
    );
}
