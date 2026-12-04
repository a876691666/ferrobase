// id: life-024
// source: pocketonehq/pocketone https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/api-tokens/oauth.go#L172-L190 (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go:
//   app.OnBootstrap().BindFunc(func(e *core.BootstrapEvent) error {
//       if err := e.Next(); err != nil {
//           return err
//       }
//       return EnsureOAuthSchema(e.App)
//   })
//   app.OnServe().BindFunc(func(se *core.ServeEvent) error {
//       s.router = se.Router
//       s.bindRoutes(se)
//       return se.Next()
//   })
//   app.Cron().MustAdd("__pbOAuthCleanup__", "*/30 * * * *", func() {
//       if err := s.deleteExpired(); err != nil {
//           app.Logger().Warn("api-tokens: oauth: cleanup", "error", err)
//       }
//   })
//   if pb, ok := app.(*pocketbase.PocketBase); ok {
//       pb.RootCmd.AddCommand(NewOAuthCommand(s))
//   }
//
// Mapping: `OnBootstrap` → `hooks.on_bootstrap.bind` (the schema step runs in
// the bootstrap window, before serving); `OnServe` → `ServerBuilder::on_serve`
// (bind routes); `Cron().MustAdd` → `Scheduler::add`, driven through
// `Scheduler::run_now(...).run()` so the test observes one cleanup pass.
//
// Deviation: Ferrobase's `on_bootstrap` is a synchronous `Hook`, so it cannot
// await the async SQL/collection writes. The schema work therefore runs right
// after `bootstrap()` (the same lifecycle point: databases open, system
// migrations recorded) and before `on_serve`; the hook records the window and
// the test asserts the ordering.

use std::sync::Arc;

use super::{execute_sql, scalar, start_server};
use crate::boot_with;

const CLEANUP_JOB: &str = "__pbOAuthCleanup__";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn life_024() {
    let log = Arc::new(ferrobase_testkit::EventLog::new());
    let bootstrap_log = Arc::clone(&log);
    let app = boot_with(move |hooks| {
        hooks.on_bootstrap.bind(move |event| {
            assert!(
                event.at.timestamp() > 0,
                "the bootstrap event is timestamped"
            );
            bootstrap_log.push("on_bootstrap:ensure-oauth-schema");
            Ok(())
        });
    })
    .await;

    // EnsureOAuthSchema: one table with one expired and one live token.
    execute_sql(
        app.app(),
        "CREATE TABLE oauth_tokens (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            token TEXT NOT NULL,
            expired INTEGER NOT NULL
        );
        INSERT INTO oauth_tokens (token, expired) VALUES ('old', 1);
        INSERT INTO oauth_tokens (token, expired) VALUES ('fresh', 0);",
    )
    .await
    .expect("create the oauth schema");

    let serve_log = Arc::clone(&log);
    let server = start_server(app.app_arc(), move |builder| {
        builder.on_serve(move |event| {
            let app = event.app().expect("ServeEvent carries the running app");
            let job_app = Arc::clone(&app);
            app.cron()
                .add(CLEANUP_JOB, "*/30 * * * *", move || {
                    let app = Arc::clone(&job_app);
                    async move {
                        let _ = app
                            .db()
                            .with_write(|conn| {
                                conn.execute("DELETE FROM oauth_tokens WHERE expired = 1", [])
                            })
                            .await;
                    }
                })
                .expect("register the OAuth cleanup cron");
            serve_log.push("on_serve:oauth-cleanup");
            Ok(())
        });
    })
    .await;

    assert_eq!(
        log.snapshot(),
        ["on_bootstrap:ensure-oauth-schema", "on_serve:oauth-cleanup"],
        "the schema exists before serve, and serve registers the cleanup"
    );
    let cleanup = app
        .app()
        .cron()
        .run_now(CLEANUP_JOB)
        .expect("the cleanup job is registered");
    cleanup.run().await;
    assert_eq!(
        scalar(
            app.app(),
            "SELECT COUNT(*) FROM oauth_tokens WHERE expired = 0"
        )
        .await
        .expect("count live tokens"),
        1,
        "the live token survives the cleanup"
    );
    assert_eq!(
        scalar(app.app(), "SELECT COUNT(*) FROM oauth_tokens")
            .await
            .expect("count tokens"),
        1,
        "deleteExpired removed the expired token"
    );

    server.shutdown().await;
    assert!(
        !app.app().cron().has_started(),
        "serve teardown stops the ticker"
    );
    app.events().assert_contains("on_terminate");
}
