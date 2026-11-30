//! Application configuration and CLI-compatible address parsing.

use std::net::SocketAddr;
use std::path::PathBuf;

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
}

impl Config {
    /// Creates a config from explicit values.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>, http_addr: SocketAddr, dev: bool) -> Self {
        Self {
            data_dir: data_dir.into(),
            http_addr,
            dev,
        }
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
}
