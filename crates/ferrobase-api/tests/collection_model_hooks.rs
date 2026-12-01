//! Collection-backed model hook tests.
//!
//! Ferrobase has no generic reflected `core.Model`; collection writes are the
//! second model family after records. These tests bind the PocketBase-named
//! `on_model_*` slots directly and drive the public `App::save_collection` /
//! `App::delete_collection` paths, including the pre-write abort mapping.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrobase_core::{App, Config, Error, ModelErrorEvent, ModelEvent};
use ferrobase_schema::{Collection, Field};

fn unique_dir(label: &str) -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-api-collection-model-hooks-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

#[derive(Clone, Debug)]
struct Seen {
    phase: &'static str,
    collection: String,
    is_collection: bool,
    error: Option<String>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

fn capture(event: &ModelEvent, phase: &'static str) -> Seen {
    Seen {
        phase,
        collection: event.table_name().to_owned(),
        is_collection: event.model.as_collection().is_some(),
        error: None,
    }
}

fn capture_error(event: &ModelErrorEvent, phase: &'static str) -> Seen {
    Seen {
        phase,
        collection: event.table_name().to_owned(),
        is_collection: event.model.as_collection().is_some(),
        error: Some(event.error.clone()),
    }
}

macro_rules! bind_event {
    ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture(event, $phase);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }};
}

macro_rules! bind_error {
    ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture_error(event, $phase);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }};
}

fn bind_all(app: &mut App, log: &Log) {
    bind_event!(app, log, on_model_validate, "validate");
    bind_event!(app, log, on_model_create, "create");
    bind_event!(app, log, on_model_create_execute, "create-execute");
    bind_event!(app, log, on_model_after_create_success, "create-success");
    bind_error!(app, log, on_model_after_create_error, "create-error");
    bind_event!(app, log, on_model_update, "update");
    bind_event!(app, log, on_model_update_execute, "update-execute");
    bind_event!(app, log, on_model_after_update_success, "update-success");
    bind_error!(app, log, on_model_after_update_error, "update-error");
    bind_event!(app, log, on_model_delete, "delete");
    bind_event!(app, log, on_model_delete_execute, "delete-execute");
    bind_event!(app, log, on_model_after_delete_success, "delete-success");
    bind_error!(app, log, on_model_after_delete_error, "delete-error");
}

async fn boot(log: &Log) -> App {
    let dir = unique_dir("app");
    let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    bind_all(&mut app, log);
    app.bootstrap().await.unwrap();
    app
}

#[test]
fn collection_writes_fire_the_model_set_in_order() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;

        let mut collection = Collection::new_base("model_posts");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("create collection");

        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(
            phases,
            vec!["validate", "create", "create-execute", "create-success"]
        );
        assert!(log.lock().unwrap().iter().all(|seen| seen.is_collection));
        assert_eq!(log.lock().unwrap()[0].collection, "model_posts");

        log.lock().unwrap().clear();
        let old = collection.clone();
        collection.add_field(Field::text("body"));
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("update collection");
        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(
            phases,
            vec!["validate", "update", "update-execute", "update-success"]
        );

        log.lock().unwrap().clear();
        app.delete_collection(&collection)
            .await
            .expect("delete collection");
        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(phases, vec!["delete", "delete-execute", "delete-success"]);
        assert!(app.collection("model_posts").is_none());
        app.shutdown();
    });
}

#[test]
fn pre_write_hook_aborts_and_fires_the_error_slot() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;
        app.hooks_mut().on_model_create.bind(|_event| {
            Box::pin(async move { Err(Error::Hook("blocked collection".to_owned())) })
        });

        let mut collection = Collection::new_base("blocked_posts");
        collection.add_field(Field::text("title"));
        let error = app
            .save_collection(&mut collection, None)
            .await
            .expect_err("pre-write hook must abort");
        assert!(matches!(error, Error::Hook(message) if message == "blocked collection"));
        assert!(app.collection("blocked_posts").is_none());

        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(phases, vec!["validate", "create", "create-error"]);
        assert!(
            log.lock().unwrap()[2]
                .error
                .as_deref()
                .is_some_and(|message| message.contains("blocked collection"))
        );
        app.shutdown();
    });
}
