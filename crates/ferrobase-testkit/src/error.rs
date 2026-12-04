//! Error type shared by the fixture, auth, SSE and multipart helpers.

use std::fmt;

use crate::Reply;

/// Result alias used by the fixture, auth, SSE and multipart helpers.
pub type FixtureResult<T> = Result<T, FixtureError>;

/// Failure raised while building a [`crate::Fixture`], seeding a record or
/// driving one of the protocol clients.
#[derive(Debug)]
pub enum FixtureError {
    /// The temporary directory, socket or stream I/O failed.
    Io(std::io::Error),
    /// App bootstrap failed.
    Core(ferrobase_core::Error),
    /// A local SQLite seed/lookup step failed.
    Database(String),
    /// A header value could not be constructed from the given token.
    Header(String),
    /// The fixture was asked to do something it cannot (for example re-seed a
    /// superuser with a different password).
    Configuration(String),
    /// A helper request answered a non-success status.
    Http {
        /// HTTP method of the failed request.
        method: String,
        /// Request path (without the server's base URL).
        path: String,
        /// HTTP status of the response.
        status: u16,
        /// Response body, for the assertion message.
        body: String,
    },
    /// A response was missing a field the helper needs.
    Missing {
        /// What was expected (for example `"auth token"`).
        what: &'static str,
        /// Response body that lacked it.
        body: String,
    },
    /// The `GET /api/realtime` handshake did not produce an SSE stream.
    Stream {
        /// HTTP status of the handshake response.
        status: u16,
        /// Response head (headers) of the handshake.
        detail: String,
    },
}

impl fmt::Display for FixtureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "fixture I/O error: {error}"),
            Self::Core(error) => write!(formatter, "fixture app error: {error}"),
            Self::Database(error) => write!(formatter, "fixture database error: {error}"),
            Self::Header(error) => write!(formatter, "fixture header error: {error}"),
            Self::Configuration(error) => write!(formatter, "fixture configuration error: {error}"),
            Self::Http {
                method,
                path,
                status,
                body,
            } => write!(
                formatter,
                "{method} {path} answered {status} (expected 2xx): {body}"
            ),
            Self::Missing { what, body } => {
                write!(formatter, "the response carries no {what}: {body}")
            }
            Self::Stream { status, detail } => write!(
                formatter,
                "GET /api/realtime answered {status} instead of an SSE stream: {detail}"
            ),
        }
    }
}

impl std::error::Error for FixtureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Core(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for FixtureError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ferrobase_core::Error> for FixtureError {
    fn from(error: ferrobase_core::Error) -> Self {
        Self::Core(error)
    }
}

/// Wraps a non-success [`Reply`] into [`FixtureError::Http`].
pub(crate) fn http_error(method: &str, path: &str, reply: &Reply) -> FixtureError {
    FixtureError::Http {
        method: method.to_owned(),
        path: path.to_owned(),
        status: reply.status.as_u16(),
        body: reply.text(),
    }
}

/// Returns `reply` when it is a 2xx response, or the matching HTTP error.
pub(crate) fn require_ok(reply: Reply, method: &str, path: &str) -> FixtureResult<Reply> {
    if reply.status.is_success() {
        Ok(reply)
    } else {
        Err(http_error(method, path, &reply))
    }
}
