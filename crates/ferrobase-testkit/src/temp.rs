//! Temporary data directories and ephemeral ports.

use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// RAII temporary directory used as a `pb_data` parent.
///
/// The directory is removed recursively on drop unless [`TempDir::keep`] was
/// called or `FERROBASE_TESTKIT_KEEP=1` is set for debugging. The guard is
/// deliberately dependency-free (no `tempfile`) so this dev-only crate does not
/// pull a new external crate into the workspace.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
    keep: bool,
}

impl TempDir {
    /// Creates a uniquely named directory under [`std::env::temp_dir`].
    ///
    /// `prefix` should identify the test (for example `ferrobase-contract`);
    /// the process id, a timestamp and a process-wide counter are appended so a
    /// parallel test run cannot collide.
    pub fn new(prefix: &str) -> io::Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);

        let keep = keep_temp_dirs();
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = base.join(format!("{prefix}-{}-{nanos}-{id}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path, keep }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "could not create a unique temporary directory under {}",
                base.display()
            ),
        ))
    }

    /// Root of the temporary directory (`pb_data` lives below it).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Joins a relative path onto the temporary directory.
    #[must_use]
    pub fn join(&self, path: impl AsRef<Path>) -> PathBuf {
        self.path.join(path)
    }

    /// Disables cleanup and returns the directory path for inspection.
    ///
    /// Useful together with `KEEP=1`-style debugging when a failing assertion
    /// needs the SQLite files and logs to survive the test process.
    #[must_use]
    pub fn keep(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if self.keep {
            eprintln!(
                "ferrobase-testkit: keeping temporary directory {}",
                self.path.display()
            );
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!(
                "ferrobase-testkit: failed to remove {}: {error}",
                self.path.display()
            );
        }
    }
}

fn keep_temp_dirs() -> bool {
    matches!(
        std::env::var("FERROBASE_TESTKIT_KEEP").as_deref(),
        Ok("1" | "true")
    )
}

/// Returns an ephemeral loopback TCP port.
///
/// The listener is closed before returning, so a subsequent bind has a small
/// race window (the OS may hand the port to another process). That is the same
/// trade-off the existing CLI tests accept; prefer [`crate::TestServer`], which
/// keeps the listener bound and exposes its actual address.
#[must_use]
pub fn free_port() -> u16 {
    let listener =
        TcpListener::bind(("127.0.0.1", 0)).expect("bind an ephemeral loopback port for a test");
    listener
        .local_addr()
        .expect("read the ephemeral port address")
        .port()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_dir_is_removed_on_drop() {
        let path = {
            let dir = TempDir::new("ferrobase-testkit-unit").expect("create temp dir");
            let path = dir.path().to_path_buf();
            std::fs::write(path.join("marker"), b"x").expect("write marker");
            assert!(path.join("marker").is_file());
            path
        };
        if keep_temp_dirs() {
            return;
        }
        assert!(!path.exists(), "TempDir must remove its directory on drop");
    }

    #[test]
    fn free_port_can_be_rebound() {
        let port = free_port();
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("rebind free port");
        assert_eq!(listener.local_addr().expect("addr").port(), port);
    }
}
