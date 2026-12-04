//! Ferrobase core: application state, configuration and the typed hook system.
//!
//! The design mirrors PocketBase's **observable** behaviour (bootstrap order,
//! data directory, health/auth semantics) while using idiomatic Rust: no global
//! singleton, no 198-method interface, and no JavaScript runtime.

pub mod app;
pub mod async_hooks;
pub mod backup;
pub mod collections;
pub mod config;
pub mod cron;
pub mod crypto;
pub mod error;
pub mod events;
pub mod hook_ctx;
pub mod hooks;
mod notify_watcher;
pub mod restore;
pub mod settings;
pub mod settings_validate;
pub mod store;
pub mod system;
pub mod types_decl;
pub mod view_fields;

pub use app::{
    App, AppHandle, AppHooks, Plugin, TransactionCompletion, TransactionCompletionFuture,
    TransactionOutcome,
};
pub use async_hooks::{AsyncHandler, AsyncHook, BoxHookFuture, ChainEvent, NextFn};
pub use backup::backups_manager;
pub use config::{Config, ConfigError, default_data_dir, default_public_dir, parse_http_addr};
pub use cron::{
    DB_OPTIMIZE_EXPRESSION, DB_OPTIMIZE_JOB, DEFAULT_JOBS, LOGS_CLEANUP_EXPRESSION,
    LOGS_CLEANUP_JOB, MFA_CLEANUP_EXPRESSION, MFA_CLEANUP_JOB, OTP_CLEANUP_EXPRESSION,
    OTP_CLEANUP_JOB,
};
pub use error::{Error, Result};
pub use events::{
    AuthFlow, BackupAction, BackupEvent, BatchItem, BatchRequestEvent, CollectionAction,
    CollectionErrorEvent, CollectionEvent, CollectionRequestEvent, CollectionsImportRequestEvent,
    CollectionsListRequestEvent, FileEvent, FileRef, HookOutcome, MailerEvent, MailerRecordEvent,
    MailerRecordFlow, ModelAction, ModelErrorEvent, ModelEvent, ModelValue, RealtimeConnectEvent,
    RealtimeMessageEvent, RealtimeSubscribeEvent, RecordAction, RecordAuthRefreshRequestEvent,
    RecordAuthRequestEvent, RecordAuthWithOAuth2RequestEvent, RecordAuthWithOtpRequestEvent,
    RecordAuthWithPasswordRequestEvent, RecordConfirmEmailChangeRequestEvent,
    RecordConfirmPasswordResetRequestEvent, RecordConfirmVerificationRequestEvent,
    RecordEnrichEvent, RecordErrorEvent, RecordEvent, RecordQueryEvent,
    RecordRequestEmailChangeRequestEvent, RecordRequestEvent, RecordRequestOtpRequestEvent,
    RecordRequestPasswordResetRequestEvent, RecordRequestVerificationRequestEvent,
    RecordsListQueryEvent, RequestContext, SettingsEvent, SettingsListRequestEvent,
    SettingsReloadSource, SettingsUpdateRequestEvent, UploadDescriptor,
};
pub use hooks::{Handler, HandlerId, Hook, PRIORITY_DEFAULT, PRIORITY_SYSTEM};
pub use restore::{RestartHandler, RestoreOutcome};
pub use settings::{
    BackupsConfig, CronValidationError, S3Config, Settings, SettingsEncryption,
    SettingsValidationError, SharedSettings,
};
pub use store::ExpiringStore;
pub use system::CollectionsCache;

/// Ferrobase version reported by the CLI and the future `/api/health` payload.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The PocketBase release whose wire/DB contract Ferrobase targets.
pub const COMPAT_POCKETBASE_VERSION: &str = "0.42.3";

/// PocketBase's placeholder superuser email (`core.DefaultInstallerEmail`).
///
/// A fresh `serve` creates this account so the dashboard installer can log in;
/// it is deleted as soon as a real superuser is created.
pub const DEFAULT_INSTALLER_EMAIL: &str = "__pbinstaller@example.com";

/// Returns whether `email` is the installer placeholder address.
///
/// Go normalizes auth record emails to lowercase before comparing them with
/// [`DEFAULT_INSTALLER_EMAIL`], so the check is case-insensitive.
pub fn is_installer_email(email: &str) -> bool {
    email.eq_ignore_ascii_case(DEFAULT_INSTALLER_EMAIL)
}
