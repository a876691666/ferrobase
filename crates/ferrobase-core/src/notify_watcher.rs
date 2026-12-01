//! Cross-process settings/collections reload.
//!
//! PocketBase listens on `<dataDir>/.notify/` with an OS filesystem watcher
//! (`core/notify_watcher.go`). A process that saves settings or collections
//! writes an empty `settings@<instance>`/`collections@<instance>` marker and
//! removes it again; every other process watching the directory reloads the
//! matching in-memory cache. Ferrobase used to create the directory for
//! filesystem parity without ever watching it, so an out-of-band CLI/API write
//! was only visible after a restart.
//!
//! This module implements the same protocol:
//!
//! * [`NotifyWatcher::start`] watches the directory through the cross-platform
//!   [`notify`] crate (a native backend, not a polling loop);
//! * events for the current instance's own markers are ignored, matching Go's
//!   `instanceId` suffix check, so a save never reloads its writer twice;
//! * `Remove` events are ignored (the writer removes every marker right after
//!   creating it) and only `settings@`/`collections@` names are considered;
//! * a 50 ms debounce matches PocketBase's `time.AfterFunc(50ms, ...)`, so a
//!   burst of writes reloads once;
//! * reload failures are logged and do not stop the watcher or the server.
//!
//! The watcher task keeps only a [`Weak`] reference to the app: the app can be
//! dropped while the task is parked, and `serve` can stop the watcher without
//! owning the last `Arc`. [`crate::App::stop_notify_watcher`] closes the
//! watcher and joins the task before the database is released. The same stop
//! runs from [`crate::App::terminate`], which works through `&self` and then
//! fires the terminate/bootstrap-clear hooks.

use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::app::App;
use crate::error::{Error, Result};

/// Marker file prefix PocketBase uses for settings changes.
pub(crate) const SETTINGS_MARKER_PREFIX: &str = "settings@";

/// Marker file prefix PocketBase uses for collection changes.
pub(crate) const COLLECTIONS_MARKER_PREFIX: &str = "collections@";

/// PocketBase's notify debounce (`time.AfterFunc(50*time.Millisecond, ...)`).
const DEBOUNCE: Duration = Duration::from_millis(50);

/// Generates a per-app instance suffix for marker names.
///
/// The value only has to be unique between live processes sharing a data
/// directory; Go uses a 10 character pseudorandom string for the same purpose.
pub(crate) fn new_instance_id() -> String {
    use std::hash::{BuildHasher, Hasher};

    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    if let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.write_u128(elapsed.as_nanos());
    }
    // 40 bits keeps the suffix at PocketBase's 10 hex characters.
    format!("{:010x}", hasher.finish() & 0xff_ffff_ffff)
}

/// The cache that a marker file asks the running app to reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReloadKind {
    Settings,
    Collections,
}

/// State a marker event asks to reload.
#[derive(Default)]
struct PendingReload {
    settings: bool,
    collections: bool,
}

impl PendingReload {
    fn insert(&mut self, kind: ReloadKind) {
        match kind {
            ReloadKind::Settings => self.settings = true,
            ReloadKind::Collections => self.collections = true,
        }
    }

    fn is_empty(&self) -> bool {
        !self.settings && !self.collections
    }

    fn clear(&mut self) {
        self.settings = false;
        self.collections = false;
    }
}

/// Handle to the running `.notify/` watcher.
///
/// Dropping the handle stops the OS watcher and aborts the reload task; call
/// [`NotifyWatcher::stop`] to wait for an in-flight reload instead.
pub(crate) struct NotifyWatcher {
    watcher: Option<RecommendedWatcher>,
    task: Option<JoinHandle<()>>,
}

impl NotifyWatcher {
    /// Starts watching `dir` for markers written by other app instances.
    ///
    /// The caller must run inside a Tokio runtime; `serve` starts the watcher
    /// after bootstrap, so every database/cache is already initialized.
    pub(crate) fn start(app: &Arc<App>, dir: PathBuf, instance_id: String) -> Result<Self> {
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut watcher = build_watcher(events_tx)?;
        watcher
            .watch(&dir, RecursiveMode::NonRecursive)
            .map_err(|error| {
                Error::Notify(format!(
                    "unable to watch notify dir {}: {error}",
                    dir.display()
                ))
            })?;

        let handle = tokio::runtime::Handle::try_current().map_err(|error| {
            Error::Notify(format!("notify watcher requires a runtime: {error}"))
        })?;
        let task = handle.spawn(watch_loop(Arc::downgrade(app), instance_id, events_rx));

        Ok(Self {
            watcher: Some(watcher),
            task: Some(task),
        })
    }

    /// Stops the watcher and waits for the reload task to exit.
    ///
    /// Dropping the [`RecommendedWatcher`] closes its event channel, which ends
    /// the task's `recv()` loop after any reload already in flight completes.
    pub(crate) async fn stop(mut self) {
        self.watcher.take();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for NotifyWatcher {
    fn drop(&mut self) {
        self.watcher.take();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Builds the platform watcher with a forwarding channel.
fn build_watcher(events: UnboundedSender<Event>) -> Result<RecommendedWatcher> {
    notify::recommended_watcher(move |result: notify::Result<Event>| match result {
        Ok(event) => {
            // The loop also ends when the app is dropped, so a closed receiver
            // is expected during shutdown.
            let _ = events.send(event);
        }
        Err(error) => tracing::warn!(%error, "Notify dir watch error"),
    })
    .map_err(|error| Error::Notify(format!("failed to init notify dir watcher: {error}")))
}

/// Reload loop: classify events, debounce, then reload the matching caches.
async fn watch_loop(app: Weak<App>, instance_id: String, mut events: UnboundedReceiver<Event>) {
    let mut pending = PendingReload::default();

    while let Some(event) = events.recv().await {
        if let Some(kind) = classify(&event, &instance_id) {
            pending.insert(kind);
        }
        if pending.is_empty() {
            continue;
        }

        // PocketBase resets a 50 ms timer on every relevant event and reloads
        // once the burst goes quiet.
        let mut deadline = tokio::time::Instant::now() + DEBOUNCE;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => break,
                event = events.recv() => {
                    match event {
                        Some(event) => {
                            if let Some(kind) = classify(&event, &instance_id) {
                                pending.insert(kind);
                                deadline = tokio::time::Instant::now() + DEBOUNCE;
                            }
                        }
                        None => return,
                    }
                }
            }
        }

        let Some(app) = app.upgrade() else {
            return;
        };
        // A bootstrap is restarting/the app is shutting down: the cache will
        // be rebuilt from the database anyway.
        if app.try_db().is_none() {
            return;
        }

        // Settings first: a settings reload also re-syncs the automatic backup
        // cron and log retention, and PocketBase applies `ReloadSettings`
        // before `ReloadCachedCollections` in the same event burst.
        if pending.settings {
            tracing::debug!("Reloading settings after notify event");
            if let Err(error) = app.reload_settings().await {
                tracing::warn!(%error, "Failed to reload app settings after notify");
            }
        }
        if pending.collections {
            tracing::debug!("Reloading cached collections after notify event");
            if let Err(error) = app.reload_collections().await {
                tracing::warn!(%error, "Failed to reload cached collections after notify");
            }
        }
        pending.clear();
    }
}

/// Returns the cache a marker event asks to reload, or `None` when the event
/// belongs to the current instance, is a cleanup removal, or names an unrelated
/// file.
fn classify(event: &Event, instance_id: &str) -> Option<ReloadKind> {
    // Writers create and immediately remove their marker; the removal is the
    // cleanup half of a change that was already handled on create.
    if matches!(event.kind, EventKind::Remove(_)) {
        return None;
    }

    event.paths.iter().find_map(|path| {
        let name = path.file_name()?.to_str()?;
        if name.ends_with(instance_id) {
            return None;
        }
        if name.starts_with(SETTINGS_MARKER_PREFIX) {
            Some(ReloadKind::Settings)
        } else if name.starts_with(COLLECTIONS_MARKER_PREFIX) {
            Some(ReloadKind::Collections)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::CreateKind;
    use std::path::Path;

    fn create(path: &str) -> Event {
        Event::new(EventKind::Create(CreateKind::File)).add_path(Path::new(path).to_path_buf())
    }

    #[test]
    fn classifies_foreign_settings_and_collections_markers() {
        assert_eq!(
            classify(&create("/data/.notify/settings@peer123"), "own123"),
            Some(ReloadKind::Settings)
        );
        assert_eq!(
            classify(&create("/data/.notify/collections@peer123"), "own123"),
            Some(ReloadKind::Collections)
        );
    }

    #[test]
    fn ignores_own_markers_removals_and_unrelated_files() {
        assert_eq!(
            classify(&create("/data/.notify/settings@own123"), "own123"),
            None
        );
        assert_eq!(
            classify(&create("/data/.notify/collections@own123"), "own123"),
            None
        );
        assert_eq!(classify(&create("/data/.notify/README"), "own123"), None);

        let removed = Event::new(EventKind::Remove(notify::event::RemoveKind::File))
            .add_path(PathBuf::from("/data/.notify/settings@peer123"));
        assert_eq!(classify(&removed, "own123"), None);
    }
}
