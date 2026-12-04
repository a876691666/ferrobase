// id: mail-015
// source: pockethost/pockethost https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_usage.go#L13-L27 (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go: `usageCron` is the daily `"41 5 * * *"` expression; `scheduleUsage` calls
//     `app.Cron().MustAdd("disk_usage", usageCron, fn)` and the job times
//     `edge.SumUsage(app, true)` with `time.Since`, logging the summed usage and
//     the elapsed time.
//     Forward mapping: `Cron().MustAdd` -> `Scheduler::add`, `SumUsage` ->
//     a recursive byte sum over `--dir`, `time.Since(t0)` ->
//     `Instant::elapsed`.
//
// The scenario seeds a known file in the data directory, runs the daily job
// once and asserts the registered expression, that the measured total covers
// the seeded file, and that the run was timed.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::boot;

/// The source's `usageCron`.
const USAGE_CRON: &str = "41 5 * * *";
/// Bytes seeded into the measured directory.
const SEEDED_BYTES: u64 = 8192;

/// One `disk_usage` execution (`usageLine(s)` + `time.Since(t0)`).
#[derive(Debug, Clone)]
struct UsageRun {
    total_bytes: u64,
    elapsed: Duration,
}

/// `edge.SumUsage(app, true)`: recursive byte sum below `dir`.
fn sum_usage(dir: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => total += sum_usage(&path),
            Ok(file_type) if file_type.is_file() => {
                if let Ok(metadata) = std::fs::metadata(&path) {
                    total += metadata.len();
                }
            }
            _ => {}
        }
    }
    total
}

#[tokio::test]
async fn mail_015() {
    let app = boot().await;
    std::fs::write(
        app.data_dir().join("usage-seed.bin"),
        vec![0u8; SEEDED_BYTES as usize],
    )
    .expect("seed a measurable file in the data directory");

    let last_run: Arc<Mutex<Option<UsageRun>>> = Arc::default();
    let output = Arc::clone(&last_run);
    let root = app.data_dir().to_path_buf();

    // `app.Cron().MustAdd("disk_usage", usageCron, fn)`.
    app.app()
        .cron()
        .add("disk_usage", USAGE_CRON, move || {
            let output = Arc::clone(&output);
            let root = root.clone();
            async move {
                let started = Instant::now();
                let total_bytes = sum_usage(&root);
                *output.lock().expect("usage log") = Some(UsageRun {
                    total_bytes,
                    elapsed: started.elapsed(),
                });
            }
        })
        .expect("MustAdd(disk_usage)");

    assert_eq!(
        app.app()
            .cron()
            .get("disk_usage")
            .expect("the disk-usage job is registered")
            .expression(),
        USAGE_CRON
    );

    app.app()
        .cron()
        .run_now("disk_usage")
        .expect("registered disk-usage job")
        .run()
        .await;

    let run = last_run
        .lock()
        .expect("usage log")
        .clone()
        .expect("the job ran once");
    assert!(
        run.total_bytes >= SEEDED_BYTES,
        "the sum covers the seeded file: {} bytes",
        run.total_bytes
    );
    assert!(
        run.elapsed <= Duration::from_secs(10),
        "the job records a bounded elapsed time"
    );
}
