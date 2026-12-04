//! Generic `App::write_other_model` pipeline for tables outside the record path.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::{App, ChainEvent, Config, Error, ModelAction, ModelErrorEvent, ModelEvent};
use serde_json::json;

fn new_app(label: &str) -> App {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ferrobase-other-model-{label}-{}-{nanos}",
        std::process::id()
    ));
    App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
    phase: &'static str,
    table: String,
    action: ModelAction,
    error: Option<String>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

fn bind(
    app: &mut App,
    log: &Log,
    hook: fn(&mut App) -> &mut ferrobase_core::AsyncHook<ModelEvent>,
    phase: &'static str,
) {
    let log = Arc::clone(log);
    hook(app).bind(move |event| {
        let seen = Seen {
            phase,
            table: event.table_name().to_owned(),
            action: event.action,
            error: None,
        };
        let log = Arc::clone(&log);
        Box::pin(async move {
            log.lock().unwrap().push(seen);
            // The model slots are chains: continue to the stage default.
            event.next().await
        })
    });
}

fn bind_error(
    app: &mut App,
    log: &Log,
    hook: fn(&mut App) -> &mut ferrobase_core::AsyncHook<ModelErrorEvent>,
    phase: &'static str,
) {
    let log = Arc::clone(log);
    hook(app).bind(move |event| {
        let seen = Seen {
            phase,
            table: event.table_name().to_owned(),
            action: event.action,
            error: Some(event.error.clone()),
        };
        let log = Arc::clone(&log);
        Box::pin(async move {
            log.lock().unwrap().push(seen);
            Ok(())
        })
    });
}

#[tokio::test]
async fn write_other_model_runs_update_hooks_around_the_write() {
    let mut app = new_app("update");
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind(
        &mut app,
        &log,
        |app| &mut app.hooks_mut().on_model_update,
        "update",
    );
    bind(
        &mut app,
        &log,
        |app| &mut app.hooks_mut().on_model_validate,
        "validate",
    );
    bind(
        &mut app,
        &log,
        |app| &mut app.hooks_mut().on_model_update_execute,
        "update-execute",
    );
    bind(
        &mut app,
        &log,
        |app| &mut app.hooks_mut().on_model_after_update_success,
        "update-success",
    );

    app.write_other_model(
        "widgets",
        json!({"id": "w1", "name": "one"}),
        ModelAction::Update,
        || async { Ok(()) },
    )
    .await
    .expect("generic update");

    let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
    assert_eq!(
        phases,
        ["update", "validate", "update-execute", "update-success"]
    );
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .all(|seen| seen.table == "widgets" && seen.action == ModelAction::Update)
    );
}

#[tokio::test]
async fn write_other_model_fires_error_and_skips_write_when_a_hook_rejects() {
    let mut app = new_app("error");
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    bind_error(
        &mut app,
        &log,
        |app| &mut app.hooks_mut().on_model_after_update_error,
        "update-error",
    );
    let wrote = Arc::new(AtomicBool::new(false));
    let wrote_in_write = Arc::clone(&wrote);
    let error = app
        .write_other_model(
            "widgets",
            json!({"id": "w1"}),
            ModelAction::Update,
            move || {
                let wrote = Arc::clone(&wrote_in_write);
                async move {
                    wrote.store(true, Ordering::SeqCst);
                    Err::<(), _>(Error::Hook("boom".into()))
                }
            },
        )
        .await
        .expect_err("write error");
    assert_eq!(error.to_string(), "hook error: boom");
    assert!(wrote.load(Ordering::SeqCst));
    {
        let seen = log.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].phase, "update-error");
        assert_eq!(seen[0].error.as_deref(), Some("hook error: boom"));
    }

    let mut rejecting = new_app("reject");
    let rejected = Arc::new(AtomicBool::new(false));
    let rejected_in_hook = Arc::clone(&rejected);
    rejecting.hooks_mut().on_model_delete.bind(move |_event| {
        let rejected = Arc::clone(&rejected_in_hook);
        Box::pin(async move {
            rejected.store(true, Ordering::SeqCst);
            Err(Error::Hook("rejected".into()))
        })
    });
    let wrote = Arc::new(AtomicBool::new(false));
    let wrote_in_write = Arc::clone(&wrote);
    let error = rejecting
        .write_other_model(
            "widgets",
            json!({"id": "w1"}),
            ModelAction::Delete,
            move || {
                let wrote = Arc::clone(&wrote_in_write);
                async move {
                    wrote.store(true, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect_err("hook rejects");
    assert_eq!(error.to_string(), "hook error: rejected");
    assert!(rejected.load(Ordering::SeqCst));
    assert!(!wrote.load(Ordering::SeqCst));
}
