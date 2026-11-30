//! Connection lifetime: idle timeout and maximum lifetime.
//!
//! `realtimeConnect` in `apis/realtime.go` starts two timers right after the
//! `PB_CONNECT` frame is delivered:
//!
//! - an **idle timer** (`IdleTimeout`, default **5 minutes**) that is reset
//!   every time a message is successfully delivered;
//! - a **max lifetime timer** (`MaxTimeout`, default **30 minutes**) that is
//!   never reset, so connections are periodically recycled.
//!
//! When either fires the request is cancelled, the connection task returns and
//! the deferred `Unregister` removes the client from the broker. The timers are
//! configurable per connection through `RealtimeConnectRequestEvent`.
//!
//! [`ClientSession`] is a small state machine the API layer drives from its
//! connection loop:
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use ferrobase_realtime::{Broker, Client, ClientSession};
//! # async fn run(broker: Arc<Broker>, client: Arc<Client>) {
//! let mut session = ClientSession::defaults();
//! let mut messages = client.take_receiver().expect("receiver");
//!
//! loop {
//!     tokio::select! {
//!         expiry = session.wait_expiry() => {
//!             // `expiry` is `Some(reason)` for idle/max, `None` after `close()`.
//!             break;
//!         }
//!         message = messages.recv() => match message {
//!             Some(message) => {
//!                 // ... write `message.to_sse_bytes(client.id())` to the socket ...
//!                 session.touch(); // reset the idle timer, like Go
//!             }
//!             None => break, // client discarded / channel closed
//!         },
//!     }
//! }
//!
//! broker.unregister(client.id());
//! # }
//! ```
//!
//! # Cancel safety
//!
//! [`ClientSession::wait_expiry`] only mutates [`ClientSession::state`] when it
//! returns, and it creates a fresh `sleep_until` future on every call. Dropping
//! the future (for example when another `tokio::select!` branch wins) is
//! therefore safe: no timer state is lost and the next call re-computes the
//! deadline from [`ClientSession::next_deadline`]. Call [`ClientSession::touch`]
//! after every successful delivery to restart the idle window.

use std::time::Duration;

use tokio::time::{Instant, sleep_until};

/// Default idle timeout: 5 minutes (`connectEvent.IdleTimeout` in Go).
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Default maximum connection lifetime: 30 minutes
/// (`connectEvent.MaxTimeout` in Go).
pub const DEFAULT_MAX_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Why a realtime connection reached the end of its lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionExpiry {
    /// No message was delivered within the idle timeout.
    IdleTimeout,
    /// The connection reached its maximum lifetime, even if active.
    MaxLifetime,
}

impl SessionExpiry {
    /// Stable lowercase name, useful for logs and close reasons.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::IdleTimeout => "idle_timeout",
            Self::MaxLifetime => "max_lifetime",
        }
    }
}

/// Lifecycle state of a [`ClientSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionState {
    /// The connection is open and both timers are running.
    Active,
    /// A timer fired; the connection must be closed.
    Expired(SessionExpiry),
    /// The API layer closed the session explicitly (`close()`), e.g. because
    /// the HTTP request was cancelled.
    Closed,
}

/// Idle/max-lifetime state machine for one realtime connection.
///
/// The API layer creates one session per `GET /api/realtime` request and drives
/// it from the connection loop (see the [module docs](self)).
#[derive(Debug, Clone)]
pub struct ClientSession {
    idle_timeout: Duration,
    max_timeout: Duration,
    started_at: Instant,
    last_activity: Instant,
    state: SessionState,
}

impl ClientSession {
    /// Creates a session starting now with explicit timeouts.
    pub fn new(idle_timeout: Duration, max_timeout: Duration) -> Self {
        let now = Instant::now();
        Self {
            idle_timeout,
            max_timeout,
            started_at: now,
            last_activity: now,
            state: SessionState::Active,
        }
    }

    /// Creates a session with PocketBase's defaults (5 min idle, 30 min max).
    pub fn defaults() -> Self {
        Self::new(DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_TIMEOUT)
    }

    /// The configured idle timeout.
    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    /// The configured maximum lifetime.
    pub fn max_timeout(&self) -> Duration {
        self.max_timeout
    }

    /// When the session was created.
    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    /// When a message was last delivered (initially the creation time).
    pub fn last_activity(&self) -> Instant {
        self.last_activity
    }

    /// Current lifecycle state.
    pub fn state(&self) -> SessionState {
        self.state
    }

    /// Returns `true` while the session is [`SessionState::Active`].
    pub fn is_active(&self) -> bool {
        self.state == SessionState::Active
    }

    /// Returns the expiry reason once the session stopped, if it expired (as
    /// opposed to being closed explicitly).
    pub fn expiry(&self) -> Option<SessionExpiry> {
        match self.state {
            SessionState::Expired(expiry) => Some(expiry),
            SessionState::Active | SessionState::Closed => None,
        }
    }

    /// Resets the idle timer after a delivered message.
    ///
    /// Does nothing once the session is no longer active, so a late message
    /// cannot resurrect an expired connection.
    pub fn touch(&mut self) {
        self.touch_at(Instant::now());
    }

    /// [`ClientSession::touch`] with an explicit clock, for deterministic tests.
    pub fn touch_at(&mut self, now: Instant) {
        if self.state != SessionState::Active {
            return;
        }
        self.last_activity = now.max(self.started_at);
    }

    /// Closes the session explicitly (request cancelled, handler error, ...).
    ///
    /// Overrides any previous expiry reason.
    pub fn close(&mut self) {
        self.state = SessionState::Closed;
    }

    /// Returns `true` once the session is [`SessionState::Closed`].
    pub fn is_closed(&self) -> bool {
        self.state == SessionState::Closed
    }

    /// Deadline of the idle timer.
    pub fn idle_deadline(&self) -> Instant {
        self.last_activity + self.idle_timeout
    }

    /// Deadline of the maximum-lifetime timer.
    pub fn max_deadline(&self) -> Instant {
        self.started_at + self.max_timeout
    }

    /// The earlier of [`ClientSession::idle_deadline`] and
    /// [`ClientSession::max_deadline`].
    pub fn next_deadline(&self) -> Instant {
        self.idle_deadline().min(self.max_deadline())
    }

    /// Time left until the idle timer fires (zero once elapsed).
    pub fn remaining_idle(&self, now: Instant) -> Duration {
        self.idle_deadline().saturating_duration_since(now)
    }

    /// Time left until the max-lifetime timer fires (zero once elapsed).
    pub fn remaining_max(&self, now: Instant) -> Duration {
        self.max_deadline().saturating_duration_since(now)
    }

    /// Pure check: which timer has elapsed at `now`, if any.
    ///
    /// The max lifetime wins when both deadlines have passed, which makes the
    /// state machine deterministic (Go's `select` would pick either timer).
    /// Returns `None` once the session is no longer active.
    pub fn expiry_at(&self, now: Instant) -> Option<SessionExpiry> {
        if self.state != SessionState::Active {
            return None;
        }
        if now >= self.max_deadline() {
            return Some(SessionExpiry::MaxLifetime);
        }
        if now >= self.idle_deadline() {
            return Some(SessionExpiry::IdleTimeout);
        }
        None
    }

    /// Applies [`ClientSession::expiry_at`] to the state machine and transitions
    /// to [`SessionState::Expired`] when a timer elapsed.
    pub fn expire_now(&mut self, now: Instant) -> Option<SessionExpiry> {
        let expiry = self.expiry_at(now)?;
        self.state = SessionState::Expired(expiry);
        Some(expiry)
    }

    /// Waits until the session expires or is closed.
    ///
    /// Returns `Some(reason)` when a timer fired and `None` when the session was
    /// closed with [`ClientSession::close`]. If the session already expired this
    /// returns immediately.
    ///
    /// # Cancel safety
    ///
    /// The future is cancel-safe: it never leaves a partial timer update behind,
    /// and every call sleeps until the freshly computed
    /// [`ClientSession::next_deadline`]. See the [module docs](self).
    pub async fn wait_expiry(&mut self) -> Option<SessionExpiry> {
        loop {
            match self.state {
                SessionState::Expired(expiry) => return Some(expiry),
                SessionState::Closed => return None,
                SessionState::Active => {}
            }

            if let Some(expiry) = self.expire_now(Instant::now()) {
                return Some(expiry);
            }

            // `next_deadline` is an owned value: the borrow of `self` ends
            // before the await, so the sleep future holds no reference to the
            // session. That is what makes cancellation safe.
            let deadline = self.next_deadline();
            sleep_until(deadline).await;
        }
    }
}

impl Default for ClientSession {
    fn default() -> Self {
        Self::defaults()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    #[test]
    fn defaults_match_pocketbase_constants() {
        let session = ClientSession::defaults();

        assert_eq!(session.idle_timeout(), Duration::from_secs(300));
        assert_eq!(session.max_timeout(), Duration::from_secs(1800));
        assert!(session.is_active());
        assert_eq!(session.expiry(), None);
        assert_eq!(DEFAULT_IDLE_TIMEOUT, Duration::from_secs(5 * 60));
        assert_eq!(DEFAULT_MAX_TIMEOUT, Duration::from_secs(30 * 60));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_timeout_expires_and_touch_resets_it() {
        let mut session = ClientSession::new(Duration::from_secs(100), Duration::from_secs(10_000));

        advance(Duration::from_secs(99)).await;
        assert_eq!(session.expiry_at(Instant::now()), None);

        session.touch();
        advance(Duration::from_secs(99)).await;
        assert_eq!(session.expiry_at(Instant::now()), None);

        advance(Duration::from_secs(2)).await;
        assert_eq!(
            session.expiry_at(Instant::now()),
            Some(SessionExpiry::IdleTimeout)
        );

        let expiry = session.wait_expiry().await;
        assert_eq!(expiry, Some(SessionExpiry::IdleTimeout));
        assert_eq!(
            session.state(),
            SessionState::Expired(SessionExpiry::IdleTimeout)
        );
        assert_eq!(session.expiry(), Some(SessionExpiry::IdleTimeout));
        assert_eq!(SessionExpiry::IdleTimeout.as_str(), "idle_timeout");
    }

    #[tokio::test(start_paused = true)]
    async fn max_lifetime_is_not_reset_by_touch() {
        let mut session = ClientSession::new(Duration::from_secs(60), Duration::from_secs(100));

        for _ in 0..5 {
            advance(Duration::from_secs(19)).await;
            session.touch();
        }
        // 95s elapsed: idle is fresh, max is close.
        assert_eq!(session.expiry_at(Instant::now()), None);

        advance(Duration::from_secs(5)).await;
        assert_eq!(
            session.expiry_at(Instant::now()),
            Some(SessionExpiry::MaxLifetime)
        );
        assert_eq!(
            session.wait_expiry().await,
            Some(SessionExpiry::MaxLifetime)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn max_lifetime_wins_when_both_timers_elapsed() {
        let mut session = ClientSession::new(Duration::from_secs(10), Duration::from_secs(20));

        advance(Duration::from_secs(30)).await;
        assert_eq!(
            session.expire_now(Instant::now()),
            Some(SessionExpiry::MaxLifetime)
        );
        assert_eq!(
            session.wait_expiry().await,
            Some(SessionExpiry::MaxLifetime)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_expiry_is_cancel_safe() {
        let mut session = ClientSession::defaults();

        // A competing branch wins: wait_expiry is dropped before its deadline.
        let timeout = tokio::time::timeout(Duration::from_secs(1), session.wait_expiry()).await;
        assert!(timeout.is_err());
        assert!(
            session.is_active(),
            "cancelled wait must not expire the session"
        );

        // The next call still observes the original deadline.
        let expiry = session.wait_expiry().await;
        assert_eq!(expiry, Some(SessionExpiry::IdleTimeout));
    }

    #[tokio::test(start_paused = true)]
    async fn close_finishes_wait_expiry_without_expiry() {
        let mut session = ClientSession::defaults();
        session.close();

        assert!(session.is_closed());
        assert_eq!(session.expiry(), None);
        assert_eq!(session.wait_expiry().await, None);

        // touch after close is a no-op.
        session.touch();
        assert!(session.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn zero_timeouts_expire_immediately() {
        let mut session = ClientSession::new(Duration::ZERO, Duration::ZERO);

        assert_eq!(
            session.wait_expiry().await,
            Some(SessionExpiry::MaxLifetime)
        );
        assert_eq!(SessionExpiry::MaxLifetime.as_str(), "max_lifetime");
    }
}
