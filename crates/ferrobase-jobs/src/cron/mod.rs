//! Cron scheduling: PocketBase-compatible expressions plus a tokio scheduler.
//!
//! - [`Schedule`] parses, matches and computes next runs for 5-field cron
//!   expressions (and the `@daily`-style macros PocketBase supports).
//! - [`Scheduler`] keeps the job registry, fires due jobs on a ticker aligned
//!   to the interval and exposes `run now`/`add`/`remove`/`list` operations for
//!   `/api/crons`.
//!
//! PocketBase v0.42.3 has **no seconds field** and no year field: expressions
//! are exactly five space separated segments.
//!
//! ```
//! use ferrobase_jobs::cron::Scheduler;
//!
//! # async fn example() {
//! let scheduler = Scheduler::new();
//! scheduler
//!     .add("__pbLogsCleanup__", "0 */6 * * *", || async {})
//!     .unwrap();
//! assert_eq!(scheduler.job_summaries()[0].id, "__pbLogsCleanup__");
//! # }
//! ```

mod schedule;
mod scheduler;

pub use schedule::{MACROS, MAX_NEXT_RUN_SEARCH_DAYS, Moment, Schedule, expand_macro};
pub use scheduler::{
    BoxJobFuture, DEFAULT_INTERVAL, INTERNAL_JOB_PREFIX, Job, JobFn, JobSummary, Scheduler,
};
