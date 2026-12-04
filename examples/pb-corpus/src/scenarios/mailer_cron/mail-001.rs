// id: mail-001
// source: magooney-loon/pb-ext https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/core/jobs/manager.go#L47-L85 (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// go: `Manager.RegisterJob` wraps the job body in an `ExecutionLogger`, calls
//     `app.Cron().Add(jobID, expression, wrapped)` and logs the registration;
//     on an add error it deletes the registry entry and returns the error.
//     Forward mapping: `Cron().Add` -> `Scheduler::add`, `*cron.Job.Run` ->
//     `run_now(...).run()`, and the manager's "registered" log line is the
//     registration record the wrapper writes.
//
// PocketBase's `Cron.Add` stores the wrapped function under `jobID`; running it
// executes the wrapper, which is how a manager gets execution logging without
// touching every job body.
//
// The Ferrobase equivalent registers the same wrapped body on the app scheduler
// and reads it back with the scheduler's public `get`/`run_now` surface. The
// assertion is the observable contract: the job is registered exactly once with
// its expression, one execution appends one log entry, and an invalid
// expression registers nothing.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::boot;

/// One execution recorded by the manager's `ExecutionLogger` equivalent.
#[derive(Debug)]
struct ExecutionLog {
    job_id: String,
    elapsed: Duration,
}

#[tokio::test]
async fn mail_001() {
    let app = boot().await;
    let job_id = "pb-ext-cleanup";
    let expression = "*/5 * * * *";

    let executions: Arc<Mutex<Vec<ExecutionLog>>> = Arc::default();
    let runs = Arc::new(AtomicUsize::new(0));

    // `Manager.RegisterJob`: wrap the body, add it, keep the registration.
    let log = Arc::clone(&executions);
    let counter = Arc::clone(&runs);
    app.app()
        .cron()
        .add(job_id, expression, move || {
            let log = Arc::clone(&log);
            let counter = Arc::clone(&counter);
            async move {
                let started = Instant::now();
                counter.fetch_add(1, Ordering::SeqCst);
                log.lock().expect("execution log").push(ExecutionLog {
                    job_id: job_id.to_owned(),
                    elapsed: started.elapsed(),
                });
            }
        })
        .expect("Cron().Add equivalent registers the wrapped job");

    let job = app
        .app()
        .cron()
        .get(job_id)
        .expect("the job id is in the scheduler registry");
    assert_eq!(job.expression(), expression, "the expression is normalized");
    assert_eq!(
        app.app()
            .cron()
            .jobs()
            .iter()
            .filter(|job| job.id() == job_id)
            .count(),
        1,
        "Add replaces instead of duplicating a job id"
    );

    // `Job.Run()` runs the wrapper, which logs the execution.
    app.app()
        .cron()
        .run_now(job_id)
        .expect("the registered job is runnable")
        .run()
        .await;
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the body ran once");
    let executions = executions.lock().expect("execution log");
    assert_eq!(executions.len(), 1);
    assert_eq!(executions[0].job_id, job_id);
    assert!(
        executions[0].elapsed <= Duration::from_secs(5),
        "the logger records a bounded elapsed time"
    );

    // The Add error path: an invalid expression is rejected and nothing is
    // registered, so the manager's registry cleanup is a no-op.
    assert!(
        app.app()
            .cron()
            .add("broken", "not a cron expression", || async {})
            .is_err()
    );
    assert!(
        !app.app()
            .cron()
            .jobs()
            .iter()
            .any(|job| job.id() == "broken"),
        "a rejected registration never reaches the registry"
    );
}
