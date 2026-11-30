//! PocketBase's built-in cron jobs and their runtime glue.
//!
//! `core/base.go`, `core/mfa_model.go`, `core/otp_model.go` and the settings
//! hooks register four internal jobs on every PocketBase instance:
//!
//! | id | expression | behavior |
//! | --- | --- | --- |
//! | `__pbDBOptimize__` | `0 0 * * *` | WAL checkpoint + `PRAGMA optimize` |
//! | `__pbMFACleanup__` | `0 * * * *` | delete expired `_mfas` rows |
//! | `__pbOTPCleanup__` | `0 * * * *` | delete expired `_otps` rows |
//! | `__pbLogsCleanup__` | `0 */6 * * *` | apply `Settings.Logs` retention |
//!
//! A fifth, *conditional* job mirrors `registerAutobackupHooks` in
//! `core/backup.go`: `__pbAutoBackup__` is registered with
//! `Settings.Backups.Cron` (the default is empty, so the job is absent on a
//! fresh install) and removed again when the expression is cleared. It creates
//! an `@auto_pb_backup_<snake_app>_<UTC yyyymmddHHMMSS>.zip` archive and then
//! applies `Settings.Backups.CronMaxKeep` (`0` = unlimited) to the generated
//! backups, newest first.
//!
//! [`CronRuntime`] owns the handles a job body needs ([`Database`], the shared
//! settings snapshot, the collection cache and the auxiliary database path).
//! [`register_default_jobs`] installs the four unconditional jobs into an
//! existing [`Scheduler`] and [`register_autobackup_job`] synchronizes the
//! conditional one; neither starts the ticker. Starting is an explicit app/CLI
//! decision so unit-test bootstraps stay deterministic.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use chrono::Utc;
use ferrobase_db::Database;
use ferrobase_jobs::JobsError;
use ferrobase_jobs::backup::{AUTO_BACKUP_NAME_PREFIX, BackupActivity, BackupManager};
use ferrobase_jobs::cleanup::{self, ExpiringCollection};
use ferrobase_jobs::cron::Scheduler;
use ferrobase_jobs::logs::{LogStore, RetentionPolicy};
use ferrobase_schema::CollectionType;

use crate::error::Result;
use crate::settings::Settings;
use crate::system::CollectionsCache;

/// Job id of the periodic SQLite optimize job (`0 0 * * *`).
pub const DB_OPTIMIZE_JOB: &str = "__pbDBOptimize__";
/// Cron expression of [`DB_OPTIMIZE_JOB`].
pub const DB_OPTIMIZE_EXPRESSION: &str = "0 0 * * *";

/// Job id of the hourly MFA cleanup job (`0 * * * *`).
pub const MFA_CLEANUP_JOB: &str = "__pbMFACleanup__";
/// Cron expression of [`MFA_CLEANUP_JOB`].
pub const MFA_CLEANUP_EXPRESSION: &str = "0 * * * *";

/// Job id of the hourly OTP cleanup job (`0 * * * *`).
pub const OTP_CLEANUP_JOB: &str = "__pbOTPCleanup__";
/// Cron expression of [`OTP_CLEANUP_JOB`].
pub const OTP_CLEANUP_EXPRESSION: &str = "0 * * * *";

/// Job id of the six-hourly log retention job (`0 */6 * * *`).
pub const LOGS_CLEANUP_JOB: &str = "__pbLogsCleanup__";
/// Cron expression of [`LOGS_CLEANUP_JOB`].
pub const LOGS_CLEANUP_EXPRESSION: &str = "0 */6 * * *";

/// Job id of the conditional automatic backup job (`settings.backups.cron`).
///
/// PocketBase's `core/backup.go` uses this exact id; the job only exists while
/// the configured expression is non-empty.
pub const AUTO_BACKUP_JOB: &str = "__pbAutoBackup__";

/// The ids/expressions of PocketBase's default jobs, in registration order.
pub const DEFAULT_JOBS: [(&str, &str); 4] = [
    (DB_OPTIMIZE_JOB, DB_OPTIMIZE_EXPRESSION),
    (MFA_CLEANUP_JOB, MFA_CLEANUP_EXPRESSION),
    (OTP_CLEANUP_JOB, OTP_CLEANUP_EXPRESSION),
    (LOGS_CLEANUP_JOB, LOGS_CLEANUP_EXPRESSION),
];

/// SQL PocketBase's `__pbDBOptimize__` runs on the main and auxiliary DBs.
const OPTIMIZE_SQL: &str = "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;";

/// Runtime state captured by the default cron job bodies.
///
/// All fields are cheap, shared handles: the app keeps ownership and the
/// scheduler only extends their lifetime until it is dropped.
pub struct CronRuntime {
    db: Database,
    settings: Arc<ArcSwap<Settings>>,
    collections: Arc<CollectionsCache>,
    data_dir: PathBuf,
    auxiliary_path: PathBuf,
    backup_activity: BackupActivity,
}

impl CronRuntime {
    /// Creates the runtime for `data_dir`'s `auxiliary.db`.
    pub fn new(
        db: Database,
        settings: Arc<ArcSwap<Settings>>,
        collections: Arc<CollectionsCache>,
        data_dir: &Path,
    ) -> Self {
        Self {
            db,
            settings,
            collections,
            data_dir: data_dir.to_path_buf(),
            auxiliary_path: data_dir.join("auxiliary.db"),
            backup_activity: BackupActivity::new(),
        }
    }

    /// Shares the process-wide backup/restore slot with the API.
    ///
    /// With a shared [`BackupActivity`], an automatic backup and a manual
    /// create/restore cannot run at the same time (PocketBase's
    /// `@activeBackup` store key).
    #[must_use]
    pub fn with_activity(mut self, activity: BackupActivity) -> Self {
        self.backup_activity = activity;
        self
    }

    /// Path of the auxiliary database holding `_logs`.
    #[must_use]
    pub fn auxiliary_path(&self) -> &Path {
        &self.auxiliary_path
    }

    /// Builds a [`BackupManager`] from the *current* settings snapshot.
    ///
    /// PocketBase reads `Settings().Meta.AppName` and
    /// `Settings().Backups.S3` at backup time, so a rename or an S3 toggle
    /// applies to the next run without re-registering the job. The manager
    /// shares the process-wide backup activity slot.
    fn backup_manager(&self) -> Result<BackupManager> {
        let settings = self.settings.load_full();
        crate::backup::backups_manager(&self.data_dir, &settings)
            .map(|manager| manager.with_activity(self.backup_activity.clone()))
            .map_err(crate::Error::Jobs)
    }

    /// `__pbAutoBackup__`: creates one `@auto_pb_backup_*` archive and then
    /// enforces `Settings.Backups.CronMaxKeep`.
    ///
    /// Failures are logged and swallowed (the scheduler's fire-and-forget
    /// contract must never surface a panic); retention still runs after a
    /// failed creation, matching `core/backup.go`.
    async fn run_auto_backup(&self) {
        let manager = match self.backup_manager() {
            Ok(manager) => manager,
            Err(error) => {
                // PocketBase logs "Failed to initialize the backup filesystem"
                // and skips both the create and the retention step.
                tracing::error!(%error, "Failed to initialize the backup filesystem");
                return;
            }
        };
        let name = manager.generate_backup_name(AUTO_BACKUP_NAME_PREFIX);
        let aux_path = self.auxiliary_path.clone();

        let created = self
            .db
            // The automatic backup's `VACUUM INTO` is intentionally outside
            // the `--queryTimeout` budget, like Go's unbounded Execute().
            .with_conn_unbounded(|connection| {
                // The logs DB is optional (it only exists once a log was
                // written); VACUUM INTO it when present like PocketBase does.
                let aux = aux_path
                    .is_file()
                    .then(|| rusqlite::Connection::open(&aux_path).ok())
                    .flatten();
                manager
                    .create_with_snapshot(Some(&name), connection, aux.as_ref())
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
            })
            .await;

        match created {
            Ok(info) => {
                tracing::debug!(name = %info.key, size = info.size, "automatic backup created");
            }
            Err(error) => {
                tracing::error!(%error, name, "Failed to create automatic backup");
            }
        }

        let max_keep = self.settings.load_full().backups.cron_max_keep as usize;
        if max_keep == 0 {
            return; // no explicit limit
        }

        match manager.prune_auto_backups(max_keep) {
            Ok(deleted) if !deleted.is_empty() => {
                tracing::info!(deleted = deleted.len(), "old automatic backups removed");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(%error, "Failed to remove old automatic backups");
            }
        }
    }

    /// One cleanup target per auth collection using the OTP lifetime.
    fn otp_targets(&self) -> Vec<ExpiringCollection> {
        self.session_targets(|options| options.otp.duration)
    }

    /// One cleanup target per auth collection using the MFA lifetime.
    fn mfa_targets(&self) -> Vec<ExpiringCollection> {
        self.session_targets(|options| options.mfa.duration)
    }

    fn session_targets(
        &self,
        duration: impl Fn(&ferrobase_schema::AuthOptions) -> i64,
    ) -> Vec<ExpiringCollection> {
        self.collections
            .all()
            .iter()
            .filter(|collection| matches!(collection.collection_type, CollectionType::Auth))
            .filter_map(|collection| {
                collection.options.as_auth().ok().map(|options| {
                    ExpiringCollection::new(collection.id.clone(), duration(options))
                })
            })
            .collect()
    }

    /// `__pbOTPCleanup__`: deletes expired `_otps` rows.
    async fn cleanup_otps(&self) {
        let targets = self.otp_targets();
        if targets.is_empty() {
            return;
        }

        let now = Utc::now();
        let deleted = self
            .db
            .with_write(move |connection| {
                cleanup::delete_expired_otps(connection, &targets, now).map_err(sqlite_error)
            })
            .await;

        match deleted {
            Ok(deleted) => {
                tracing::debug!(deleted, "expired OTP sessions cleaned up");
            }
            Err(error) => {
                tracing::warn!(%error, "Failed to delete expired OTP sessions");
            }
        }
    }

    /// `__pbMFACleanup__`: deletes expired `_mfas` rows.
    async fn cleanup_mfas(&self) {
        let targets = self.mfa_targets();
        if targets.is_empty() {
            return;
        }

        let now = Utc::now();
        let deleted = self
            .db
            .with_write(move |connection| {
                cleanup::delete_expired_mfas(connection, &targets, now).map_err(sqlite_error)
            })
            .await;

        match deleted {
            Ok(deleted) => {
                tracing::debug!(deleted, "expired MFA sessions cleaned up");
            }
            Err(error) => {
                tracing::warn!(%error, "Failed to delete expired MFA sessions");
            }
        }
    }

    /// `__pbLogsCleanup__`: applies `Settings.Logs.MaxDays` / `MinLevel`.
    async fn cleanup_logs(&self) {
        let logs = self.settings.load_full().logs.clone();
        // `LogsConfig` stores Go `int` values (64-bit); the store API keeps the
        // narrow `i32` level type used by the filter helpers.
        let min_level = i32::try_from(logs.min_level).unwrap_or(if logs.min_level < 0 {
            i32::MIN
        } else {
            i32::MAX
        });
        let policy = RetentionPolicy {
            max_days: logs.max_days,
            min_level: Some(min_level),
            max_rows: None,
        };
        let path = self.auxiliary_path.clone();

        let deleted = tokio::task::spawn_blocking(move || {
            let connection = rusqlite::Connection::open(&path)?;
            let store = LogStore::new(&connection);
            store.ensure_schema()?;
            store.cleanup(&policy, Utc::now())
        })
        .await;

        match deleted {
            Ok(Ok(deleted)) => {
                tracing::debug!(deleted, "old logs cleaned up");
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "Failed to delete old logs");
            }
            Err(error) => {
                tracing::warn!(%error, "Failed to delete old logs");
            }
        }
    }

    /// `__pbDBOptimize__`: checkpoint and optimize the main and auxiliary DBs.
    async fn optimize_databases(&self) {
        if let Err(error) = self
            .db
            .with_write(|connection| connection.execute_batch(OPTIMIZE_SQL))
            .await
        {
            tracing::warn!(
                %error,
                "Failed to run periodic PRAGMA optimize for the main DB"
            );
        }

        let path = self.auxiliary_path.clone();
        let optimized = tokio::task::spawn_blocking(move || -> rusqlite::Result<()> {
            let connection = rusqlite::Connection::open(&path)?;
            connection.execute_batch(OPTIMIZE_SQL)
        })
        .await;

        match optimized {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    %error,
                    "Failed to run periodic PRAGMA optimize for the auxiliary DB"
                );
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Failed to run periodic PRAGMA optimize for the auxiliary DB"
                );
            }
        }
    }
}

/// Registers PocketBase's four default jobs on `scheduler`.
///
/// The scheduler is not started here: callers start it explicitly (`serve`).
pub(crate) fn register_default_jobs(
    scheduler: &Scheduler,
    runtime: Arc<CronRuntime>,
) -> Result<()> {
    let state = Arc::clone(&runtime);
    scheduler.add(DB_OPTIMIZE_JOB, DB_OPTIMIZE_EXPRESSION, move || {
        let state = Arc::clone(&state);
        async move { state.optimize_databases().await }
    })?;

    let state = Arc::clone(&runtime);
    scheduler.add(MFA_CLEANUP_JOB, MFA_CLEANUP_EXPRESSION, move || {
        let state = Arc::clone(&state);
        async move { state.cleanup_mfas().await }
    })?;

    let state = Arc::clone(&runtime);
    scheduler.add(OTP_CLEANUP_JOB, OTP_CLEANUP_EXPRESSION, move || {
        let state = Arc::clone(&state);
        async move { state.cleanup_otps().await }
    })?;

    let state = Arc::clone(&runtime);
    scheduler.add(LOGS_CLEANUP_JOB, LOGS_CLEANUP_EXPRESSION, move || {
        let state = Arc::clone(&state);
        async move { state.cleanup_logs().await }
    })?;

    Ok(())
}

/// Synchronizes the conditional `__pbAutoBackup__` job with
/// `Settings.Backups.Cron`.
///
/// PocketBase's `loadJob` removes the job for an empty expression and calls
/// `Cron.Add` otherwise (which replaces the existing job, moving it to the end
/// of the `/api/crons` list). An invalid expression is logged and leaves the
/// previously registered job untouched, because `Cron.Add` parses before it
/// removes; this function has the same behavior.
///
/// The job body re-reads the settings snapshot, so `CronMaxKeep` and
/// `Meta.AppName` changes apply without re-registering it. Registration never
/// starts the ticker.
pub(crate) fn register_autobackup_job(scheduler: &Scheduler, runtime: Arc<CronRuntime>) {
    let expression = runtime.settings.load_full().backups.cron.clone();

    if expression.is_empty() {
        scheduler.remove(AUTO_BACKUP_JOB);
        return;
    }

    let state = Arc::clone(&runtime);
    if let Err(error) = scheduler.add(AUTO_BACKUP_JOB, &expression, move || {
        let state = Arc::clone(&state);
        async move { state.run_auto_backup().await }
    }) {
        tracing::warn!(
            %error,
            expression = %expression,
            "Failed to register the automatic backup cron job"
        );
    }
}

/// Maps a jobs error onto the rusqlite error slot of [`Database::with_write`].
fn sqlite_error(error: JobsError) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use chrono::DateTime;
    use ferrobase_jobs::datetime::format_datetime;
    use ferrobase_jobs::logs::{LogEntry, LogLevel};
    use rusqlite::params;

    use crate::app::App;
    use crate::config::Config;
    use crate::error::Error;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "ferrobase-core-cron-{label}-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    async fn test_app(label: &str) -> (App, PathBuf) {
        let dir = temp_dir(label);
        let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        (app, dir)
    }

    fn created_ago(seconds: i64) -> DateTime<Utc> {
        Utc::now() - chrono::Duration::seconds(seconds)
    }

    async fn seed_otp(app: &App, id: &str, collection_ref: &str, created: DateTime<Utc>) {
        seed_session(app, "insert into `_otps` (`id`, `collectionRef`, `recordRef`, `password`, `sentTo`, `created`, `updated`) values (?1, ?2, 'r1', '', '', ?3, ?3)", id, collection_ref, created).await;
    }

    async fn seed_mfa(app: &App, id: &str, collection_ref: &str, created: DateTime<Utc>) {
        seed_session(app, "insert into `_mfas` (`id`, `collectionRef`, `recordRef`, `method`, `created`, `updated`) values (?1, ?2, 'r1', 'password', ?3, ?3)", id, collection_ref, created).await;
    }

    async fn seed_session(
        app: &App,
        sql: &'static str,
        id: &str,
        collection_ref: &str,
        created: DateTime<Utc>,
    ) {
        let id = id.to_owned();
        let collection_ref = collection_ref.to_owned();
        let timestamp = format_datetime(&created);
        app.db()
            .with_write(move |connection| {
                connection.execute(sql, params![id, collection_ref, timestamp])?;
                Ok(())
            })
            .await
            .expect("seed session");
    }

    async fn session_ids(app: &App, table: &str) -> Vec<String> {
        app.db()
            .with_conn(move |connection| {
                let mut statement =
                    connection.prepare(&format!("select `id` from `{table}` order by `id`"))?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                rows.collect()
            })
            .await
            .expect("list sessions")
    }

    async fn run_job(app: &App, id: &str) {
        let job = app.cron().get(id).expect("registered job");
        job.run().await;
    }

    #[tokio::test]
    async fn bootstrap_registers_pocketbase_default_jobs_without_starting() {
        let (app, dir) = test_app("defaults").await;

        let summaries = app.cron().job_summaries();
        let ids: Vec<&str> = summaries
            .iter()
            .map(|summary| summary.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                DB_OPTIMIZE_JOB,
                MFA_CLEANUP_JOB,
                OTP_CLEANUP_JOB,
                LOGS_CLEANUP_JOB,
            ]
        );
        let expressions: Vec<&str> = summaries
            .iter()
            .map(|summary| summary.expression.as_str())
            .collect();
        assert_eq!(
            expressions,
            vec![
                DB_OPTIMIZE_EXPRESSION,
                MFA_CLEANUP_EXPRESSION,
                OTP_CLEANUP_EXPRESSION,
                LOGS_CLEANUP_EXPRESSION,
            ]
        );
        assert_eq!(summaries.len(), 4);

        // Bootstrap only registers; the ticker starts on an explicit request.
        assert!(!app.cron().has_started());

        app.stop_cron();
        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn otp_cleanup_deletes_only_expired_rows_of_auth_collections() {
        let (app, dir) = test_app("otp").await;
        let users = app.collection("users").expect("users").id.clone();

        // PocketBase's default OTP lifetime is 180 seconds.
        seed_otp(&app, "expired", &users, created_ago(60 * 60)).await;
        seed_otp(&app, "fresh", &users, created_ago(30)).await;
        seed_otp(
            &app,
            "foreign",
            "not-an-auth-collection",
            created_ago(60 * 60),
        )
        .await;

        run_job(&app, OTP_CLEANUP_JOB).await;

        assert_eq!(session_ids(&app, "_otps").await, vec!["foreign", "fresh"]);

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn mfa_cleanup_deletes_only_expired_rows_of_auth_collections() {
        let (app, dir) = test_app("mfa").await;
        let users = app.collection("users").expect("users").id.clone();

        // PocketBase's default MFA lifetime is 600 seconds.
        seed_mfa(&app, "expired", &users, created_ago(60 * 60)).await;
        seed_mfa(&app, "fresh", &users, created_ago(30)).await;
        seed_mfa(
            &app,
            "foreign",
            "not-an-auth-collection",
            created_ago(60 * 60),
        )
        .await;

        run_job(&app, MFA_CLEANUP_JOB).await;

        assert_eq!(session_ids(&app, "_mfas").await, vec!["foreign", "fresh"]);

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn logs_cleanup_applies_max_days_and_min_level() {
        let (app, dir) = test_app("logs").await;

        let aux_path = dir.join("auxiliary.db");
        {
            let connection = rusqlite::Connection::open(&aux_path).expect("aux db");
            let store = LogStore::new(&connection);
            store.ensure_schema().expect("logs schema");
            let entries = [
                LogEntry::new(LogLevel::Error, "old error").with_created(created_ago(10 * 86_400)),
                LogEntry::new(LogLevel::Info, "fresh info").with_created(created_ago(60)),
                LogEntry::new(LogLevel::Warn, "fresh warn").with_created(created_ago(30)),
            ];
            store.insert_batch(&entries).expect("seed logs");
        }

        let mut settings = (*app.settings()).clone();
        settings.logs.max_days = 5;
        settings.logs.min_level = 4;
        app.save_settings(settings).await.expect("save settings");

        run_job(&app, LOGS_CLEANUP_JOB).await;

        let connection = rusqlite::Connection::open(&aux_path).expect("aux db");
        let store = LogStore::new(&connection);
        let remaining = store.list(&Default::default()).expect("list logs");
        assert_eq!(
            remaining
                .iter()
                .map(|entry| entry.message.as_str())
                .collect::<Vec<_>>(),
            vec!["fresh warn"]
        );

        drop(connection);
        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn all_default_jobs_run_without_sessions_or_logs() {
        let (app, dir) = test_app("noop").await;

        run_job(&app, DB_OPTIMIZE_JOB).await;
        run_job(&app, MFA_CLEANUP_JOB).await;
        run_job(&app, OTP_CLEANUP_JOB).await;
        run_job(&app, LOGS_CLEANUP_JOB).await;

        assert_eq!(session_ids(&app, "_otps").await, Vec::<String>::new());
        assert_eq!(session_ids(&app, "_mfas").await, Vec::<String>::new());

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn scheduler_starts_only_when_explicitly_enabled() {
        let (app, dir) = test_app("explicit").await;
        assert!(!app.cron().has_started());

        app.start_cron().expect("start scheduler");
        assert!(app.cron().has_started());

        app.stop_cron();
        assert!(!app.cron().has_started());

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn start_cron_without_runtime_is_rejected() {
        let dir = temp_dir("no-runtime");
        let app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));

        assert!(!app.cron().has_started());
        assert!(matches!(
            app.start_cron(),
            Err(Error::Jobs(JobsError::NoRuntime))
        ));
        app.stop_cron();
        assert!(!app.cron().has_started());
    }

    async fn configure_backups(app: &App, cron: &str, max_keep: i64) {
        let mut settings = (*app.settings()).clone();
        settings.backups.cron = cron.to_owned();
        settings.backups.cron_max_keep = max_keep;
        app.save_settings(settings)
            .await
            .expect("save backup settings");
    }

    fn auto_backup_keys(dir: &Path) -> Vec<String> {
        BackupManager::new(dir)
            .list_with_prefix(AUTO_BACKUP_NAME_PREFIX)
            .expect("list auto backups")
            .into_iter()
            .map(|info| info.key)
            .collect()
    }

    fn seed_auto_backup(dir: &Path, index: usize) -> String {
        let key = format!("{AUTO_BACKUP_NAME_PREFIX}acme_2026010100{index:04}.zip");
        BackupManager::new(dir)
            .create(Some(&key))
            .expect("seed auto backup");
        key
    }

    #[tokio::test]
    async fn autobackup_job_is_absent_by_default_and_added_when_configured() {
        let (app, dir) = test_app("autobackup-register").await;

        // PocketBase's default `settings.backups.cron` is empty, so a fresh
        // install only exposes the four unconditional jobs.
        assert!(app.cron().get(AUTO_BACKUP_JOB).is_none());
        assert_eq!(app.cron().job_summaries().len(), 4);

        configure_backups(&app, "*/5 * * * *", 3).await;

        let job = app.cron().get(AUTO_BACKUP_JOB).expect("autobackup job");
        assert_eq!(job.expression(), "*/5 * * * *");
        assert_eq!(job.id(), AUTO_BACKUP_JOB);
        assert_eq!(app.cron().total(), 5);

        // Internal `__pb*` jobs sort last in `/api/crons` order, and the
        // autobackup job was registered after the four defaults.
        let summaries = app.cron().job_summaries();
        assert_eq!(summaries.len(), 5);
        assert_eq!(summaries[4].id, AUTO_BACKUP_JOB);
        assert_eq!(summaries[4].expression, "*/5 * * * *");

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn bootstrap_registers_a_persisted_autobackup_cron() {
        let (app, dir) = test_app("autobackup-bootstrap").await;
        configure_backups(&app, "0 2 * * *", 3).await;
        drop(app);

        let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut restarted = App::new(config);
        restarted.bootstrap().await.expect("rebootstrap");

        let job = restarted
            .cron()
            .get(AUTO_BACKUP_JOB)
            .expect("autobackup job after bootstrap");
        assert_eq!(job.expression(), "0 2 * * *");

        drop(restarted);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn autobackup_job_creates_an_auto_backup_with_pocketbase_name() {
        let (app, dir) = test_app("autobackup-create").await;
        configure_backups(&app, "0 * * * *", 3).await;

        run_job(&app, AUTO_BACKUP_JOB).await;

        let keys = auto_backup_keys(&dir);
        assert_eq!(keys.len(), 1);

        // `@auto_pb_backup_<snake(appName)>_<UTC yyyymmddHHMMSS>.zip`
        let prefix = format!("{AUTO_BACKUP_NAME_PREFIX}acme_");
        let key = &keys[0];
        assert!(key.starts_with(&prefix), "unexpected name: {key}");
        assert!(key.ends_with(".zip"), "unexpected name: {key}");
        let stamp = &key[prefix.len()..key.len() - ".zip".len()];
        assert_eq!(stamp.len(), 14, "unexpected timestamp: {stamp}");
        assert!(
            stamp.chars().all(|c| c.is_ascii_digit()),
            "unexpected timestamp: {stamp}"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn autobackup_retention_deletes_oldest_beyond_max_keep() {
        let (app, dir) = test_app("autobackup-retention").await;
        configure_backups(&app, "0 * * * *", 2).await;

        let seeded: Vec<String> = (0..4).map(|i| seed_auto_backup(&dir, i)).collect();
        assert_eq!(auto_backup_keys(&dir).len(), 4);

        run_job(&app, AUTO_BACKUP_JOB).await;

        // One fresh backup + the newest seeded one; the three oldest seeded
        // files are removed.
        let keys = auto_backup_keys(&dir);
        assert_eq!(keys.len(), 2, "remaining backups: {keys:?}");
        assert!(keys.contains(&seeded[3]));
        let fresh = keys
            .iter()
            .find(|key| !seeded.contains(key))
            .expect("freshly created backup");
        assert!(fresh.starts_with(&format!("{AUTO_BACKUP_NAME_PREFIX}acme_")));

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn autobackup_retention_zero_means_unlimited() {
        let (app, dir) = test_app("autobackup-unlimited").await;

        // Go rejects `cronMaxKeep=0` while a cron expression is set
        // (`validation_required`), so the API can never store this state.
        let mut rejected = (*app.settings()).clone();
        rejected.backups.cron = "0 * * * *".to_owned();
        rejected.backups.cron_max_keep = 0;
        assert!(app.save_settings(rejected).await.is_err());

        // An operator can still restore/patch such a `_params` row by hand;
        // `ReloadSettings` does not re-validate, and the backup job then keeps
        // every archive (PocketBase: `if maxKeep > 0 { prune }`).
        let mut settings = (*app.settings()).clone();
        settings.backups.cron = "0 * * * *".to_owned();
        settings.backups.cron_max_keep = 0;
        settings
            .save(app.db(), &crate::SettingsEncryption::default())
            .await
            .unwrap();
        app.reload_settings().await.unwrap();

        let seeded: Vec<String> = (0..4).map(|i| seed_auto_backup(&dir, i)).collect();
        run_job(&app, AUTO_BACKUP_JOB).await;

        let keys = auto_backup_keys(&dir);
        assert_eq!(keys.len(), 5, "remaining backups: {keys:?}");
        for key in &seeded {
            assert!(keys.contains(key), "missing {key}");
        }

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn invalid_cron_keeps_the_previous_autobackup_schedule() {
        let (app, dir) = test_app("autobackup-invalid").await;
        configure_backups(&app, "0 * * * *", 3).await;

        // `App::save_settings` validates the cron like Go's `App.Save`, so a
        // bad expression never reaches the scheduler and must not drop the
        // working job or change the in-memory snapshot.
        let mut settings = (*app.settings()).clone();
        settings.backups.cron = "not a cron".to_owned();
        let error = app
            .save_settings(settings)
            .await
            .expect_err("invalid cron must be rejected");
        assert!(matches!(error, Error::Settings(_)), "{error:?}");

        assert_eq!(
            app.cron().get(AUTO_BACKUP_JOB).unwrap().expression(),
            "0 * * * *"
        );
        assert_eq!(app.settings().backups.cron, "0 * * * *");

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn empty_cron_removes_the_autobackup_job() {
        let (app, dir) = test_app("autobackup-remove").await;
        configure_backups(&app, "0 * * * *", 3).await;
        assert!(app.cron().get(AUTO_BACKUP_JOB).is_some());

        configure_backups(&app, "", 3).await;

        assert!(app.cron().get(AUTO_BACKUP_JOB).is_none());
        assert_eq!(app.cron().total(), 4);
        assert!(
            app.cron()
                .job_summaries()
                .iter()
                .all(|summary| summary.id != AUTO_BACKUP_JOB)
        );

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn saving_settings_updates_the_autobackup_schedule_without_restart() {
        let (app, dir) = test_app("autobackup-reload").await;

        // PATCH /api/settings -> App::save_settings.
        configure_backups(&app, "0 * * * *", 3).await;
        assert_eq!(
            app.cron().get(AUTO_BACKUP_JOB).unwrap().expression(),
            "0 * * * *"
        );

        configure_backups(&app, "@daily", 5).await;

        let job = app.cron().get(AUTO_BACKUP_JOB).expect("autobackup job");
        // Macros are normalized when the job is registered.
        assert_eq!(job.expression(), "0 0 * * *");
        assert_eq!(app.cron().total(), 5);
        assert_eq!(
            app.cron()
                .job_summaries()
                .iter()
                .filter(|summary| summary.id == AUTO_BACKUP_JOB)
                .count(),
            1
        );

        // `reload_settings` performs the same synchronization as a write.
        let mut settings = (*app.settings()).clone();
        settings.backups.cron = "30 4 * * *".to_owned();
        settings
            .save(app.db(), &crate::SettingsEncryption::default())
            .await
            .expect("persist settings");
        app.reload_settings().await.expect("reload settings");
        assert_eq!(
            app.cron().get(AUTO_BACKUP_JOB).unwrap().expression(),
            "30 4 * * *"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }
}
