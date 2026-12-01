//! Public-API cron tests: parsing, next-run math (UTC + DST), job registry,
//! run-now and the tokio ticker.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;
use ferrobase_jobs::JobsError;
use ferrobase_jobs::cron::{JobSummary, Schedule, Scheduler};

fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
        .unwrap()
}

#[test]
fn parses_five_field_expressions_and_macros() {
    assert_eq!(
        Schedule::parse("0 */3 * * *").unwrap().expression(),
        "0 */3 * * *"
    );
    assert_eq!(Schedule::parse("@daily").unwrap().expression(), "0 0 * * *");
    assert_eq!(
        Schedule::parse("@yearly").unwrap().expression(),
        "0 0 1 1 *"
    );

    // PocketBase has no seconds field: 6 segments and macros-only strings fail.
    for invalid in ["* * * * * *", "*/5 * * * * *", "nonsense", "0 0 0 0 0"] {
        assert!(Schedule::parse(invalid).is_err(), "{invalid:?}");
    }
    assert!(matches!(
        Schedule::parse("0 0 * * 7").unwrap_err(),
        JobsError::Cron(_)
    ));
}

#[test]
fn next_run_across_dst_and_timezones() {
    // UTC: hourly schedule.
    let hourly = Schedule::parse("0 * * * *").unwrap();
    assert_eq!(
        hourly.next_after(utc(2026, 1, 1, 12, 30), chrono_tz::UTC),
        Some(utc(2026, 1, 1, 13, 0))
    );

    // America/New_York spring forward (2026-03-08): 02:00 does not exist.
    let new_york: Tz = "America/New_York".parse().unwrap();
    let daily_at_two = Schedule::parse("0 2 * * *").unwrap();
    let before_gap = new_york
        .with_ymd_and_hms(2026, 3, 8, 0, 0, 0)
        .single()
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        daily_at_two.next_after(before_gap, new_york),
        Some(utc(2026, 3, 9, 6, 0)),
        "the missing 02:00 wall time is skipped"
    );

    // Fall back (2026-11-01): 01:30 happens twice, the earliest wins.
    let daily_at_one_thirty = Schedule::parse("30 1 * * *").unwrap();
    let before_overlap = new_york
        .with_ymd_and_hms(2026, 11, 1, 0, 0, 0)
        .single()
        .unwrap()
        .with_timezone(&Utc);
    let first = daily_at_one_thirty
        .next_after(before_overlap, new_york)
        .unwrap();
    assert_eq!(first, utc(2026, 11, 1, 5, 30));
    assert_eq!(
        daily_at_one_thirty.next_after(first, new_york),
        Some(utc(2026, 11, 1, 6, 30))
    );

    // Asia/Tokyo is UTC+9 all year.
    let tokyo: Tz = "Asia/Tokyo".parse().unwrap();
    assert_eq!(
        Schedule::parse("0 9 * * *")
            .unwrap()
            .next_after(utc(2026, 1, 1, 1, 0), tokyo),
        Some(utc(2026, 1, 2, 0, 0))
    );
}

#[tokio::test]
async fn add_remove_run_now_and_sorted_summaries() {
    let scheduler = Scheduler::new();
    let counter = Arc::new(AtomicUsize::new(0));

    let c = Arc::clone(&counter);
    scheduler
        .add("alpha", "* * * * *", move || {
            let c = Arc::clone(&c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
            }
        })
        .unwrap();

    let c = Arc::clone(&counter);
    scheduler
        .add("__pbAutoBackup__", "0 0 * * *", move || {
            let c = Arc::clone(&c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
            }
        })
        .unwrap();

    assert_eq!(scheduler.total(), 2);

    // /api/crons order: user jobs first, internal last.
    let summaries: Vec<JobSummary> = scheduler.job_summaries();
    assert_eq!(summaries[0].id, "alpha");
    assert_eq!(summaries[1].id, "__pbAutoBackup__");
    assert_eq!(summaries[0].expression, "* * * * *");

    // run now (the endpoint spawns this).
    scheduler.run_now("alpha").unwrap().run().await;
    assert_eq!(counter.load(Ordering::SeqCst), 1);

    let err = scheduler.run_now("missing").unwrap_err();
    assert!(matches!(err, JobsError::JobNotFound(id) if id == "missing"));

    // run_due is time-boxed by the schedule.
    let due = scheduler.run_due_and_wait(utc(2026, 1, 1, 0, 0)).await;
    assert_eq!(due, 2, "midnight triggers both jobs");
    let due = scheduler.run_due_and_wait(utc(2026, 1, 1, 12, 0)).await;
    assert_eq!(due, 1, "noon triggers only the every-minute job");

    assert!(scheduler.remove("alpha"));
    assert!(!scheduler.remove("alpha"));
    assert_eq!(scheduler.total(), 1);
    assert!(scheduler.get("alpha").is_none());
}

#[test]
fn invalid_registrations_are_rejected() {
    let scheduler = Scheduler::new();
    assert!(matches!(
        scheduler.add("bad", "not a cron", || async {}),
        Err(JobsError::Cron(_))
    ));
    assert!(scheduler.add("", "* * * * *", || async {}).is_err());
    assert_eq!(scheduler.total(), 0);
}

#[test]
fn start_requires_a_runtime() {
    let scheduler = Scheduler::new();
    assert!(matches!(scheduler.start(), Err(JobsError::NoRuntime)));
    assert!(!scheduler.has_started());
}

#[tokio::test(start_paused = true)]
async fn ticker_runs_due_jobs_on_the_minute_boundary() {
    let scheduler = Scheduler::new().with_interval(Duration::from_secs(60));
    let counter = Arc::new(AtomicUsize::new(0));

    let c = Arc::clone(&counter);
    scheduler
        .add("every-minute", "* * * * *", move || {
            let c = Arc::clone(&c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
            }
        })
        .unwrap();

    scheduler.start().unwrap();
    assert!(scheduler.has_started());

    tokio::time::advance(Duration::from_secs(61)).await;
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert!(counter.load(Ordering::SeqCst) >= 1);

    scheduler.stop();
    assert!(!scheduler.has_started());
    let after_stop = counter.load(Ordering::SeqCst);

    tokio::time::advance(Duration::from_secs(180)).await;
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert_eq!(counter.load(Ordering::SeqCst), after_stop);
}

/// Go's `tools/cron.New()` starts with `timezone: time.UTC` and PocketBase
/// never calls `Cron.SetTimezone` (v0.42.3), so a fresh scheduler must evaluate
/// expressions in UTC even when the host's local zone differs. The oracle
/// repository's own `tools/cron` tests assert the same default.
#[test]
fn default_scheduler_timezone_is_utc_like_pocketbase() {
    let scheduler = Scheduler::new();
    assert_eq!(scheduler.timezone(), chrono_tz::UTC);

    // A UTC midnight schedule is due at 00:00Z only.
    scheduler.add("midnight", "0 0 * * *", || async {}).unwrap();
    assert_eq!(
        scheduler.due_jobs(utc(2026, 1, 1, 0, 0)).len(),
        1,
        "00:00Z fires in the default (UTC) wall clock"
    );
    assert!(
        scheduler.due_jobs(utc(2026, 1, 1, 23, 0)).is_empty(),
        "the default wall clock is not the host local time"
    );
}

/// Go's `runDue` compares the tick instant rendered in the cron timezone with
/// every segment. During the spring-forward gap no tick renders as `02:30`
/// local, so the job does not fire that day (it fires again the next day).
#[test]
fn spring_forward_gap_never_fires() {
    let new_york: Tz = "America/New_York".parse().unwrap();
    let schedule = Schedule::parse("30 2 * * *").unwrap();

    // 2026-03-08: 02:00 EST (07:00Z) jumps to 03:00 EDT.
    let start = utc(2026, 3, 8, 5, 0);
    for minute in 0..(4 * 60) {
        let at = start + chrono::Duration::minutes(minute);
        assert!(
            !schedule.is_due_at(at, new_york),
            "02:30 local does not exist on the spring-forward day: {at}"
        );
    }

    // The next day's 02:30 EDT is a real instant (06:30Z).
    assert!(schedule.is_due_at(utc(2026, 3, 9, 6, 30), new_york));
}

/// During the fall-back overlap the same wall time occurs twice, and Go's tick
/// loop renders both instants as 01:30 local, so the job fires twice.
#[test]
fn fall_back_overlap_fires_twice_like_go_run_due() {
    let new_york: Tz = "America/New_York".parse().unwrap();
    let schedule = Schedule::parse("30 1 * * *").unwrap();

    // 2026-11-01: 01:30 EDT = 05:30Z and 01:30 EST = 06:30Z.
    assert!(schedule.is_due_at(utc(2026, 11, 1, 5, 30), new_york));
    assert!(schedule.is_due_at(utc(2026, 11, 1, 6, 30), new_york));
    assert!(!schedule.is_due_at(utc(2026, 11, 1, 5, 29), new_york));
    assert!(!schedule.is_due_at(utc(2026, 11, 1, 6, 31), new_york));

    // Explicitly switching the scheduler wall clock uses the same rule.
    let scheduler = Scheduler::new().with_timezone(new_york);
    scheduler.add("overlap", "30 1 * * *", || async {}).unwrap();
    assert_eq!(scheduler.due_jobs(utc(2026, 11, 1, 5, 30)).len(), 1);
    assert_eq!(scheduler.due_jobs(utc(2026, 11, 1, 6, 30)).len(), 1);
}
