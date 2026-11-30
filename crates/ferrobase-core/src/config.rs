//! Application configuration and CLI-compatible address parsing.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::settings::SettingsEncryption;

/// PocketBase's default `--queryTimeout` (`core.DefaultQueryTimeout`).
pub const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Directory holding `data.db`, storage, backups and logs.
    ///
    /// Defaults to `pb_data` to remain drop-in compatible with PocketBase.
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
    /// Defaults to PocketBase's `<executable dir>/pb_public`
    /// (`examples/base/main.go:defaultPublicDir`, which resolves
    /// `filepath.Join(os.Args[0], "../pb_public")`). A missing directory behaves
    /// like an empty one: every lookup 404s (or falls back to `index.html`).
    pub public_dir: PathBuf,
    /// Whether missing static files fall back to the public `index.html`
    /// (`--indexFallback`, default `true`).
    pub index_fallback: bool,
    /// Budget for a SELECT to wait on a SQLite lock (`--queryTimeout`).
    ///
    /// PocketBase implements this as a retry deadline around SELECT execution
    /// (`execLockRetry` in `core/db_retry.go`). Ferrobase documents the
    /// equivalent as the SQLite `busy_timeout` applied to its data.db
    /// connections, the native mechanism for waiting on a competing writer; it
    /// does not cancel CPU-bound queries.
    pub query_timeout: Duration,
}

/// Resolves PocketBase's default static directory: `<executable dir>/pb_public`.
///
/// Mirrors `examples/base/main.go`:
///
/// ```go
/// return filepath.Join(os.Args[0], "../pb_public")
/// ```
///
/// which normalizes to the directory containing the PocketBase binary. A
/// deployment that copies `pb_public` next to the executable therefore keeps
/// serving its static site when swapping PocketBase for Ferrobase.
///
/// Returns `None` when the executable path cannot be resolved; callers then
/// fall back to `<data_dir>/pb_public`.
#[must_use]
pub fn default_public_dir() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let dir = executable.parent()?;
    Some(dir.join("pb_public"))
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
        // PocketBase's default static dir is `<executable dir>/pb_public`
        // (`examples/base/main.go:defaultPublicDir`), not `<data dir>/pb_public`.
        let exe_dir = std::env::current_exe()
            .expect("test executable")
            .parent()
            .expect("test executable dir")
            .to_path_buf();
        assert_eq!(config.public_dir, exe_dir.join("pb_public"));
        assert_eq!(config.public_dir, default_public_dir().unwrap());
        assert!(config.index_fallback);
        assert_eq!(config.query_timeout, Duration::from_secs(30));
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
    fn empty_origins_and_zero_timeout_fall_back_to_defaults() {
        let config = Config::new("pb_data", "127.0.0.1:8090".parse().unwrap(), false)
            .with_allowed_origins(Vec::<String>::new())
            .with_query_timeout(Duration::ZERO);
        assert_eq!(config.allowed_origins, vec!["*"]);
        assert_eq!(config.query_timeout, DEFAULT_QUERY_TIMEOUT);
    }
}
