//! Application configuration and CLI-compatible address parsing.

use std::ffi::OsStr;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::settings::SettingsEncryption;

/// PocketBase's default `--queryTimeout` (`core.DefaultQueryTimeout`).
pub const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Environment override for the remote (S3) backup restore download cap.
///
/// The value is a byte count; `0` disables the cap. Ferrobase's default is
/// [`ferrobase_jobs::backup::MAX_BACKUP_DOWNLOAD_BYTES`] (20 GiB), matching the
/// allowance documented for uploaded backup archives. PocketBase's
/// `core/backup_restore.go` copies the S3 object with `io.Copy` and has no
/// explicit cap, so this knob exists to bound the `pb_data` volume without
/// requiring a settings-schema change (the stored `settings` JSON must stay
/// byte-compatible with PocketBase).
pub const BACKUP_MAX_DOWNLOAD_BYTES_ENV: &str = "FERROBASE_BACKUP_MAX_DOWNLOAD_BYTES";

/// Parses [`BACKUP_MAX_DOWNLOAD_BYTES_ENV`]'s value.
///
/// Only a non-negative whole number is accepted (`0` means unlimited); an
/// empty, negative or non-numeric value returns `None` so the caller keeps the
/// default, like PocketBase's tolerant `cast` parsing for its environment
/// knobs.
#[must_use]
pub fn parse_backup_max_download_bytes(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse().ok()
}

/// Runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Directory holding `data.db`, storage, backups and logs.
    ///
    /// Defaults to `<directory of argv[0]>/pb_data`, exactly like
    /// PocketBase's `DefaultDataDir` (see [`default_data_dir`]).
    pub data_dir: PathBuf,
    /// HTTP listen address.
    pub http_addr: SocketAddr,
    /// Development mode (verbose SQL/logging, relaxed UI caching).
    pub dev: bool,
    /// Name of the environment variable holding the settings encryption key
    /// (`--encryptionEnv`). `None`/empty means settings are stored as plain
    /// JSON.
    pub encryption_env: Option<String>,
    /// CORS `Access-Control-Allow-Origin` allow-list (`--origins`).
    ///
    /// PocketBase's default is `["*"]`. Entries may contain `*`/`?` wildcards
    /// in the host segments, exactly like the Go middleware.
    pub allowed_origins: Vec<String>,
    /// Directory whose files are served at `/` (`--publicDir`).
    ///
    /// Defaults to PocketBase's `<directory of argv[0]>/pb_public`
    /// (`examples/base/main.go:defaultPublicDir`, which resolves
    /// `filepath.Join(os.Args[0], "../pb_public")`). A missing directory behaves
    /// like an empty one: every lookup 404s (or falls back to `index.html`).
    pub public_dir: PathBuf,
    /// Whether missing static files fall back to the public `index.html`
    /// (`--indexFallback`, default `true`).
    pub index_fallback: bool,
    /// Per-SELECT deadline (`--queryTimeout`).
    ///
    /// PocketBase wraps every record/model SELECT in a context with this
    /// deadline (`execLockRetry` in `core/db_retry.go`) and cancels the
    /// statement when it expires. Ferrobase enforces the same deadline in
    /// `ferrobase_db::Database::with_conn` via SQLite's progress handler (the
    /// query is interrupted and reported as a timeout). It is independent of
    /// the SQLite lock wait ([`Config::db_busy_timeout`]).
    ///
    /// Values `<= 0` are normalized to [`DEFAULT_QUERY_TIMEOUT`] at the CLI
    /// layer, exactly like Go's `BaseAppConfig` handling.
    pub query_timeout: Duration,
    /// SQLite lock wait applied to every `data.db`/`auxiliary.db` connection.
    ///
    /// PocketBase hard-codes 10 s in `core/db_connect.go`
    /// (`_pragma=busy_timeout(10000)`), and that is the production default.
    /// This is not a user-facing flag; it exists so tests (and embedded
    /// diagnostics) can lower the lock wait and observe the application-level
    /// [`ferrobase_db::LOCK_RETRY_MAX_ATTEMPTS`] retry loop instead of having
    /// SQLite itself block for the full 10 s.
    pub db_busy_timeout: Duration,
    /// Maximum number of bytes a remote (S3) backup archive may occupy when it
    /// is downloaded for a restore.
    ///
    /// Defaults to [`ferrobase_jobs::backup::MAX_BACKUP_DOWNLOAD_BYTES`] (20
    /// GiB); `0` disables the cap. The API applies it both to the `HEAD`
    /// pre-check and to the streamed `GET`, so a lying/missing `Content-Length`
    /// still cannot write more than the budget. Override it through
    /// [`BACKUP_MAX_DOWNLOAD_BYTES_ENV`] or
    /// [`Config::with_backup_max_download_bytes`]. Local restores read the
    /// archive in place and ignore the cap.
    pub backup_max_download_bytes: u64,
}

/// Base directory PocketBase derives its default paths from.
///
/// Go's `pocketbase.NewWithConfig` uses `filepath.Dir(os.Args[0])` (not
/// `os.Executable()`), so the path is taken **verbatim** from `argv[0]`:
///
/// - an absolute or relative path keeps its directory (`/opt/pb` ->
///   `/opt`, `bin/pb` -> `bin`);
/// - a bare name resolved through `$PATH` has no directory part, which Go
///   normalizes to `"."` (`filepath.Dir("pb") == "."`), i.e. the current
///   working directory;
/// - a symlink is *not* resolved, so the symlink's directory wins.
///
/// This mirrors `inspectRuntime()` in `pocketbase.go`.
fn executable_base_dir_from(arg0: &OsStr) -> PathBuf {
    match Path::new(arg0).parent() {
        Some(parent) => parent.to_path_buf(),
        // `Path::new("")` has no parent; Go returns `"."` for an empty
        // `os.Args[0]` as well. An empty base keeps `join()` relative.
        None => PathBuf::new(),
    }
}

/// Directory taken from the current process's `argv[0]`.
fn executable_base_dir() -> PathBuf {
    std::env::args_os()
        .next()
        .map(|arg0| executable_base_dir_from(&arg0))
        .unwrap_or_default()
}

/// Resolves PocketBase's default data directory: `<argv[0] dir>/pb_data`.
///
/// Matches `DefaultDataDir` in `pocketbase.go`:
///
/// ```go
/// baseDir, _ := inspectRuntime() // filepath.Dir(os.Args[0]) for a built binary
/// filepath.Join(baseDir, "pb_data")
/// ```
///
/// A binary at `/opt/ferrobase/ferrobase` therefore uses
/// `/opt/ferrobase/pb_data` regardless of the current working directory, which
/// is what PocketBase deployments (systemd units, container images) expect.
/// An explicit `--dir` always wins.
#[must_use]
pub fn default_data_dir() -> PathBuf {
    executable_base_dir().join("pb_data")
}

/// Resolves PocketBase's default static directory: `<argv[0] dir>/pb_public`.
///
/// Mirrors `examples/base/main.go`:
///
/// ```go
/// return filepath.Join(os.Args[0], "../pb_public")
/// ```
///
/// which normalizes to the directory containing the PocketBase binary (the
/// symlink when the binary is invoked through one, like Go). A deployment that
/// copies `pb_public` next to the executable therefore keeps serving its static
/// site when swapping PocketBase for Ferrobase.
///
/// Returns `None` only when no arguments are available at all (a pathological
/// process); callers then fall back to `<data_dir>/pb_public`.
#[must_use]
pub fn default_public_dir() -> Option<PathBuf> {
    Some(executable_base_dir().join("pb_public"))
}

impl Config {
    /// Creates a config from explicit values.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>, http_addr: SocketAddr, dev: bool) -> Self {
        let data_dir = data_dir.into();
        let public_dir = default_public_dir().unwrap_or_else(|| data_dir.join("pb_public"));
        Self {
            data_dir,
            http_addr,
            dev,
            encryption_env: None,
            allowed_origins: vec!["*".to_owned()],
            public_dir,
            index_fallback: true,
            query_timeout: DEFAULT_QUERY_TIMEOUT,
            db_busy_timeout: ferrobase_db::DEFAULT_BUSY_TIMEOUT,
            backup_max_download_bytes: ferrobase_jobs::backup::MAX_BACKUP_DOWNLOAD_BYTES,
        }
    }

    /// Sets the `--encryptionEnv` variable *name* (not the key itself).
    #[must_use]
    pub fn with_encryption_env(mut self, env_name: impl Into<String>) -> Self {
        self.encryption_env = Some(env_name.into());
        self
    }

    /// Replaces the CORS allow-list (`--origins`).
    ///
    /// An empty list is treated as `["*"]`, matching `apis.Serve`.
    #[must_use]
    pub fn with_allowed_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let origins: Vec<String> = origins.into_iter().map(Into::into).collect();
        self.allowed_origins = if origins.is_empty() {
            vec!["*".to_owned()]
        } else {
            origins
        };
        self
    }

    /// Sets the directory served at `/` (`--publicDir`).
    #[must_use]
    pub fn with_public_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.public_dir = dir.into();
        self
    }

    /// Enables or disables the SPA `index.html` fallback (`--indexFallback`).
    #[must_use]
    pub fn with_index_fallback(mut self, enabled: bool) -> Self {
        self.index_fallback = enabled;
        self
    }

    /// Sets the remote (S3) backup restore download cap in bytes.
    ///
    /// `0` disables the cap; the default is
    /// [`ferrobase_jobs::backup::MAX_BACKUP_DOWNLOAD_BYTES`] (20 GiB).
    #[must_use]
    pub fn with_backup_max_download_bytes(mut self, bytes: u64) -> Self {
        self.backup_max_download_bytes = bytes;
        self
    }

    /// Applies [`BACKUP_MAX_DOWNLOAD_BYTES_ENV`] when it holds a valid byte
    /// count (`0` disables the cap).
    ///
    /// An unset, empty or malformed value keeps the current/default limit,
    /// mirroring PocketBase's tolerant environment parsing. The variable is
    /// read at startup, so a change requires a process restart (unlike the
    /// settings encryption key, which is read on every load/save).
    #[must_use]
    pub fn with_backup_max_download_bytes_from_env(mut self) -> Self {
        if let Some(bytes) = std::env::var(BACKUP_MAX_DOWNLOAD_BYTES_ENV)
            .ok()
            .as_deref()
            .and_then(parse_backup_max_download_bytes)
        {
            self.backup_max_download_bytes = bytes;
        }
        self
    }

    /// Sets the SELECT lock budget (`--queryTimeout`).
    ///
    /// Zero is normalized to [`DEFAULT_QUERY_TIMEOUT`] like Go's
    /// `BaseAppConfig` handling.
    #[must_use]
    pub fn with_query_timeout(mut self, timeout: Duration) -> Self {
        self.query_timeout = if timeout.is_zero() {
            DEFAULT_QUERY_TIMEOUT
        } else {
            timeout
        };
        self
    }

    /// Sets the SQLite lock wait used by `data.db`/`auxiliary.db`.
    ///
    /// Production keeps PocketBase's fixed 10 s
    /// ([`ferrobase_db::DEFAULT_BUSY_TIMEOUT`]); this builder exists so tests
    /// can force the application-level retry loop to run instead of letting
    /// SQLite block for the whole lock wait.
    #[must_use]
    pub fn with_db_busy_timeout(mut self, timeout: Duration) -> Self {
        self.db_busy_timeout = timeout;
        self
    }

    /// Resolves the current encryption key from the process environment.
    ///
    /// Reads the variable on every call (load/save) like Go's `os.Getenv`, so
    /// an unset or empty variable means plain JSON and a rotated key is picked
    /// up without restarting.
    #[must_use]
    pub fn settings_encryption(&self) -> SettingsEncryption {
        SettingsEncryption::resolve(self.encryption_env.as_deref())
    }
}

/// Configuration errors.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    /// The `--http` value could not be parsed as a socket address.
    #[error("invalid http address `{value}`: {reason}")]
    InvalidHttpAddr {
        /// Original value.
        value: String,
        /// Underlying parse error.
        reason: String,
    },
}

/// Parses PocketBase's `--http` format.
///
/// Accepts `127.0.0.1:8090`, `0.0.0.0:8090`, `[::1]:8090`, and the shorthand
/// `:8090` (which binds all interfaces like PocketBase does).
pub fn parse_http_addr(value: &str) -> Result<SocketAddr, ConfigError> {
    let normalized = match value.strip_prefix(':') {
        Some(port) => format!("0.0.0.0:{port}"),
        None => value.to_owned(),
    };

    normalized
        .parse::<SocketAddr>()
        .map_err(|err| ConfigError::InvalidHttpAddr {
            value: value.to_owned(),
            reason: err.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn parses_full_addr() {
        assert_eq!(
            parse_http_addr("127.0.0.1:8090").unwrap(),
            "127.0.0.1:8090".parse().unwrap()
        );
    }

    #[test]
    fn parses_port_shorthand() {
        assert_eq!(
            parse_http_addr(":8090").unwrap(),
            "0.0.0.0:8090".parse().unwrap()
        );
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_http_addr("not-an-addr").is_err());
    }

    #[test]
    fn default_config_keeps_settings_plain() {
        let config = Config::new("pb_data", "127.0.0.1:8090".parse().unwrap(), false);
        assert_eq!(config.encryption_env, None);
        assert!(!config.settings_encryption().is_enabled());
    }

    #[test]
    fn encryption_env_name_is_resolved_from_the_environment() {
        // `PATH` always exists; this avoids mutating the process environment
        // while still proving the flag stores a name, not the key value.
        let config = Config::new("pb_data", "127.0.0.1:8090".parse().unwrap(), false)
            .with_encryption_env("PATH");
        assert_eq!(config.encryption_env.as_deref(), Some("PATH"));

        let encryption = config.settings_encryption();
        assert!(encryption.key().is_some());
        assert!(encryption.is_enabled());
    }

    #[test]
    fn unset_encryption_env_resolves_to_no_key() {
        let config = Config::new("pb_data", "127.0.0.1:8090".parse().unwrap(), false)
            .with_encryption_env("FERROBASE_TEST_UNSET_ENCRYPTION_ENV");
        assert_eq!(config.settings_encryption().key(), None);
    }

    #[test]
    fn serve_defaults_match_pocketbase() {
        let config = Config::new("pb_data", "127.0.0.1:8090".parse().unwrap(), false);
        assert_eq!(config.allowed_origins, vec!["*"]);
        // PocketBase's default static dir is `<argv[0] dir>/pb_public`
        // (`examples/base/main.go:defaultPublicDir`), not `<data dir>/pb_public`.
        assert_eq!(config.public_dir, default_public_dir().unwrap());
        assert!(config.index_fallback);
        assert_eq!(config.query_timeout, Duration::from_secs(30));
    }

    #[test]
    fn executable_base_dir_matches_go_filepath_dir() {
        // Absolute and relative argv[0] keep their directory.
        assert_eq!(
            executable_base_dir_from(OsStr::new("/opt/pb/ferrobase")),
            PathBuf::from("/opt/pb")
        );
        assert_eq!(
            executable_base_dir_from(OsStr::new("bin/ferrobase")),
            PathBuf::from("bin")
        );
        // A bare name (PATH lookup) has no directory part, like
        // `filepath.Dir("ferrobase") == "."`, so the path stays relative.
        assert_eq!(
            executable_base_dir_from(OsStr::new("ferrobase")),
            PathBuf::new()
        );
        assert_eq!(executable_base_dir_from(OsStr::new("")), PathBuf::new());
        // The root directory and a single-segment absolute path.
        assert_eq!(
            executable_base_dir_from(OsStr::new("/ferrobase")),
            PathBuf::from("/")
        );
        // `./ferrobase` keeps the explicit current-directory component.
        assert_eq!(
            executable_base_dir_from(OsStr::new("./ferrobase")),
            PathBuf::from(".")
        );
    }

    #[test]
    fn default_data_dir_is_next_to_argv0() {
        let base = executable_base_dir();
        assert_eq!(default_data_dir(), base.join("pb_data"));
        assert_eq!(default_public_dir(), Some(base.join("pb_public")));

        // A bare binary name stays relative (`pb_data`), like Go's
        // `filepath.Join(".", "pb_data")`.
        assert_eq!(
            executable_base_dir_from(OsStr::new("ferrobase")).join("pb_data"),
            PathBuf::from("pb_data")
        );
        // An absolute invocation anchors next to the binary even when the
        // current working directory is elsewhere.
        assert_eq!(
            executable_base_dir_from(OsStr::new("/srv/ferrobase/ferrobase")).join("pb_data"),
            PathBuf::from("/srv/ferrobase/pb_data")
        );
    }

    #[test]
    fn serve_builders_override_defaults() {
        let config = Config::new("/tmp/fb", "127.0.0.1:8090".parse().unwrap(), true)
            .with_allowed_origins(["https://a.example", "https://*.example"])
            .with_public_dir("/srv/www")
            .with_index_fallback(false)
            .with_query_timeout(Duration::from_secs(7));

        assert_eq!(
            config.allowed_origins,
            vec!["https://a.example", "https://*.example"]
        );
        assert_eq!(config.public_dir, PathBuf::from("/srv/www"));
        assert!(!config.index_fallback);
        assert_eq!(config.query_timeout, Duration::from_secs(7));
    }

    #[test]
    fn backup_download_cap_defaults_and_parses() {
        let config = Config::new("pb_data", "127.0.0.1:8090".parse().unwrap(), false);
        assert_eq!(
            config.backup_max_download_bytes,
            ferrobase_jobs::backup::MAX_BACKUP_DOWNLOAD_BYTES
        );
        assert_eq!(config.backup_max_download_bytes, 20 * 1024 * 1024 * 1024);

        assert_eq!(parse_backup_max_download_bytes("0"), Some(0));
        assert_eq!(parse_backup_max_download_bytes(" 42 "), Some(42));
        assert_eq!(parse_backup_max_download_bytes(""), None);
        assert_eq!(parse_backup_max_download_bytes("-1"), None);
        assert_eq!(parse_backup_max_download_bytes("20GiB"), None);

        let configured = Config::new("pb_data", "127.0.0.1:8090".parse().unwrap(), false)
            .with_backup_max_download_bytes(1024);
        assert_eq!(configured.backup_max_download_bytes, 1024);
    }

    #[test]
    fn empty_origins_and_zero_timeout_fall_back_to_defaults() {
        let config = Config::new("pb_data", "127.0.0.1:8090".parse().unwrap(), false)
            .with_allowed_origins(Vec::<String>::new())
            .with_query_timeout(Duration::ZERO);
        assert_eq!(config.allowed_origins, vec!["*"]);
        assert_eq!(config.query_timeout, DEFAULT_QUERY_TIMEOUT);
    }
}
