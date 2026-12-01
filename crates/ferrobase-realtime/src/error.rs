//! Typed errors for the realtime crate.
//!
//! The variants mirror the failure modes of PocketBase's
//! `tools/subscriptions` package and `apis/realtime.go`. They are intentionally
//! transport agnostic: the HTTP layer converts them into PocketBase's
//! `{"status":...,"message":...,"data":{}}` envelope.

use thiserror::Error;

use crate::form::{MAX_CLIENT_ID_LENGTH, MAX_SUBSCRIPTION_LENGTH, MAX_SUBSCRIPTIONS};
use crate::message::Message;

/// Error returned when a message cannot be enqueued for a client.
///
/// The [`Message`] payload is given back for [`SendError::Full`] and
/// [`SendError::Closed`] so callers can retry it or account for it.
#[derive(Debug, Error)]
pub enum SendError {
    /// The client was discarded (connection closed); messages are dropped by
    /// design, matching Go's "graceful" channel-send after `Discard()`.
    #[error("client {client_id} has been discarded")]
    Discarded {
        /// Id of the affected client.
        client_id: String,
    },

    /// The client's bounded channel is full (slow or stalled consumer).
    ///
    /// PocketBase uses an unbuffered Go channel and blocks `Send`; Ferrobase
    /// keeps a small buffer for burst absorption and surfaces the full channel
    /// so the broker can apply the configured
    /// [`crate::broker::SlowClientPolicy`] (waiting by default).
    #[error("client {client_id} has a full message channel")]
    Full {
        /// Id of the affected client.
        client_id: String,
        /// The message that could not be enqueued.
        message: Message,
    },

    /// The configured bounded slow-client wait expired.
    ///
    /// Only produced when a broker opts into
    /// [`crate::broker::Broker::with_wait_timeout`]; the default wait is
    /// unbounded, exactly like PocketBase. The undelivered message is not
    /// returned because the timed-out future owned it.
    #[error("client {client_id} did not accept the message before the wait deadline")]
    TimedOut {
        /// Id of the affected client.
        client_id: String,
    },

    /// The receiving end is gone (the connection task ended or the receiver
    /// was dropped).
    #[error("client {client_id} message channel is closed")]
    Closed {
        /// Id of the affected client.
        client_id: String,
        /// The message that could not be enqueued.
        message: Message,
    },
}

impl SendError {
    /// Returns the id of the client that rejected the message.
    pub fn client_id(&self) -> &str {
        match self {
            Self::Discarded { client_id }
            | Self::Full { client_id, .. }
            | Self::TimedOut { client_id }
            | Self::Closed { client_id, .. } => client_id,
        }
    }

    /// Returns `true` when the failure was caused by a full channel.
    pub fn is_full(&self) -> bool {
        matches!(self, Self::Full { .. })
    }

    /// Returns `true` when the broker's opt-in wait deadline expired.
    pub fn is_timed_out(&self) -> bool {
        matches!(self, Self::TimedOut { .. })
    }

    /// Returns `true` when the client has been discarded.
    pub fn is_discarded(&self) -> bool {
        matches!(self, Self::Discarded { .. })
    }

    /// Returns `true` when the receiving end of the channel is gone.
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed { .. })
    }

    /// Recovers the undelivered message, when the variant carries one.
    pub fn into_message(self) -> Option<Message> {
        match self {
            Self::Discarded { .. } | Self::TimedOut { .. } => None,
            Self::Full { message, .. } | Self::Closed { message, .. } => Some(message),
        }
    }
}

/// Error returned by [`crate::broker::Broker`] operations.
#[derive(Debug, Error)]
pub enum BrokerError {
    /// No registered client exists for the requested id.
    ///
    /// The message matches Go's
    /// `fmt.Errorf("no client associated with connection ID %q", clientId)`.
    #[error("no client associated with connection ID {client_id:?}")]
    ClientNotFound {
        /// The unknown client id.
        client_id: String,
    },

    /// The client tries to change from one authenticated record to another.
    ///
    /// PocketBase only allows a guest-to-authenticated upgrade; any other auth
    /// change is rejected with `403 Forbidden`.
    #[error("the current and the previous request authorization don't match")]
    AuthMismatch,

    /// A direct message could not be enqueued.
    #[error(transparent)]
    Send(#[from] SendError),
}

impl BrokerError {
    /// Returns the HTTP status code PocketBase uses for this error.
    pub fn status(&self) -> u16 {
        match self {
            Self::ClientNotFound { .. } => 404,
            Self::AuthMismatch => 403,
            Self::Send(error) => match error {
                SendError::Full { .. } | SendError::TimedOut { .. } => 503,
                SendError::Discarded { .. } | SendError::Closed { .. } => 410,
            },
        }
    }
}

/// A `POST /api/realtime` subscription payload validation error.
///
/// Reproduces `realtimeSubscribeForm.validate` from `apis/realtime.go`:
/// `clientId` is required and 1..=255 characters, `subscriptions` has at most
/// 1000 entries and each entry is at most 2500 characters (empty entries are
/// allowed by validation and ignored by
/// [`crate::client::Client::subscribe`]). Go's `validation.Length` counts
/// runes, so these limits are character counts, not byte counts.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValidationError {
    /// `clientId` is empty.
    #[error("clientId cannot be blank.")]
    ClientIdRequired,

    /// `clientId` is longer than 255 characters.
    #[error("clientId must be between 1 and {MAX_CLIENT_ID_LENGTH} in length.")]
    ClientIdTooLong {
        /// Actual character count.
        len: usize,
    },

    /// More than 1000 subscription entries were submitted.
    #[error("subscriptions must be between 0 and {MAX_SUBSCRIPTIONS} in length.")]
    TooManySubscriptions {
        /// Actual number of entries.
        len: usize,
    },

    /// A single subscription topic is longer than 2500 characters.
    #[error("subscriptions[{index}] must be between 0 and {MAX_SUBSCRIPTION_LENGTH} in length.")]
    SubscriptionTooLong {
        /// Zero-based index inside `subscriptions`.
        index: usize,
        /// Actual character count.
        len: usize,
    },
}

impl ValidationError {
    /// PocketBase form field that failed validation.
    pub fn field(&self) -> &'static str {
        match self {
            Self::ClientIdRequired | Self::ClientIdTooLong { .. } => "clientId",
            Self::TooManySubscriptions { .. } | Self::SubscriptionTooLong { .. } => "subscriptions",
        }
    }

    /// PocketBase validation error code.
    ///
    /// Mirrors the codes produced by `ozzo-validation`'s `Length` rule:
    /// a `0..=max` range reports `validation_length_too_long`, a positive
    /// `min..=max` range reports `validation_length_out_of_range`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ClientIdRequired => "validation_required",
            Self::ClientIdTooLong { .. } => "validation_length_out_of_range",
            Self::TooManySubscriptions { .. } | Self::SubscriptionTooLong { .. } => {
                "validation_length_too_long"
            }
        }
    }

    /// PocketBase validation error message (sentenized by the API envelope).
    pub fn message(&self) -> String {
        match self {
            Self::ClientIdRequired => "Cannot be blank.".to_owned(),
            Self::ClientIdTooLong { .. } => {
                format!("The length must be between 1 and {MAX_CLIENT_ID_LENGTH}.")
            }
            Self::TooManySubscriptions { .. } => {
                format!("The length must be no more than {MAX_SUBSCRIPTIONS}.")
            }
            Self::SubscriptionTooLong { .. } => {
                format!("The length must be no more than {MAX_SUBSCRIPTION_LENGTH}.")
            }
        }
    }

    /// `params` map of the `validation_length_*` errors (`{min, max}`).
    pub fn length_bounds(&self) -> Option<(usize, usize)> {
        match self {
            Self::ClientIdRequired => None,
            Self::ClientIdTooLong { .. } => Some((1, MAX_CLIENT_ID_LENGTH)),
            Self::TooManySubscriptions { .. } => Some((0, MAX_SUBSCRIPTIONS)),
            Self::SubscriptionTooLong { .. } => Some((0, MAX_SUBSCRIPTION_LENGTH)),
        }
    }

    /// Index of the offending subscription entry, when applicable.
    pub fn index(&self) -> Option<usize> {
        match self {
            Self::SubscriptionTooLong { index, .. } => Some(*index),
            _ => None,
        }
    }

    /// HTTP status PocketBase attaches to this error (always `400`).
    pub fn status(&self) -> u16 {
        400
    }
}

/// Error returned while constructing the [`crate::sse`] adapter.
#[cfg(feature = "axum")]
#[derive(Debug, Error)]
pub enum SseError {
    /// [`crate::client::Client::take_receiver`] was already called, so the
    /// client is already owned by another connection/stream.
    #[error("realtime receiver for client {client_id} has already been taken")]
    ReceiverAlreadyTaken {
        /// Id of the affected client.
        client_id: String,
    },

    /// The initial `PB_CONNECT` frame could not be enqueued.
    #[error("failed to enqueue PB_CONNECT for client {client_id}: {source}")]
    ConnectMessage {
        /// Id of the affected client.
        client_id: String,
        /// Underlying channel error.
        #[source]
        source: SendError,
    },
}
