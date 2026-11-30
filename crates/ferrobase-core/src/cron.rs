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
//! [`CronRuntime`] owns the handles a job body needs ([`Database`], the shared
//! settings snapshot, the collection cache and the auxiliary database path).
//! [`register_default_jobs`] installs the four jobs into an existing
//! [`Scheduler`]; it never starts the ticker. Starting is an explicit app/CLI
//! decision so unit-test bootstraps stay deterministic.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use chrono::Utc;
use ferrobase_db::Database;
use ferrobase_jobs::JobsError;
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
    auxiliary_path: PathBuf,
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
            auxiliary_path: data_dir.join("auxiliary.db"),
        }
    }

    /// Path of the auxiliary database holding `_logs`.
    #[must_use]
    pub fn auxiliary_path(&self) -> &Path {
        &self.auxiliary_path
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
        let policy = RetentionPolicy {
            max_days: i64::from(logs.max_days),
            min_level: Some(logs.min_level),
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
}
