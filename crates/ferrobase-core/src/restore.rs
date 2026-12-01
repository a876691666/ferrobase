//! Live backup-restore coordination.
//!
//! PocketBase restores a backup by moving the `pb_data` content aside, moving
//! the extracted archive into place and then restarting the process
//! (`core/backup_restore.go` + `BaseApp.Restart`). Ferrobase keeps the same
//! two-phase rename (implemented in `ferrobase-jobs`) but splits it around a
//! quiesce step:
//!
//! 1. **stage** the archive (S3 download, extraction, `data.db` validation)
//!    while the process keeps serving; a staging failure is logged and the
//!    process stays up, matching Go's download/extract failure path;
//! 2. stop the cron ticker so no automatic backup/cleanup starts mid-restore;
//! 3. close the SQLite writer and read pool
//!    ([`crate::App::quiesce_for_restore`]) so no new connection can be opened
//!    against the directory being swapped;
//! 4. commit the staged restore (`BackupManager::commit_staged_restore`);
//! 5. re-execute the current binary with the same arguments and environment.
//!
//! On Unix an open SQLite connection keeps the old inode alive even after its
//! file was renamed, so a request that was already in flight cannot corrupt the
//! restored directory — its writes land in the old data directory, which is
//! deleted on the next bootstrap. New requests are answered with database
//! errors while the restore is in progress (a few milliseconds) because the
//! pools are closed. This is the deliberate safety trade-off: a short outage
//! instead of serving from a half-swapped directory.
//!
//! Windows has no equivalent of the rename-while-open dance; the API refuses a
//! live restore there before touching the data directory.
//!
//! Only a successful stage leads to quiesce/restart, so an unavailable S3
//! object or a corrupt archive cannot drop the listener. The restart step is
//! pluggable ([`RestartHandler`]) so tests can observe a successful restore
//! without replacing the test process.

use std::sync::Arc;

use ferrobase_jobs::backup::RestoreReport;

/// Result of a live restore attempt.
///
/// Both variants require a process restart: the database handles are closed
/// for the rest of the process lifetime, so the app can no longer serve
/// requests even when the data directory swap was reverted.
#[derive(Debug, Clone)]
pub enum RestoreOutcome {
    /// The data directory was replaced with the backup content.
    Restored(RestoreReport),
    /// The restore failed. The two-phase move is reverted when possible.
    Failed {
        /// Backup key that was being restored.
        backup: String,
        /// Human readable failure description.
        error: String,
    },
}

/// Callback replacing the default process restart after a live restore.
///
/// The default implementation logs the outcome and `exec`s the current binary;
/// tests install a handler that records the outcome instead so the test
/// process keeps running.
pub type RestartHandler = Arc<dyn Fn(&RestoreOutcome) + Send + Sync>;

/// Default restart: log clearly, then re-execute the process (Unix) or exit.
///
/// The log line is the operator-facing signal that a restore happened; the
/// new process bootstraps from the restored directory, which also removes the
/// `.pb_temp_to_delete/old_pb_data_*` directory left behind by the swap.
pub(crate) fn default_restart(outcome: &RestoreOutcome) {
    match outcome {
        RestoreOutcome::Restored(report) => tracing::info!(
            backup = %report.backup,
            files_restored = report.files_restored,
            directories_restored = report.directories_restored,
            "backup restored; restarting the process to reopen the restored data directory"
        ),
        RestoreOutcome::Failed { backup, error } => tracing::error!(
            backup = %backup,
            error = %error,
            "backup restore failed; restarting the process with the previous data directory"
        ),
    }

    reexec();
}

/// Replaces the current process image with a fresh copy of the same binary.
///
/// Arguments and environment are inherited, so the restarted server binds the
/// same `--http`/`--dir` values. The listening socket is not inherited because
/// Rust's `TcpListener` is close-on-exec.
#[cfg(unix)]
fn reexec() -> ! {
    use std::os::unix::process::CommandExt;

    let executable = std::env::current_exe().or_else(|_| {
        std::env::args_os()
            .next()
            .map(std::path::PathBuf::from)
            .ok_or_else(|| std::io::Error::other("the current executable path is unavailable"))
    });

    let executable = match executable {
        Ok(path) => path,
        Err(err) => {
            tracing::error!(error = %err, "failed to locate the current executable; exiting");
            std::process::exit(1);
        }
    };

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let err = std::process::Command::new(&executable).args(&args).exec();
    tracing::error!(
        error = %err,
        executable = %executable.display(),
        "failed to re-execute the server after the restore; exiting so a supervisor can restart it"
    );
    std::process::exit(1);
}

/// Non-Unix fallback: the API refuses live restores there, but a handler that
/// still reaches this point exits instead of serving from closed pools.
#[cfg(not(unix))]
fn reexec() -> ! {
    tracing::error!(
        "automatic process restart is not supported on this platform; \
         start Ferrobase again to reopen the data directory"
    );
    std::process::exit(1);
}
