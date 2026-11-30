//! In-memory mailer used by tests and by integration code that must never send
//! real mail (development mode, contract tests).

use std::sync::Mutex;

use async_trait::async_trait;

use crate::error::{JobsError, Result};
use crate::mailer::Mailer;
use crate::mailer::message::Message;

/// Captures every message instead of sending it.
///
/// ```
/// # async fn example() {
/// use ferrobase_jobs::mailer::{Mailer, MemoryMailer, Message};
///
/// let mailer = MemoryMailer::new();
/// mailer
///     .send(&Message::new().with_from("a@example.com").with_to("b@example.com"))
///     .await
///     .unwrap();
///
/// assert_eq!(mailer.count(), 1);
/// assert_eq!(mailer.last().unwrap().to[0].address, "b@example.com");
/// # }
/// ```
#[derive(Debug, Default)]
pub struct MemoryMailer {
    sent: Mutex<Vec<Message>>,
    failure: Mutex<Option<String>>,
}

impl MemoryMailer {
    /// Creates an empty in-memory mailer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a copy of every message sent so far, in order.
    pub fn sent(&self) -> Vec<Message> {
        self.lock_sent().clone()
    }

    /// Returns the most recently sent message.
    pub fn last(&self) -> Option<Message> {
        self.lock_sent().last().cloned()
    }

    /// Number of captured messages.
    pub fn count(&self) -> usize {
        self.lock_sent().len()
    }

    /// Returns `true` when no message was sent.
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// Drops every captured message.
    pub fn clear(&self) {
        self.lock_sent().clear();
    }

    /// Makes every subsequent [`Mailer::send`] fail with the given message,
    /// until [`MemoryMailer::clear_failure`] is called.
    pub fn fail_with(&self, error: impl Into<String>) {
        *self
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.into());
    }

    /// Stops failing sends.
    pub fn clear_failure(&self) {
        *self
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn lock_sent(&self) -> std::sync::MutexGuard<'_, Vec<Message>> {
        self.sent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl Mailer for MemoryMailer {
    async fn send(&self, message: &Message) -> Result<()> {
        if let Some(error) = self
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return Err(JobsError::Mail(error));
        }

        if message.from.address.trim().is_empty() {
            return Err(JobsError::Mail(
                "message From address is required".to_string(),
            ));
        }
        if !message.has_recipients() {
            return Err(JobsError::Mail(
                "message must have at least one recipient".to_string(),
            ));
        }

        self.lock_sent().push(message.clone());
        Ok(())
    }

    fn name(&self) -> &'static str {
        "memory"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_message() -> Message {
        Message::new()
            .with_from(("Support", "support@example.com"))
            .with_to("user@example.com")
            .with_subject("Hello")
            .with_text("body")
    }

    #[tokio::test]
    async fn captures_messages_in_order() {
        let mailer = MemoryMailer::new();
        assert!(mailer.is_empty());

        mailer.send(&sample_message()).await.unwrap();
        mailer
            .send(&sample_message().with_subject("Second"))
            .await
            .unwrap();

        assert_eq!(mailer.count(), 2);
        assert_eq!(mailer.last().unwrap().subject, "Second");
        assert_eq!(mailer.sent()[0].subject, "Hello");

        mailer.clear();
        assert!(mailer.is_empty());
    }

    #[tokio::test]
    async fn validates_and_can_fail_on_demand() {
        let mailer = MemoryMailer::new();

        let no_recipients = Message::new().with_from("support@example.com");
        assert!(matches!(
            mailer.send(&no_recipients).await,
            Err(JobsError::Mail(_))
        ));
        assert_eq!(mailer.count(), 0);

        mailer.fail_with("smtp down");
        let err = mailer.send(&sample_message()).await.unwrap_err();
        assert_eq!(err.to_string(), "mail error: smtp down");
        assert_eq!(mailer.count(), 0);

        mailer.clear_failure();
        mailer.send(&sample_message()).await.unwrap();
        assert_eq!(mailer.count(), 1);
    }
}
