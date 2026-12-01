//! Mail: message builder, SMTP configuration and transports.
//!
//! - [`Message`] / [`MailAddress`] / [`Attachment`] mirror PocketBase's
//!   `tools/mailer.Message`.
//! - [`SmtpConfig`] mirrors `Settings.SMTP` (`enabled`, `host`, `port`,
//!   `username`, `password`, `tls`, `authMethod`, `localName`).
//! - [`Mailer`] is the transport trait; [`SmtpMailer`] sends through `lettre`,
//!   [`SendmailMailer`] covers PocketBase's local `sendmail` fallback and
//!   [`MemoryMailer`] records messages for tests.
//!
//! ```no_run
//! use ferrobase_jobs::mailer::{Mailer, Message, SmtpConfig, SmtpMailer};
//!
//! # async fn example() -> ferrobase_jobs::Result<()> {
//! let mailer = SmtpMailer::new(
//!     SmtpConfig::new("smtp.example.com", 587)
//!         .with_credentials("user", "secret")
//!         .with_tls(true),
//! );
//!
//! mailer
//!     .send(
//!         &Message::new()
//!             .with_from(("Support", "support@example.com"))
//!             .with_to("user@example.com")
//!             .with_subject("Welcome")
//!             .with_html("<p>Hello!</p>"),
//!     )
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! Constructing an [`SmtpMailer`] never opens a connection and never sends
//! anything: the transport is created inside [`Mailer::send`].

mod memory;
mod message;
mod mime;
mod sendmail;
mod smtp;

pub use memory::MemoryMailer;
pub use message::{Attachment, MailAddress, Message, html_to_text};
pub use sendmail::SendmailMailer;
pub use smtp::{Mailer, SmtpAuthMethod, SmtpConfig, SmtpMailer};
