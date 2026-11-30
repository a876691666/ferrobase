//! Tokio-driven cron scheduler with PocketBase semantics.
//!
//! PocketBase's `tools/cron.Cron` keeps an in-memory ordered list of jobs,
//! ticks once per interval (one minute by default) aligned to the interval
//! boundary, and fires every job whose schedule matches the current local
//! minute. Jobs are *fire-and-forget*: a slow or panicking job never blocks
//! the ticker nor the other jobs.
//!
//! This module keeps that contract while making the job body asynchronous:
//!
//! ```
//! use ferrobase_jobs::cron::Scheduler;
//!
//! # async fn example() {
//! let scheduler = Scheduler::new();
//! scheduler
//!     .add("dailyReport", "0 0 * * *", || async {
//!         // ... do work ...
//!     })
//!     .unwrap();
//!
//! assert_eq!(scheduler.total(), 1);
//! # }
//! ```
//!
//! The scheduler does not own a runtime. [`Scheduler::start`] attaches to the
//! current tokio runtime (and returns [`crate::JobsError::NoRuntime`] when
//! called outside one), so the same scheduler object is usable from tests, the
//! CLI and the API layer.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::cron::schedule::Schedule;
use crate::error::{JobsError, Result};

/// The future returned by a cron job body.
pub type BoxJobFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// A shareable, type-erased cron job body.
pub type JobFn = Arc<dyn Fn() -> BoxJobFuture + Send + Sync + 'static>;

/// The default cron tick interval (one minute, like PocketBase).
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);

/// PocketBase reserves the `__pb` prefix for system jobs (`__pbAutoBackup__`,
/// `__pbLogsCleanup__`, ...).
pub const INTERNAL_JOB_PREFIX: &str = "__pb";

/// A registered cron job.
///
/// Cloning a job is cheap (the body is an [`Arc`]) and clones stay bound to the
/// scheduler entry they were read from.
#[derive(Clone)]
pub struct Job {
    id: String,
    expression: String,
    schedule: Schedule,
    run: JobFn,
}

impl Job {
    /// Creates a job from an already parsed schedule and body.
    pub fn new(id: impl Into<String>, schedule: Schedule, run: JobFn) -> Self {
        let id = id.into();
        let expression = schedule.expression().to_string();
        Self {
            id,
            expression,
            schedule,
            run,
        }
    }

    /// The job id (`"__pbAutoBackup__"`, `"dailyReport"`, ...).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The normalized cron expression (macros expanded).
    pub fn expression(&self) -> &str {
        &self.expression
    }

    /// The parsed schedule.
    pub fn schedule(&self) -> &Schedule {
        &self.schedule
    }

    /// Returns `true` for PocketBase's internal system jobs (`__pb*`).
    pub fn is_internal(&self) -> bool {
        self.id.starts_with(INTERNAL_JOB_PREFIX)
    }

    /// Creates the job body future without awaiting it.
    pub fn future(&self) -> BoxJobFuture {
        (self.run)()
    }

    /// Runs the job body to completion.
    pub async fn run(&self) {
        self.future().await;
    }

    /// Computes the next scheduled instant strictly after `after` in
    /// `timezone`.
    pub fn next_run_after(&self, after: DateTime<Utc>, timezone: Tz) -> Option<DateTime<Utc>> {
        self.schedule.next_after(after, timezone)
    }

    /// Computes the next scheduled instant strictly after *now*.
    pub fn next_run(&self, timezone: Tz) -> Option<DateTime<Utc>> {
        self.next_run_after(Utc::now(), timezone)
    }
}

impl fmt::Debug for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Job")
            .field("id", &self.id)
            .field("expression", &self.expression)
            .finish_non_exhaustive()
    }
}

/// The JSON shape PocketBase returns from `GET /api/crons`
/// (`{"id": "...", "expression": "..."}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSummary {
    /// The job id.
    pub id: String,
    /// The normalized cron expression.
    pub expression: String,
}

impl From<&Job> for JobSummary {
    fn from(job: &Job) -> Self {
        Self {
            id: job.id.clone(),
            expression: job.expression.clone(),
        }
    }
}

impl From<Job> for JobSummary {
    fn from(job: Job) -> Self {
        Self::from(&job)
    }
}

struct Ticker {
    stop: Arc<Notify>,
    join: JoinHandle<()>,
}

struct SchedulerInner {
    jobs: RwLock<Vec<Job>>,
    timezone: RwLock<Tz>,
    interval: RwLock<Duration>,
    ticker: Mutex<Option<Ticker>>,
}

impl Drop for SchedulerInner {
    fn drop(&mut self) {
        if let Some(ticker) = self
            .ticker
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            ticker.stop.notify_one();
            ticker.join.abort();
        }
    }
}

/// A crontab-like async scheduler.
///
/// `Scheduler` is cheap to clone: every clone shares the same job registry,
/// ticker and settings (like holding the same `*cron.Cron` in Go).
pub struct Scheduler {
    inner: Arc<SchedulerInner>,
}

impl Clone for Scheduler {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scheduler")
            .field("total", &self.total())
            .field("timezone", &self.timezone())
            .field("interval", &self.interval())
            .field("started", &self.has_started())
            .finish()
    }
}

impl Scheduler {
    /// Creates an empty scheduler with PocketBase's defaults: UTC and a
    /// one-minute tick interval.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SchedulerInner {
                jobs: RwLock::new(Vec::new()),
                timezone: RwLock::new(chrono_tz::UTC),
                interval: RwLock::new(DEFAULT_INTERVAL),
                ticker: Mutex::new(None),
            }),
        }
    }

    /// Builder variant of [`Scheduler::set_timezone`].
    pub fn with_timezone(self, timezone: Tz) -> Self {
        self.set_timezone(timezone);
        self
    }

    /// Builder variant of [`Scheduler::set_interval`].
    pub fn with_interval(self, interval: Duration) -> Self {
        self.set_interval(interval);
        self
    }

    fn jobs_read(&self) -> std::sync::RwLockReadGuard<'_, Vec<Job>> {
        self.inner
            .jobs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn jobs_write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<Job>> {
        self.inner
            .jobs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn ticker_guard(&self) -> std::sync::MutexGuard<'_, Option<Ticker>> {
        self.inner
            .ticker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The wall clock used to evaluate schedules.
    pub fn timezone(&self) -> Tz {
        *self
            .inner
            .timezone
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Changes the wall clock used to evaluate schedules.
    ///
    /// Takes effect on the next tick; already computed next-run values are not
    /// cached by the scheduler.
    pub fn set_timezone(&self, timezone: Tz) {
        *self
            .inner
            .timezone
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = timezone;
    }

    /// The tick interval (default [`DEFAULT_INTERVAL`]).
    pub fn interval(&self) -> Duration {
        *self
            .inner
            .interval
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Changes the tick interval, restarting the ticker when it was running
    /// (PocketBase's `Cron.SetInterval` behavior).
    ///
    /// The interval is clamped to at least one millisecond to avoid a busy
    /// loop.
    pub fn set_interval(&self, interval: Duration) {
        let was_started = self.has_started();
        *self
            .inner
            .interval
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            interval.max(Duration::from_millis(1));

        if was_started {
            // Restarting must not fail: we already know a runtime exists.
            let _ = self.start();
        }
    }

    /// Registers a single cron job.
    ///
    /// If a job with the same id already exists it is replaced **and moved to
    /// the end of the registration order**, matching PocketBase's
    /// `Cron.Add` (remove-then-append).
    ///
    /// ```
    /// use ferrobase_jobs::cron::Scheduler;
    ///
    /// # async fn example() {
    /// let scheduler = Scheduler::new();
    /// scheduler.add("cleanup", "0 */6 * * *", || async {}).unwrap();
    /// assert!(scheduler.add("bad", "not a cron", || async {}).is_err());
    /// # }
    /// ```
    pub fn add<F, Fut>(&self, id: impl Into<String>, expression: &str, run: F) -> Result<()>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.add_fn(id, expression, Arc::new(move || Box::pin(run())))
    }

    /// Registers a job from a type-erased [`JobFn`].
    pub fn add_fn(&self, id: impl Into<String>, expression: &str, run: JobFn) -> Result<()> {
        let id = id.into();
        if id.trim().is_empty() {
            return Err(JobsError::Cron("cron job id must not be empty".into()));
        }

        let schedule = Schedule::parse(expression)?;
        self.insert(Job::new(id, schedule, run));
        Ok(())
    }

    /// Inserts or replaces a pre-built job (remove-then-append).
    pub fn insert(&self, job: Job) {
        let mut jobs = self.jobs_write();
        jobs.retain(|existing| existing.id() != job.id());
        jobs.push(job);
    }

    /// Removes a job by id.
    ///
    /// Returns `true` when a job was removed. Removing an unknown id is a
    /// no-op, like PocketBase's `Cron.Remove`.
    pub fn remove(&self, id: &str) -> bool {
        let mut jobs = self.jobs_write();
        let before = jobs.len();
        jobs.retain(|job| job.id() != id);
        jobs.len() != before
    }

    /// Removes every registered job.
    pub fn remove_all(&self) {
        self.jobs_write().clear();
    }

    /// Number of registered jobs.
    pub fn total(&self) -> usize {
        self.jobs_read().len()
    }

    /// Returns a snapshot of the registered jobs in registration order.
    pub fn jobs(&self) -> Vec<Job> {
        self.jobs_read().clone()
    }

    /// Returns a snapshot of the jobs in `/api/crons` order.
    ///
    /// PocketBase's `cronsList` puts user jobs first (sorted by id) and the
    /// internal `__pb*` jobs last (in registration order).
    pub fn sorted_jobs(&self) -> Vec<Job> {
        let jobs = self.jobs();
        let (internal, mut user): (Vec<Job>, Vec<Job>) =
            jobs.into_iter().partition(|job| job.is_internal());
        user.sort_by(|a, b| a.id().cmp(b.id()));
        user.extend(internal);
        user
    }

    /// Returns the `/api/crons` JSON payload (`id` + `expression` pairs).
    pub fn job_summaries(&self) -> Vec<JobSummary> {
        self.sorted_jobs().iter().map(JobSummary::from).collect()
    }

    /// Looks up a job by id.
    pub fn get(&self, id: &str) -> Option<Job> {
        self.jobs_read().iter().find(|job| job.id() == id).cloned()
    }

    /// Looks up a job by id, returning [`JobsError::JobNotFound`] otherwise.
    ///
    /// This is the lookup `/api/crons/{id}` performs before returning 404.
    pub fn require(&self, id: &str) -> Result<Job> {
        self.get(id)
            .ok_or_else(|| JobsError::JobNotFound(id.to_string()))
    }

    /// Returns the job registered under `id` so the caller can await it.
    ///
    /// PocketBase's `POST /api/crons/{id}` fires the job and returns `204`
    /// immediately; the API layer should therefore wrap the returned job in a
    /// spawned task (see [`Scheduler::spawn_now`]).
    pub fn run_now(&self, id: &str) -> Result<Job> {
        self.require(id)
    }

    /// Fires the job under `id` in the current tokio runtime and returns
    /// without waiting.
    pub fn spawn_now(&self, id: &str) -> Result<()> {
        let job = self.require(id)?;
        tokio::runtime::Handle::try_current().map_err(|_| JobsError::NoRuntime)?;
        tokio::spawn(async move { job.run().await });
        Ok(())
    }

    /// Returns the jobs whose schedule is due at `at` (in the configured
    /// timezone), in registration order.
    pub fn due_jobs(&self, at: DateTime<Utc>) -> Vec<Job> {
        let timezone = self.timezone();
        self.jobs_read()
            .iter()
            .filter(|job| job.schedule().is_due_at(at, timezone))
            .cloned()
            .collect()
    }

    /// Fires every due job as an independent task and returns how many were
    /// started (PocketBase's `runDue` + `routine.FireAndForget`).
    ///
    /// Returns [`JobsError::NoRuntime`] when called outside a tokio runtime.
    pub async fn run_due(&self, at: DateTime<Utc>) -> Result<usize> {
        let jobs = self.due_jobs(at);
        if jobs.is_empty() {
            return Ok(0);
        }
        tokio::runtime::Handle::try_current().map_err(|_| JobsError::NoRuntime)?;

        let count = jobs.len();
        for job in jobs {
            tokio::spawn(async move { job.run().await });
        }
        Ok(count)
    }

    /// Fires every due job sequentially, awaiting each one.
    ///
    /// This is a deterministic helper for tests and CLI one-shots; production
    /// ticking uses [`Scheduler::run_due`] (fire-and-forget).
    pub async fn run_due_and_wait(&self, at: DateTime<Utc>) -> usize {
        let jobs = self.due_jobs(at);
        let count = jobs.len();
        for job in jobs {
            job.run().await;
        }
        count
    }

    /// Fires the due jobs for the current instant.
    pub async fn tick(&self) -> Result<usize> {
        self.run_due(Utc::now()).await
    }

    /// Starts the ticker task.
    ///
    /// The first tick happens at the next interval boundary (for the default
    /// one-minute interval: the next `HH:MM:00`), then every interval, exactly
    /// like PocketBase's `Cron.Start`.
    ///
    /// Calling `start` on a running scheduler restarts it. Returns
    /// [`JobsError::NoRuntime`] when no tokio runtime is available.
    pub fn start(&self) -> Result<()> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(JobsError::NoRuntime);
        }

        self.stop();

        let interval = self.interval();
        let stop = Arc::new(Notify::new());
        let stop_signal = Arc::clone(&stop);
        let weak: Weak<SchedulerInner> = Arc::downgrade(&self.inner);

        // Align the ticker to the interval boundary like PocketBase's
        // `now.Add(interval).Truncate(interval)` start timer. The deadline is
        // computed here (not inside the task) so a late first poll still ticks
        // immediately instead of silently shifting the whole schedule.
        let first_tick = tokio::time::Instant::now() + until_next_boundary(Utc::now(), interval);

        let join = tokio::spawn(async move {
            let mut ticker = tokio::time::interval_at(first_tick, interval);
            // PocketBase's ticker drops ticks it could not keep up with.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    _ = stop_signal.notified() => return,
                    _ = ticker.tick() => {}
                }

                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let scheduler = Scheduler { inner };
                // Errors are impossible here: we are inside a runtime.
                let _ = scheduler.run_due(Utc::now()).await;
                drop(scheduler);
            }
        });

        *self.ticker_guard() = Some(Ticker { stop, join });
        Ok(())
    }

    /// Stops the ticker task (no-op when it is not running).
    ///
    /// Already running job tasks are left alone, matching PocketBase where
    /// `Stop` only stops the ticker.
    pub fn stop(&self) {
        if let Some(ticker) = self.ticker_guard().take() {
            ticker.stop.notify_one();
            ticker.join.abort();
        }
    }

    /// Returns `true` while the ticker task is running.
    pub fn has_started(&self) -> bool {
        self.ticker_guard().is_some()
    }
}

/// Returns the delay until the next `interval` boundary, measured from `now`.
///
/// This is Go's `now.Add(interval).Truncate(interval)` expressed as a delay: on
/// an exact boundary the next tick is one full interval away.
pub(crate) fn until_next_boundary(now: DateTime<Utc>, interval: Duration) -> Duration {
    let seconds = interval.as_secs();
    if seconds == 0 {
        return interval;
    }

    let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
    let remainder = now.timestamp().rem_euclid(seconds);
    Duration::from_secs(u64::try_from(seconds - remainder).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counter_job(scheduler: &Scheduler, id: &str, expression: &str, counter: Arc<AtomicUsize>) {
        scheduler
            .add(id, expression, move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            })
            .unwrap();
    }

    #[tokio::test]
    async fn add_remove_and_replace_matches_go_ordering() {
        let scheduler = Scheduler::new();
        let counter = Arc::new(AtomicUsize::new(0));

        counter_job(&scheduler, "test2", "* * * * *", Arc::clone(&counter));
        counter_job(&scheduler, "test3", "* * * * *", Arc::clone(&counter));
        counter_job(&scheduler, "test4", "* * * * *", Arc::clone(&counter));
        let ids = |s: &Scheduler| {
            s.jobs()
                .iter()
                .map(|j| j.id().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&scheduler), vec!["test2", "test3", "test4"]);

        // Overwriting removes the old entry and appends the new one.
        counter_job(&scheduler, "test2", "1 2 3 4 5", Arc::clone(&counter));
        counter_job(&scheduler, "test5", "1 2 3 4 5", Arc::clone(&counter));
        assert_eq!(ids(&scheduler), vec!["test3", "test4", "test2", "test5"]);
        assert_eq!(scheduler.get("test2").unwrap().expression(), "1 2 3 4 5");

        assert!(scheduler.remove("test4"));
        assert!(!scheduler.remove("missing"));
        assert_eq!(scheduler.total(), 3);
        assert_eq!(ids(&scheduler), vec!["test3", "test2", "test5"]);

        scheduler.remove_all();
        assert_eq!(scheduler.total(), 0);
    }

    #[tokio::test]
    async fn rejects_invalid_registrations() {
        let scheduler = Scheduler::new();

        assert!(scheduler.add("bad", "invalid", || async {}).is_err());
        assert!(scheduler.add("", "* * * * *", || async {}).is_err());
        assert!(scheduler.add("  ", "* * * * *", || async {}).is_err());
        assert_eq!(scheduler.total(), 0);
    }

    #[tokio::test]
    async fn run_now_returns_the_job_and_reports_missing_ids() {
        let scheduler = Scheduler::new();
        let counter = Arc::new(AtomicUsize::new(0));
        counter_job(&scheduler, "job", "0 0 * * *", Arc::clone(&counter));

        let job = scheduler.run_now("job").unwrap();
        job.run().await;
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        let err = scheduler.run_now("missing").unwrap_err();
        assert!(matches!(err, JobsError::JobNotFound(id) if id == "missing"));
    }

    #[tokio::test]
    async fn due_jobs_respect_schedule_and_timezone() {
        let scheduler = Scheduler::new();
        let counter = Arc::new(AtomicUsize::new(0));
        counter_job(
            &scheduler,
            "every-minute",
            "* * * * *",
            Arc::clone(&counter),
        );
        counter_job(&scheduler, "midnight", "0 0 * * *", Arc::clone(&counter));

        let at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 1, 1, 0, 0, 0).unwrap();
        let due: Vec<String> = scheduler
            .due_jobs(at)
            .into_iter()
            .map(|job| job.id().to_string())
            .collect();
        assert_eq!(due, vec!["every-minute", "midnight"]);

        let at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 1, 1, 12, 0, 0).unwrap();
        let due: Vec<String> = scheduler
            .due_jobs(at)
            .into_iter()
            .map(|job| job.id().to_string())
            .collect();
        assert_eq!(due, vec!["every-minute"]);

        // Tokyo midnight is 15:00Z the previous day.
        scheduler.set_timezone("Asia/Tokyo".parse().unwrap());
        let at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 1, 1, 15, 0, 0).unwrap();
        let due: Vec<String> = scheduler
            .due_jobs(at)
            .into_iter()
            .map(|job| job.id().to_string())
            .collect();
        assert_eq!(due, vec!["every-minute", "midnight"]);
    }

    #[tokio::test]
    async fn run_due_and_wait_is_deterministic() {
        let scheduler = Scheduler::new();
        let counter = Arc::new(AtomicUsize::new(0));
        counter_job(&scheduler, "a", "* * * * *", Arc::clone(&counter));
        counter_job(&scheduler, "b", "* * * * *", Arc::clone(&counter));

        let at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 1, 1, 12, 0, 0).unwrap();
        assert_eq!(scheduler.run_due_and_wait(at).await, 2);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn sorted_jobs_puts_internal_jobs_last() {
        let scheduler = Scheduler::new();
        let counter = Arc::new(AtomicUsize::new(0));
        counter_job(
            &scheduler,
            "__pbAutoBackup__",
            "0 0 * * *",
            Arc::clone(&counter),
        );
        counter_job(&scheduler, "zeta", "* * * * *", Arc::clone(&counter));
        counter_job(&scheduler, "alpha", "* * * * *", Arc::clone(&counter));
        counter_job(
            &scheduler,
            "__pbLogsCleanup__",
            "0 */6 * * *",
            Arc::clone(&counter),
        );

        let summaries = scheduler.job_summaries();
        assert_eq!(
            summaries.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "zeta", "__pbAutoBackup__", "__pbLogsCleanup__"]
        );
        assert_eq!(
            serde_json::to_value(&summaries[0]).unwrap()["expression"],
            "* * * * *"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ticker_fires_jobs_and_stops() {
        use tokio::time::{Duration as TokioDuration, advance};

        let scheduler = Scheduler::new().with_interval(Duration::from_secs(60));
        let counter = Arc::new(AtomicUsize::new(0));
        counter_job(
            &scheduler,
            "every-minute",
            "* * * * *",
            Arc::clone(&counter),
        );

        assert!(!scheduler.has_started());
        scheduler.start().unwrap();
        assert!(scheduler.has_started());

        advance(TokioDuration::from_secs(61)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            counter.load(Ordering::SeqCst) >= 1,
            "expected the ticker to fire at least once"
        );

        scheduler.stop();
        assert!(!scheduler.has_started());

        let after_stop = counter.load(Ordering::SeqCst);
        advance(TokioDuration::from_secs(120)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            counter.load(Ordering::SeqCst),
            after_stop,
            "stopped scheduler must not fire"
        );
    }

    #[test]
    fn start_without_runtime_fails() {
        let scheduler = Scheduler::new();
        assert!(matches!(scheduler.start(), Err(JobsError::NoRuntime)));
    }

    #[test]
    fn boundary_alignment_matches_go_truncate() {
        let now = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 1, 1, 12, 34, 56).unwrap();
        assert_eq!(
            until_next_boundary(now, Duration::from_secs(60)),
            Duration::from_secs(4)
        );

        let boundary = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 1, 1, 12, 34, 0).unwrap();
        assert_eq!(
            until_next_boundary(boundary, Duration::from_secs(60)),
            Duration::from_secs(60)
        );
    }
}
