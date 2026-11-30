//! Application lifecycle: bootstrap order and the plugin entry point.
//!
//! Bootstrap mirrors PocketBase's sequence that matters for compatibility:
//! ensure data directory → open SQLite → apply PRAGMAs/bootstrap schema →
//! register plugins → fire the bootstrap hook. Later milestones append
//! collection cache reload, settings load and system migrations in the same
//! order as `core/base.go`.

use std::sync::{Arc, RwLock};

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ferrobase_db::Database;
use ferrobase_jobs::backup::BackupManager;
use ferrobase_jobs::cron::Scheduler;
use ferrobase_jobs::mailer::{Mailer, SendmailMailer, SmtpAuthMethod, SmtpConfig, SmtpMailer};
use ferrobase_realtime::Broker;
use ferrobase_schema::Collection;

use crate::config::Config;
use crate::cron::{self, CronRuntime};
use crate::error::{Error, Result};
use crate::hooks::Hook;
use crate::restore::{self, RestartHandler, RestoreOutcome};
use crate::settings::{Settings, SharedSettings};
use crate::store::ExpiringStore;
use crate::system::CollectionsCache;

/// Event fired once after bootstrap completes.
#[derive(Debug, Clone)]
pub struct BootstrapEvent {
    /// Timestamp of completion.
    pub at: DateTime<Utc>,
}

/// Event fired while the process shuts down.
#[derive(Debug, Clone)]
pub struct TerminateEvent {
    /// Timestamp of shutdown.
    pub at: DateTime<Utc>,
}

/// All app-level hooks.
#[derive(Default)]
pub struct AppHooks {
    /// Runs after the database and plugins are ready.
    pub on_bootstrap: Hook<BootstrapEvent>,
    /// Runs during graceful shutdown.
    pub on_terminate: Hook<TerminateEvent>,
}

/// Compile-time extension point.
///
/// Implement this trait in your own crate and register it with
/// [`App::use_plugin`]. Registration runs before the bootstrap hook, so a
/// plugin can bind hooks and add routes.
pub trait Plugin: Send + Sync {
    /// Stable plugin name used in logs and diagnostics.
    fn name(&self) -> &'static str;

    /// Called once during bootstrap.
    fn register(&self, _app: &mut App) -> Result<()> {
        Ok(())
    }
}

/// The Ferrobase application.
pub struct App {
    config: Config,
    db: Option<Database>,
    plugins: Vec<Arc<dyn Plugin>>,
    hooks: AppHooks,
    settings: Arc<ArcSwap<Settings>>,
    collections: Arc<CollectionsCache>,
    cron: Scheduler,
    backups: BackupManager,
    restart_handler: RwLock<Option<RestartHandler>>,
    realtime_broker: Arc<Broker>,
    store: ExpiringStore,
    mailer_override: RwLock<Option<Arc<dyn Mailer>>>,
    started_at: DateTime<Utc>,
}

impl App {
    /// Creates an unbootstrapped app.
    #[must_use]
    pub fn new(config: Config) -> Self {
        // The manager is shared by every backup endpoint and the automatic
        // backup cron so PocketBase's single `@activeBackup` guard is
        // process-wide. Per-request clones only change the app name used by
        // generated archive names.
        let backups = BackupManager::new(config.data_dir.clone());

        Self {
            config,
            db: None,
            plugins: Vec::new(),
            hooks: AppHooks::default(),
            settings: Arc::new(ArcSwap::from_pointee(Settings::default())),
            collections: Arc::new(CollectionsCache::new()),
            cron: Scheduler::new(),
            backups,
            restart_handler: RwLock::new(None),
            realtime_broker: Arc::new(Broker::new()),
            store: ExpiringStore::new(),
            mailer_override: RwLock::new(None),
            started_at: Utc::now(),
        }
    }

    /// Registers a compile-time plugin.
    pub fn use_plugin<P: Plugin + 'static>(&mut self, plugin: P) -> &mut Self {
        tracing::debug!(plugin = plugin.name(), "registering plugin");
        self.plugins.push(Arc::new(plugin));
        self
    }

    /// Bootstraps the app (idempotent).
    pub async fn bootstrap(&mut self) -> Result<()> {
        if self.db.is_some() {
            self.shutdown();
        }

        tokio::fs::create_dir_all(&self.config.data_dir).await?;

        let db_path = self.config.data_dir.join("data.db");
        let db = Database::open(db_path).await?;
        db.ping().await?;
        self.db = Some(db);

        crate::system::bootstrap(self.db()).await?;
        let collections = crate::system::load(self.db()).await?;
        self.collections.store(collections);

        let settings = Settings::load_or_create(self.db()).await?;
        self.settings.store(Arc::new(settings));

        // PocketBase removes `.pb_temp_to_delete` on every bootstrap
        // (`core/base.go`): it may hold the previous data directory left
        // behind by a restore, which is safe to delete only once the restored
        // database is open again.
        let temp_dir = self
            .config
            .data_dir
            .join(ferrobase_jobs::backup::TEMP_DIR_NAME);
        match tokio::fs::remove_dir_all(&temp_dir).await {
            Ok(()) => {
                tracing::debug!(path = %temp_dir.display(), "removed backup restore scratch directory")
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(path = %temp_dir.display(), error = %err, "failed to remove backup restore scratch directory")
            }
        }

        // Register PocketBase's internal jobs (DB optimize, MFA/OTP/logs
        // cleanup) and the conditional automatic backup job
        // (`settings.backups.cron`, absent by default). Registration never
        // starts the ticker: `serve` calls `start_cron` explicitly, keeping
        // unit-test bootstraps deterministic.
        let runtime = Arc::new(
            CronRuntime::new(
                self.db().clone(),
                Arc::clone(&self.settings),
                Arc::clone(&self.collections),
                &self.config.data_dir,
            )
            .with_activity(self.backups.activity().clone()),
        );
        cron::register_default_jobs(&self.cron, Arc::clone(&runtime))?;
        cron::register_autobackup_job(&self.cron, runtime);

        let plugins = self.plugins.clone();
        for plugin in &plugins {
            plugin.register(self)?;
        }

        let mut event = BootstrapEvent { at: Utc::now() };
        self.hooks.on_bootstrap.trigger(&mut event)?;

        let sqlite_version = self.db().sqlite_version().await?;
        tracing::info!(
            version = crate::VERSION,
            compat = crate::COMPAT_POCKETBASE_VERSION,
            data_dir = %self.config.data_dir.display(),
            sqlite = %sqlite_version,
            "Ferrobase bootstrapped"
        );
        Ok(())
    }

    /// Releases resources and fires the terminate hook.
    pub fn shutdown(&mut self) {
        self.cron.stop();
        let mut event = TerminateEvent { at: Utc::now() };
        if let Err(err) = self.hooks.on_terminate.trigger(&mut event) {
            tracing::warn!(error = %err, "terminate hook failed");
        }
        self.db = None;
    }

    /// Returns the configuration.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Returns the database handle, panicking if the app is not bootstrapped.
    #[must_use]
    pub fn db(&self) -> &Database {
        self.db
            .as_ref()
            .expect("app accessed before bootstrap completed")
    }

    /// Returns the database handle when bootstrapped.
    #[must_use]
    pub fn try_db(&self) -> Option<&Database> {
        self.db.as_ref()
    }

    /// Returns a snapshot of all collections.
    #[must_use]
    pub fn collections(&self) -> Arc<Vec<Collection>> {
        self.collections.all()
    }

    /// Finds a collection by name or id.
    #[must_use]
    pub fn collection(&self, name_or_id: &str) -> Option<Arc<Collection>> {
        self.collections.find(name_or_id)
    }

    /// Persists a collection and synchronizes its physical table.
    ///
    /// The in-memory collections cache is reloaded from the database right
    /// after the write. Callers that run several writes inside one
    /// [`ferrobase_db::TransactionScope`] must use
    /// [`App::save_collection_without_cache`] instead (and reload once the
    /// transaction commits), otherwise uncommitted rows would be published to
    /// `/api/collections` readers and survive a rollback.
    pub async fn save_collection(
        &self,
        collection: &mut Collection,
        old: Option<&Collection>,
    ) -> Result<()> {
        self.save_collection_without_cache(collection, old).await?;
        self.reload_collections().await?;
        Ok(())
    }

    /// Persists a collection **without** touching the in-memory cache.
    ///
    /// This is the cache-safe building block for multi-step writes: the caller
    /// owns the publication point and must call [`App::reload_collections`]
    /// after the surrounding transaction has committed (or rolled back).
    pub async fn save_collection_without_cache(
        &self,
        collection: &mut Collection,
        old: Option<&Collection>,
    ) -> Result<()> {
        crate::collections::save(self.db(), collection, old).await
    }

    /// Deletes a collection and its table.
    ///
    /// Like [`App::save_collection`], the cache is reloaded immediately; use
    /// [`App::delete_collection_without_cache`] inside a transaction scope.
    pub async fn delete_collection(&self, collection: &Collection) -> Result<()> {
        self.delete_collection_without_cache(collection).await?;
        self.reload_collections().await?;
        Ok(())
    }

    /// Deletes a collection **without** touching the in-memory cache.
    ///
    /// The caller must reload the cache after the surrounding transaction has
    /// committed or rolled back.
    pub async fn delete_collection_without_cache(&self, collection: &Collection) -> Result<()> {
        crate::collections::delete(self.db(), collection).await
    }

    /// Truncates a collection table.
    pub async fn truncate_collection(&self, collection: &Collection) -> Result<usize> {
        crate::collections::truncate(self.db(), collection).await
    }

    /// Reloads the collection cache from `_collections`.
    pub async fn reload_collections(&self) -> Result<Arc<Vec<Collection>>> {
        let collections = crate::system::load(self.db()).await?;
        self.collections.store(collections);
        Ok(self.collections.all())
    }

    /// Returns the realtime broker.
    #[must_use]
    pub fn realtime_broker(&self) -> Arc<Broker> {
        Arc::clone(&self.realtime_broker)
    }

    /// Returns the process-wide in-memory key store.
    ///
    /// Mirrors PocketBase's `app.Store()`. The auth email handlers keep their
    /// two minute resend keys here; entries are never persisted and are gone
    /// after a restart, like Go.
    #[must_use]
    pub fn store(&self) -> &ExpiringStore {
        &self.store
    }

    /// Returns a snapshot of the current settings.
    #[must_use]
    pub fn settings(&self) -> SharedSettings {
        self.settings.load_full()
    }

    /// Reloads settings from `_params`, creating defaults when missing.
    pub async fn reload_settings(&self) -> Result<SharedSettings> {
        let settings = Arc::new(Settings::load_or_create(self.db()).await?);
        self.settings.store(Arc::clone(&settings));
        self.sync_autobackup_job();
        Ok(settings)
    }

    /// Persists settings and updates the in-memory snapshot.
    ///
    /// Saving also re-synchronizes `__pbAutoBackup__` with
    /// `settings.backups.cron`, so a `PATCH /api/settings` changes the backup
    /// schedule without a restart (PocketBase's `OnSettingsReload` hook).
    pub async fn save_settings(&self, settings: Settings) -> Result<()> {
        // PocketBase validates the model in `App.Save`; the API layer checks
        // `Settings::validate` first so it can return field-level errors.
        settings
            .validate()
            .map_err(|error| Error::Settings(error.to_string()))?;
        settings.save(self.db()).await?;
        self.settings.store(Arc::new(settings));
        self.sync_autobackup_job();
        Ok(())
    }

    /// Returns the process-wide backup manager.
    ///
    /// Clones share the single-active-operation slot
    /// ([`BackupManager::activity`]); override the app name per request with
    /// `with_app_name` so generated archives follow `settings.meta.appName`.
    #[must_use]
    pub fn backups(&self) -> &BackupManager {
        &self.backups
    }

    /// Prevents the process from touching the data directory any more.
    ///
    /// Stops the cron ticker and closes the SQLite writer/read pool. Called by
    /// the live restore before the `pb_data` swap; after it returns the app can
    /// only be restarted, not used.
    pub async fn quiesce_for_restore(&self) {
        self.cron.stop();
        if let Some(db) = self.try_db() {
            db.close().await;
        }
    }

    /// Replaces the process-restart step used after a live restore.
    ///
    /// Tests use this to observe a restore without replacing the test process;
    /// production should keep the default (re-exec the server binary).
    pub fn set_restart_handler(&self, handler: RestartHandler) {
        *self
            .restart_handler
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handler);
    }

    /// Restores the default re-exec restart step.
    pub fn clear_restart_handler(&self) {
        *self
            .restart_handler
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Runs the configured restart step after a live restore.
    ///
    /// The default implementation logs the outcome and re-executes the current
    /// binary; a custom [`RestartHandler`] may return instead.
    pub fn restart_after_restore(&self, outcome: &RestoreOutcome) {
        let handler = self
            .restart_handler
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        match handler {
            Some(handler) => handler(outcome),
            None => restore::default_restart(outcome),
        }
    }

    /// Applies the current `settings.backups.cron` to the scheduler.
    ///
    /// No-op before bootstrap (no database to back up); the bootstrap path
    /// registers the job itself once the initial settings are loaded.
    fn sync_autobackup_job(&self) {
        let Some(db) = self.try_db() else {
            return;
        };
        let runtime = Arc::new(
            CronRuntime::new(
                db.clone(),
                Arc::clone(&self.settings),
                Arc::clone(&self.collections),
                &self.config.data_dir,
            )
            .with_activity(self.backups.activity().clone()),
        );
        cron::register_autobackup_job(&self.cron, runtime);
    }

    /// Returns the cron scheduler shared by `/api/crons` and plugins.
    ///
    /// Bootstrap registers PocketBase's four default jobs plus the conditional
    /// automatic backup job; the ticker is started only by [`App::start_cron`]
    /// (`serve`).
    #[must_use]
    pub fn cron(&self) -> &Scheduler {
        &self.cron
    }

    /// Starts the cron ticker on the current tokio runtime.
    ///
    /// Returns [`Error::Jobs`] wrapping [`ferrobase_jobs::JobsError::NoRuntime`]
    /// when called outside a runtime. Calling it while already running restarts
    /// the ticker, matching PocketBase's `Cron.Start`.
    pub fn start_cron(&self) -> Result<()> {
        self.cron.start().map_err(Error::from)
    }

    /// Stops the cron ticker (no-op when it is not running).
    pub fn stop_cron(&self) {
        self.cron.stop();
    }

    /// Returns the configured mail transport.
    /// Mirrors PocketBase's `App.NewMailClient`: SMTP when
    /// `settings.smtp.enabled` is true, otherwise the local `sendmail`
    /// fallback. Construction never opens a connection; I/O happens in
    /// [`Mailer::send`].
    #[must_use]
    pub fn mailer(&self) -> Arc<dyn Mailer> {
        if let Some(mailer) = self
            .mailer_override
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            return Arc::clone(mailer);
        }

        let settings = self.settings();
        if settings.smtp.enabled {
            Arc::new(SmtpMailer::new(SmtpConfig {
                enabled: true,
                host: settings.smtp.host.clone(),
                port: settings.smtp.port,
                username: settings.smtp.username.clone(),
                password: settings.smtp.password.clone(),
                tls: settings.smtp.tls,
                local_name: (!settings.smtp.local_name.is_empty())
                    .then(|| settings.smtp.local_name.clone()),
                auth_method: SmtpAuthMethod::from_name(&settings.smtp.auth_method),
            }))
        } else {
            Arc::new(SendmailMailer::new())
        }
    }

    /// Replaces the mail transport (tests, plugins and offline development).
    ///
    /// The override survives settings saves; call
    /// [`App::clear_mailer_override`] to restore the settings-derived
    /// transport.
    pub fn set_mailer_override(&self, mailer: Arc<dyn Mailer>) {
        *self
            .mailer_override
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(mailer);
    }

    /// Removes a previously installed transport override.
    pub fn clear_mailer_override(&self) {
        *self
            .mailer_override
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Returns the hooks registry.
    #[must_use]
    pub fn hooks(&self) -> &AppHooks {
        &self.hooks
    }

    /// Returns the mutable hooks registry.
    pub fn hooks_mut(&mut self) -> &mut AppHooks {
        &mut self.hooks
    }

    /// Time when the app object was created.
    #[must_use]
    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }

    /// Current uptime in seconds.
    #[must_use]
    pub fn uptime_seconds(&self) -> i64 {
        (Utc::now() - self.started_at).num_seconds().max(0)
    }

    /// Returns a bootstrap error for code paths that require a plugin.
    pub fn unsupported(feature: &'static str) -> Error {
        Error::NotImplemented(feature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use ferrobase_jobs::mailer::MemoryMailer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingPlugin {
        calls: Arc<AtomicUsize>,
    }

    impl Plugin for CountingPlugin {
        fn name(&self) -> &'static str {
            "counting"
        }

        fn register(&self, _app: &mut App) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn bootstrap_creates_data_dir_and_runs_plugins_once() {
        let dir = std::env::temp_dir().join(format!("ferrobase-core-test-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);

        let calls = Arc::new(AtomicUsize::new(0));
        let mut app = App::new(config);
        app.use_plugin(CountingPlugin {
            calls: Arc::clone(&calls),
        });

        app.bootstrap().await.expect("bootstrap");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(dir.join("data.db").exists());
        assert!(app.try_db().is_some());
        assert_eq!(app.settings().meta.app_name, "Acme");
        assert_eq!(app.collections().len(), 6);
        assert!(app.collection("_superusers").is_some());

        // Mail transport follows settings (sendmail is Go's disabled fallback)
        // and can be overridden for tests.
        assert_eq!(app.mailer().name(), "sendmail");
        app.set_mailer_override(Arc::new(MemoryMailer::new()));
        assert_eq!(app.mailer().name(), "memory");
        app.clear_mailer_override();

        let mut settings = app.settings().as_ref().clone();
        settings.smtp.enabled = true;
        app.save_settings(settings).await.expect("save settings");
        assert_eq!(app.mailer().name(), "smtp");

        app.shutdown();
        assert!(app.try_db().is_none());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
