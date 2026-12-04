// id: life-012
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   return p.app.RunInTransaction(func(txApp core.App) error {
//       // insert the migration entry
//       _, err := txApp.DB().Insert(core.DefaultMigrationsTable, dbx.Params{
//           "file": name,
//           "applied": time.Now().UnixMicro(),
//       }).Execute()
//       if err != nil {
//           return err
//       }
//       if err := os.MkdirAll(p.config.Dir, os.ModePerm); err != nil {
//           return fmt.Errorf("failed to create migration dir: %w", err)
//       }
//       if err := os.WriteFile(filePath, []byte(template), 0644); err != nil {
//           return fmt.Errorf("failed to save automigrate file: %w", err)
//       }
//       return nil
//   })
//
// Mapping: `App.RunInTransaction` + the `_migrations` insert →
// `ferrobase_db::MigrationsRunner::up`, which runs the schema change and the
// history insert in one `BEGIN IMMEDIATE` transaction per migration. The
// observable contract is identical: after a successful run the `_migrations`
// row and the DDL are both committed; when the migration fails, neither the
// DDL nor the history row survives.

use ferrobase_db::{Migration, MigrationsRunner};

use super::{execute_sql, scalar};
use crate::boot;

#[tokio::test]
async fn life_012() {
    let app = boot().await;
    let db = app.app().db();

    let mut runner = MigrationsRunner::new();
    runner.register(Migration {
        file: "1737069557_automigrate_widgets.rs",
        up: |conn| {
            conn.execute_batch("CREATE TABLE life_012_widgets (id TEXT PRIMARY KEY)")?;
            Ok(())
        },
        down: |conn| conn.execute_batch("DROP TABLE life_012_widgets"),
    });

    let applied = runner.up(db).await.expect("apply the migration");
    assert_eq!(
        applied,
        ["1737069557_automigrate_widgets.rs"],
        "the runner reports the applied file name"
    );
    let history = runner.applied(db).await.expect("read _migrations");
    assert!(
        history.contains(&"1737069557_automigrate_widgets.rs".to_owned()),
        "the applied migration is recorded: {history:?}"
    );

    // The DDL and the history row committed together and are usable.
    execute_sql(app.app(), "INSERT INTO life_012_widgets (id) VALUES ('w1')")
        .await
        .expect("the created table is live");
    assert_eq!(
        scalar(app.app(), "SELECT COUNT(*) FROM life_012_widgets")
            .await
            .expect("count rows"),
        1
    );

    // A failing migration rolls the schema change and its history row back.
    let mut failing = MigrationsRunner::new();
    failing.register(Migration {
        file: "1737069558_automigrate_broken.rs",
        up: |conn| {
            conn.execute_batch(
                "CREATE TABLE life_012_broken (id TEXT);
                 SELECT * FROM life_012_missing",
            )
        },
        down: |conn| conn.execute_batch("DROP TABLE life_012_broken"),
    });
    let error = failing
        .up(db)
        .await
        .expect_err("the broken migration must fail");
    assert!(
        error
            .to_string()
            .contains("1737069558_automigrate_broken.rs"),
        "the runner names the failing file: {error}"
    );
    let history = failing.applied(db).await.expect("read _migrations");
    assert!(
        !history.contains(&"1737069558_automigrate_broken.rs".to_owned()),
        "a rolled-back migration keeps no history row: {history:?}"
    );
    assert_eq!(
        scalar(
            app.app(),
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'life_012_broken'"
        )
        .await
        .expect("query schema"),
        0,
        "a rolled-back migration keeps no table"
    );
}
