// id: life-028
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/migrations/1640988000_init.go#L12-L27 (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   // Register is a short alias for `AppMigrations.Register()`
//   // that is usually used in external/user defined migrations.
//   func Register(
//       up func(app core.App) error,
//       down func(app core.App) error,
//       optFilename ...string,
//   ) {
//       var optFiles []string
//       if len(optFilename) > 0 {
//           optFiles = optFilename
//       } else {
//           _, path, _, _ := runtime.Caller(1)
//           optFiles = append(optFiles, filepath.Base(path))
//       }
//       core.AppMigrations.Register(up, down, optFiles...)
//   }
//
// Mapping: `migrations.Register(up, down, optFilename...)` →
// `MigrationsRunner::register(Migration{file, up, down})`. The optional file
// name (default: the caller's base name) is the history key: Ferrobase records
// `Migration::file` verbatim in `_migrations`, and a second `up()` skips it, so
// registration is the only place the name is chosen.

use ferrobase_db::{Migration, MigrationsRunner};

use super::scalar;
use crate::boot;

#[tokio::test]
async fn life_028() {
    let app = boot().await;
    let db = app.app().db();

    let mut runner = MigrationsRunner::new();
    runner.register(Migration {
        file: "1796034486_add_widgets.go",
        up: |conn| conn.execute_batch("CREATE TABLE widgets (id TEXT PRIMARY KEY)"),
        down: |conn| conn.execute_batch("DROP TABLE widgets"),
    });

    let applied = runner.up(db).await.expect("apply the registered migration");
    assert_eq!(
        applied,
        ["1796034486_add_widgets.go"],
        "Register's file name is the history key"
    );
    let history = runner.applied(db).await.expect("read _migrations");
    assert_eq!(
        history
            .iter()
            .filter(|file| file.as_str() == "1796034486_add_widgets.go")
            .count(),
        1,
        "the file name is recorded exactly once: {history:?}"
    );
    assert_eq!(
        scalar(
            app.app(),
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'widgets'"
        )
        .await
        .expect("query schema"),
        1,
        "the migration's table exists"
    );

    // Re-running the runner does not replay the registered file.
    assert!(
        runner.up(db).await.expect("second up").is_empty(),
        "an already-applied file is skipped"
    );
    assert_eq!(
        runner.applied(db).await.expect("read _migrations").len(),
        history.len(),
        "the history is unchanged by a second up"
    );
}
