// id: life-004
// source: magooney-loon/pb-ext https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/core/server/server.go#L97-L114 (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// go:
//   app.OnBootstrap().BindFunc(func(e *core.BootstrapEvent) error {
//       app.Logger().Info("🌱 Server bootstrapping",
//           "time", time.Now(),
//           "pid", os.Getpid(),
//       )
//
//       if err := e.Next(); err != nil {
//           return NewInternalError("bootstrap_initialization", "Failed to initialize core resources", err)
//       }
//       // pb-ext's schemas must exist before the job manager and analytics come
//       // up, and OnBootstrap runs before apis.Serve reaches RunAllMigrations.
//       if err := applyOwnMigrations(app); err != nil {
//           return NewInternalError("bootstrap_migrations", "Failed to apply pb-ext migrations", err)
//       }
//
// Mapping: `OnBootstrap` → `hooks.on_bootstrap.bind`. The hook is a synchronous
// `Hook<BootstrapEvent>`; it runs after the databases, settings, system
// migrations and plugins are ready (the `e.Next()` point), which is what the
// logger call observes. `BootstrapEvent::at` is the timestamp the Go handler
// logs; the data directory is already open when the hook runs.

use std::sync::{Arc, Mutex};

use crate::boot_with;

#[tokio::test]
async fn life_004() {
    let recorded: Arc<Mutex<Vec<i64>>> = Arc::default();
    let handler_recorded = Arc::clone(&recorded);
    let app = boot_with(move |hooks| {
        hooks.on_bootstrap.bind(move |event| {
            // PocketBase logs time+pid; Ferrobase logs the event timestamp and
            // runs after the data directory is initialized.
            handler_recorded
                .lock()
                .expect("bootstrap metadata log")
                .push(event.at.timestamp());
            Ok(())
        });
    })
    .await;

    let timestamps = recorded.lock().expect("bootstrap metadata log").clone();
    assert_eq!(
        timestamps.len(),
        1,
        "OnBootstrap must run exactly once per bootstrap"
    );
    assert!(
        timestamps[0] > 0,
        "the bootstrap event must carry a timestamp"
    );
    assert!(
        app.app().is_bootstrapped(),
        "the hook runs after bootstrap finished initializing"
    );
    assert!(
        app.data_dir().join("data.db").exists(),
        "the data directory is open when OnBootstrap runs"
    );
    app.events().assert_order(&["on_bootstrap"]);
}
