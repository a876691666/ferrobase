//! Cross-process `.notify/` reload.
//!
//! Two independent [`App`] instances are bootstrapped against the same data
//! directory, which is the closest in-process simulation of two `ferrobase`
//! processes sharing `pb_data`: each has its own SQLite writer/read pool and
//! its own instance id. Both watchers run, so the test exercises both
//! directions (A writes -> B sees, B writes -> A sees).
//!
//! A real second process adds process-boundary coverage but no extra protocol
//! coverage: the marker files are the only channel either way. The CLI test
//! `notify_reload_cli.rs` covers a genuine second process for settings.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ferrobase_core::{App, Config};
use ferrobase_schema::Collection;

/// Generous upper bound: the watcher debounce is 50 ms, this only guards
/// against a hung test on a slow CI machine.
const RELOAD_BOUND: Duration = Duration::from_secs(20);

fn temp_dir(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-core-notify-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

async fn boot(data_dir: &Path) -> Arc<App> {
    let config = Config::new(data_dir, "127.0.0.1:0".parse().unwrap(), false);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap");
    let app = Arc::new(app);
    app.start_notify_watcher().expect("start notify watcher");
    app
}

/// Polls `condition` until it is true or the bounded interval elapses.
async fn reloaded(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + RELOAD_BOUND;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    condition()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_and_collections_reload_in_both_directions() {
    let dir = temp_dir("two-apps");
    let _ = tokio::fs::remove_dir_all(&dir).await;

    let first = boot(&dir).await;
    let second = boot(&dir).await;

    // First -> second: a settings save in one process is visible in the other.
    let mut settings = first.settings().as_ref().clone();
    settings.meta.app_name = "Written by first".to_owned();
    first.save_settings(settings).await.expect("first save");

    assert!(
        reloaded(|| second.settings().meta.app_name == "Written by first").await,
        "second app did not reload the settings written by the first app"
    );

    // Second -> first: the reverse direction must work too, which is the part
    // a watcher without marker writers would miss.
    let mut settings = second.settings().as_ref().clone();
    settings.meta.app_name = "Written by second".to_owned();
    second.save_settings(settings).await.expect("second save");

    assert!(
        reloaded(|| first.settings().meta.app_name == "Written by second").await,
        "first app did not reload the settings written by the second app"
    );

    // First -> second: collection creation publishes the new schema.
    let mut collection = Collection::new_base("cross_process_posts");
    first
        .save_collection(&mut collection, None)
        .await
        .expect("create collection");
    assert!(
        reloaded(|| second.collection("cross_process_posts").is_some()).await,
        "second app did not reload the collection created by the first app"
    );

    // Second -> first: deletion reloads as well.
    let saved = second
        .collection("cross_process_posts")
        .expect("second app sees the created collection");
    second
        .delete_collection(&saved)
        .await
        .expect("delete collection");
    assert!(
        reloaded(|| first.collection("cross_process_posts").is_none()).await,
        "first app did not reload the collection deleted by the second app"
    );

    first.stop_notify_watcher().await;
    second.stop_notify_watcher().await;
    drop(first);
    drop(second);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_watcher_ends_its_task_and_survives_shutdown() {
    let dir = temp_dir("shutdown");
    let _ = tokio::fs::remove_dir_all(&dir).await;

    let app = boot(&dir).await;
    app.stop_notify_watcher().await;
    let mut app = Arc::try_unwrap(app).unwrap_or_else(|_| panic!("watcher must release the app"));
    app.shutdown();
    assert!(app.try_db().is_none());

    drop(app);
    let _ = tokio::fs::remove_dir_all(&dir).await;
}
