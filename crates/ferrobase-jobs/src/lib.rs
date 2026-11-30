//! Ferrobase operational primitives (the “jobs/ops” lane).
//!
//! This crate is a standalone library mirroring the operational surface of
//! PocketBase v0.42.3: the cron scheduler (`tools/cron`), backup creation and
//! restore (`core/backup*.go`), the mailer (`tools/mailer`) and the `_logs`
//! model (`core/log_model.go`). It never depends on `ferrobase-core`; the API
//! layer mounts `/api/crons`, `/api/backups` and `/api/logs` on top of it.
//!
//! # Modules
//!
//! - [`cron`] — 5-field crontab parser plus a tokio-driven [`cron::Scheduler`].
//! - [`backup`] — zip creation, listing, deletion and restore of a `pb_data`
//!   directory, matching PocketBase's archive layout and exclusions; the
//!   backups filesystem is local by default and S3-backed when configured
//!   (`settings.backups.s3.enabled`).
//! - [`mailer`] — message builder, SMTP configuration, the [`mailer::Mailer`]
//!   trait, a [`mailer::SmtpMailer`] and an in-memory [`mailer::MemoryMailer`].
//! - [`logs`] — the `_logs` model, levels and rusqlite helpers over
//!   `rusqlite::Connection`.
//! - [`cleanup`] — the expiry SQL behind PocketBase's `__pbOTPCleanup__` and
//!   `__pbMFACleanup__` cron jobs.
//! - [`datetime`] — PocketBase's `YYYY-MM-DD HH:MM:SS.sssZ` timestamp helpers.
//!
//! # Timestamps
//!
//! Every public surface uses UTC `chrono::DateTime<Utc>` internally and
//! PocketBase's default layout when it crosses a wire or database boundary
//! (see [`datetime::format_datetime`]).
//!
//! # Runtime
//!
//! Nothing here creates or requires a global tokio runtime. Constructing a
//! [`cron::Scheduler`], a backup manager or a mailer is runtime-agnostic; only
//! [`cron::Scheduler::start`] and the fire-and-forget helpers need a runtime
//! and return [`JobsError::NoRuntime`] otherwise.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod backup;
pub mod cleanup;
pub mod cron;
pub mod datetime;
pub mod error;
pub mod logs;
pub mod mailer;

pub use error::{JobsError, Result};

/// Crate version, exposed for the health endpoint / build metadata.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
