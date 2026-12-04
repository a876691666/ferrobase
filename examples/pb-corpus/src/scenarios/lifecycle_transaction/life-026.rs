// id: life-026
// source: pocketonehq/pocketone https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/extkit/migrate.go#L220-L228 (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go:
//   app.OnBootstrap().Bind(&hook.Handler[*core.BootstrapEvent]{
//       Id: "__extkitMigrations__",
//       Func: func(e *core.BootstrapEvent) error {
//           if err := e.Next(); err != nil { // the database is open and PocketBase's system migrations have run
//               return err
//           }
//           return run(e.App)
//       },
//   })
//
// Mapping: `OnBootstrap` → `hooks.on_bootstrap.bind`; `run(e.App)` →
// `MigrationsRunner::up(&app.db())`. The `e.Next()` point (database open,
// system migrations recorded) is what the assertion checks: before the
// extension runner runs, `_migrations` already contains PocketBase's system
// files, and the extension row is appended after them.
//
// Deviation: Ferrobase's `on_bootstrap` is a synchronous `Hook`, so it cannot
// await the async runner. The composition root runs the runner immediately
// after `bootstrap()` returns — the same lifecycle point the Go code uses
// (after `e.Next()`, before serving) — and the test asserts the bootstrap hook
// fired and the system history is already present at that point.

use ferrobase_db::{Migration, MigrationsRunner};

use crate::boot_with;

#[tokio::test]
async fn life_026() {
    let app = boot_with(|hooks| {
        hooks.on_bootstrap.bind(|_event| Ok(()));
    })
    .await;
    let db = app.app().db();

    // The bootstrap hook has run and the database holds PocketBase's system
    // migration history: this is PocketBase's `e.Next()` point.
    app.events().assert_contains("on_bootstrap");
    assert!(app.app().is_bootstrapped());
    let probe = MigrationsRunner::new();
    let system_history = probe.applied(db).await.expect("read _migrations");
    assert!(
        system_history
            .iter()
            .any(|file| file == "1640988000_init.go"),
        "PocketBase's system migrations have run: {system_history:?}"
    );
    assert!(
        system_history.len() >= 8,
        "all system migration files are recorded: {system_history:?}"
    );

    // Run the extension's own migrations at that lifecycle point.
    let mut runner = MigrationsRunner::new();
    runner.register(Migration {
        file: "1796034489_extkit_0001.rs",
        up: |conn| conn.execute_batch("CREATE TABLE extkit_settings (key TEXT PRIMARY KEY)"),
        down: |conn| conn.execute_batch("DROP TABLE extkit_settings"),
    });
    let applied = runner.up(db).await.expect("run the extension migrations");
    assert_eq!(applied, ["1796034489_extkit_0001.rs"]);

    let history = runner.applied(db).await.expect("read _migrations");
    assert_eq!(
        history.last().map(String::as_str),
        Some("1796034489_extkit_0001.rs"),
        "the extension migration is recorded after the system history"
    );
}
