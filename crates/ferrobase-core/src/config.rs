//! Application configuration and CLI-compatible address parsing.

use std::net::SocketAddr;
use std::path::PathBuf;

use crate::settings::SettingsEncryption;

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
}

impl Config {
    /// Creates a config from explicit values.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>, http_addr: SocketAddr, dev: bool) -> Self {
        Self {
            data_dir: data_dir.into(),
            http_addr,
            dev,
            encryption_env: None,
        }
    }

    /// Sets the `--encryptionEnv` variable *name* (not the key itself).
    #[must_use]
    pub fn with_encryption_env(mut self, env_name: impl Into<String>) -> Self {
        self.encryption_env = Some(env_name.into());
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
}
