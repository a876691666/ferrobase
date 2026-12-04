//! Declarative hook registration.
//!
//! PocketBase extensions write a handler function and bind it to one of the
//! `AppHooks` fields. Ferrobase's native surface is the same: an
//! [`ferrobase_core::AsyncHook`] receives a boxed future that borrows the
//! event. Writing that binding by hand is mechanical —
//!
//! ```ignore
//! hooks.on_record_create.bind_tagged("posts", -1, |event| {
//!     Box::pin(async move { my_handler(event).await })
//! });
//! ```
//!
//! — so this module adds a declaration form on top of the *same* runtime: an
//! annotated `async fn` is expanded into the untouched function plus a
//! [`HookRegistration`] submitted to [`inventory`], and [`install_all`] binds
//! every collected registration onto an app. The hook still runs through the
//! existing [`ferrobase_core::AsyncHook`] chain, so ordering, tag filtering,
//! mutation and error semantics are exactly the hand-written binding's.
//!
//! ```ignore
//! use ferrobase_api::decl::{install_all, on_record_create};
//! use ferrobase_core::{AppHooks, RecordEvent, Result};
//!
//! #[on_record_create(collection = "posts", priority = -1)]
//! async fn stamp_title(event: &mut RecordEvent) -> Result<()> {
//!     let title = event.record.get_str("title");
//!     event.record.set("title", title.to_uppercase());
//!     Ok(())
//! }
//!
//! # fn main() {
//! let mut hooks = AppHooks::default();
//! install_all(&mut hooks);
//! # }
//! ```
//!
//! # Supported attributes
//!
//! | Attribute | `AppHooks` field | Event |
//! |---|---|---|
//! | [`on_record_create`] | `on_record_create` | [`ferrobase_core::RecordEvent`] |
//! | [`on_record_update`] | `on_record_update` | `RecordEvent` |
//! | [`on_record_delete`] | `on_record_delete` | `RecordEvent` |
//! | [`on_records_list_query`] | `on_records_list_query` | [`ferrobase_core::RecordsListQueryEvent`] |
//! | [`on_record_view_query`] | `on_record_view_query` | [`ferrobase_core::RecordQueryEvent`] |
//! | [`on_mailer_send`] | `on_mailer_send` | [`ferrobase_core::MailerEvent`] |
//!
//! `collection = "posts"` (or `collection = ["posts", "docs"]`) binds one
//! tagged handler per collection; `priority = -1` is PocketBase's
//! `Handler.Priority` (lower runs first). See the [`ferrobase_hook_derive`]
//! crate documentation for the full grammar and the handler signature.
//!
//! # Scope and lifetime
//!
//! Registration is static: the annotated function is compiled into the crate
//! that declares it and `inventory` collects it for the final binary. Calling
//! [`install_all`] twice binds the handlers twice (the same as calling
//! `bind_tagged` twice by hand); call it once per app, usually in the
//! composition root before `bootstrap`, exactly where a PocketBase `main.go`
//! binds its hooks.

use ferrobase_core::events::ResponseSlot;
use ferrobase_core::{
    App, AppHooks, Error, RecordQueryEvent, RecordRequestEvent, RecordsListQueryEvent,
    RequestContext, Result,
};
use serde::Serialize;

use crate::hook_registry::Slot;
use crate::hook_response::HookResponseExt;

pub use ferrobase_hook_derive::{
    on_mailer_send, on_record_create, on_record_delete, on_record_update, on_record_view_query,
    on_records_list_query,
};

// Re-exported so the expansion of the attributes above can submit without
// requiring the user's crate to depend on `inventory` directly.
#[doc(hidden)]
pub use inventory::submit as __hook_submit;

/// Re-export of the collected-registration crate, for callers that want to
/// drive [`inventory::iter`] themselves.
pub use inventory;

/// One `AppHooks` slot a declarative hook can bind to.
///
/// The variant mirrors PocketBase's hook *slot* (`OnRecordCreate`,
/// `OnRecordsListQuery`, `OnMailerSend`, ...), not the record action: the
/// record create/update/delete stages are separate variants because each is a
/// separate `AppHooks` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    Bootstrap,
    BootstrapClear,
    Terminate,
    SettingsReload,
    FilesystemCreate,
    SettingsListRequest,
    SettingsUpdateRequest,
    BackupCreate,
    BackupRestore,
    CollectionCreate,
    CollectionUpdate,
    CollectionDelete,
    CollectionValidate,
    CollectionCreateExecute,
    CollectionUpdateExecute,
    CollectionDeleteExecute,
    CollectionCreateRequest,
    CollectionUpdateRequest,
    CollectionDeleteRequest,
    CollectionViewRequest,
    CollectionsListRequest,
    CollectionsImportRequest,
    CollectionAfterCreateSuccess,
    CollectionAfterUpdateSuccess,
    CollectionAfterDeleteSuccess,
    CollectionAfterCreateError,
    CollectionAfterUpdateError,
    CollectionAfterDeleteError,
    ModelValidate,
    ModelCreate,
    ModelCreateExecute,
    ModelAfterCreateSuccess,
    ModelAfterCreateError,
    ModelUpdate,
    ModelUpdateExecute,
    ModelAfterUpdateSuccess,
    ModelAfterUpdateError,
    ModelDelete,
    ModelDeleteExecute,
    ModelAfterDeleteSuccess,
    ModelAfterDeleteError,
    RecordCreate,
    RecordCreateSuccess,
    RecordCreateError,
    RecordUpdate,
    RecordUpdateSuccess,
    RecordUpdateError,
    RecordDelete,
    RecordDeleteSuccess,
    RecordDeleteError,
    RecordValidate,
    RecordCreateExecute,
    RecordUpdateExecute,
    RecordDeleteExecute,
    RecordEnrich,
    RecordsListQuery,
    RecordViewQuery,
    RecordUpdateQuery,
    RecordDeleteQuery,
    RecordCreateRequest,
    RecordUpdateRequest,
    RecordDeleteRequest,
    RecordsListRequest,
    RecordViewRequest,
    RecordAuthRequest,
    RecordAuthWithPasswordRequest,
    RecordAuthWithOtpRequest,
    RecordAuthRefreshRequest,
    RecordRequestOtpRequest,
    RecordRequestPasswordResetRequest,
    RecordRequestVerificationRequest,
    RecordRequestEmailChangeRequest,
    RecordConfirmPasswordResetRequest,
    RecordConfirmVerificationRequest,
    RecordConfirmEmailChangeRequest,
    RecordAuthWithOauth2Request,
    MailerSend,
    MailerRecordPasswordResetSend,
    MailerRecordVerificationSend,
    MailerRecordEmailChangeSend,
    MailerRecordOtpSend,
    MailerRecordAuthAlertSend,
    BatchRequest,
    FileDownload,
    FileToken,
    RealtimeConnect,
    RealtimeSubscribe,
    RealtimeMessage,
}

impl EventKind {
    /// Every variant, in declaration order.
    ///
    /// Same length and order as [`Slot::ALL`], which the tests assert: the two
    /// enums name the same 88 slots and drifting apart would be silent.
    pub const ALL: &'static [EventKind] = &[
        Self::Bootstrap,
        Self::BootstrapClear,
        Self::Terminate,
        Self::SettingsReload,
        Self::FilesystemCreate,
        Self::SettingsListRequest,
        Self::SettingsUpdateRequest,
        Self::BackupCreate,
        Self::BackupRestore,
        Self::CollectionCreate,
        Self::CollectionUpdate,
        Self::CollectionDelete,
        Self::CollectionValidate,
        Self::CollectionCreateExecute,
        Self::CollectionUpdateExecute,
        Self::CollectionDeleteExecute,
        Self::CollectionCreateRequest,
        Self::CollectionUpdateRequest,
        Self::CollectionDeleteRequest,
        Self::CollectionViewRequest,
        Self::CollectionsListRequest,
        Self::CollectionsImportRequest,
        Self::CollectionAfterCreateSuccess,
        Self::CollectionAfterUpdateSuccess,
        Self::CollectionAfterDeleteSuccess,
        Self::CollectionAfterCreateError,
        Self::CollectionAfterUpdateError,
        Self::CollectionAfterDeleteError,
        Self::ModelValidate,
        Self::ModelCreate,
        Self::ModelCreateExecute,
        Self::ModelAfterCreateSuccess,
        Self::ModelAfterCreateError,
        Self::ModelUpdate,
        Self::ModelUpdateExecute,
        Self::ModelAfterUpdateSuccess,
        Self::ModelAfterUpdateError,
        Self::ModelDelete,
        Self::ModelDeleteExecute,
        Self::ModelAfterDeleteSuccess,
        Self::ModelAfterDeleteError,
        Self::RecordCreate,
        Self::RecordCreateSuccess,
        Self::RecordCreateError,
        Self::RecordUpdate,
        Self::RecordUpdateSuccess,
        Self::RecordUpdateError,
        Self::RecordDelete,
        Self::RecordDeleteSuccess,
        Self::RecordDeleteError,
        Self::RecordValidate,
        Self::RecordCreateExecute,
        Self::RecordUpdateExecute,
        Self::RecordDeleteExecute,
        Self::RecordEnrich,
        Self::RecordsListQuery,
        Self::RecordViewQuery,
        Self::RecordUpdateQuery,
        Self::RecordDeleteQuery,
        Self::RecordCreateRequest,
        Self::RecordUpdateRequest,
        Self::RecordDeleteRequest,
        Self::RecordsListRequest,
        Self::RecordViewRequest,
        Self::RecordAuthRequest,
        Self::RecordAuthWithPasswordRequest,
        Self::RecordAuthWithOtpRequest,
        Self::RecordAuthRefreshRequest,
        Self::RecordRequestOtpRequest,
        Self::RecordRequestPasswordResetRequest,
        Self::RecordRequestVerificationRequest,
        Self::RecordRequestEmailChangeRequest,
        Self::RecordConfirmPasswordResetRequest,
        Self::RecordConfirmVerificationRequest,
        Self::RecordConfirmEmailChangeRequest,
        Self::RecordAuthWithOauth2Request,
        Self::MailerSend,
        Self::MailerRecordPasswordResetSend,
        Self::MailerRecordVerificationSend,
        Self::MailerRecordEmailChangeSend,
        Self::MailerRecordOtpSend,
        Self::MailerRecordAuthAlertSend,
        Self::BatchRequest,
        Self::FileDownload,
        Self::FileToken,
        Self::RealtimeConnect,
        Self::RealtimeSubscribe,
        Self::RealtimeMessage,
    ];

    /// The matching `AppHooks` field name, for diagnostics.
    ///
    /// Delegates to [`Slot::field`] rather than repeating an 88-arm match: the
    /// two enums are the same vocabulary, so the mapping lives in one place.
    /// This is the string a report or a log line can print; it is not used to
    /// install ([`HookRegistration::install`] already closed over the field).
    ///
    /// Not `const`: it goes through [`Slot::field`], which is a runtime match.
    /// Callers are diagnostics and logging, so this costs nothing real, and
    /// keeping one mapping beats a second 88-arm match that can drift.
    #[must_use]
    pub fn hook_name(self) -> &'static str {
        Slot::from(self).field()
    }
}

impl From<Slot> for EventKind {
    /// Exhaustive on purpose: adding a `Slot` variant without mapping it here
    /// fails to compile instead of silently falling back.
    fn from(slot: Slot) -> Self {
        match slot {
            Slot::Bootstrap => EventKind::Bootstrap,
            Slot::BootstrapClear => EventKind::BootstrapClear,
            Slot::Terminate => EventKind::Terminate,
            Slot::SettingsReload => EventKind::SettingsReload,
            Slot::FilesystemCreate => EventKind::FilesystemCreate,
            Slot::SettingsListRequest => EventKind::SettingsListRequest,
            Slot::SettingsUpdateRequest => EventKind::SettingsUpdateRequest,
            Slot::BackupCreate => EventKind::BackupCreate,
            Slot::BackupRestore => EventKind::BackupRestore,
            Slot::CollectionCreate => EventKind::CollectionCreate,
            Slot::CollectionUpdate => EventKind::CollectionUpdate,
            Slot::CollectionDelete => EventKind::CollectionDelete,
            Slot::CollectionValidate => EventKind::CollectionValidate,
            Slot::CollectionCreateExecute => EventKind::CollectionCreateExecute,
            Slot::CollectionUpdateExecute => EventKind::CollectionUpdateExecute,
            Slot::CollectionDeleteExecute => EventKind::CollectionDeleteExecute,
            Slot::CollectionCreateRequest => EventKind::CollectionCreateRequest,
            Slot::CollectionUpdateRequest => EventKind::CollectionUpdateRequest,
            Slot::CollectionDeleteRequest => EventKind::CollectionDeleteRequest,
            Slot::CollectionViewRequest => EventKind::CollectionViewRequest,
            Slot::CollectionsListRequest => EventKind::CollectionsListRequest,
            Slot::CollectionsImportRequest => EventKind::CollectionsImportRequest,
            Slot::CollectionAfterCreateSuccess => EventKind::CollectionAfterCreateSuccess,
            Slot::CollectionAfterUpdateSuccess => EventKind::CollectionAfterUpdateSuccess,
            Slot::CollectionAfterDeleteSuccess => EventKind::CollectionAfterDeleteSuccess,
            Slot::CollectionAfterCreateError => EventKind::CollectionAfterCreateError,
            Slot::CollectionAfterUpdateError => EventKind::CollectionAfterUpdateError,
            Slot::CollectionAfterDeleteError => EventKind::CollectionAfterDeleteError,
            Slot::ModelValidate => EventKind::ModelValidate,
            Slot::ModelCreate => EventKind::ModelCreate,
            Slot::ModelCreateExecute => EventKind::ModelCreateExecute,
            Slot::ModelAfterCreateSuccess => EventKind::ModelAfterCreateSuccess,
            Slot::ModelAfterCreateError => EventKind::ModelAfterCreateError,
            Slot::ModelUpdate => EventKind::ModelUpdate,
            Slot::ModelUpdateExecute => EventKind::ModelUpdateExecute,
            Slot::ModelAfterUpdateSuccess => EventKind::ModelAfterUpdateSuccess,
            Slot::ModelAfterUpdateError => EventKind::ModelAfterUpdateError,
            Slot::ModelDelete => EventKind::ModelDelete,
            Slot::ModelDeleteExecute => EventKind::ModelDeleteExecute,
            Slot::ModelAfterDeleteSuccess => EventKind::ModelAfterDeleteSuccess,
            Slot::ModelAfterDeleteError => EventKind::ModelAfterDeleteError,
            Slot::RecordCreate => EventKind::RecordCreate,
            Slot::RecordCreateSuccess => EventKind::RecordCreateSuccess,
            Slot::RecordCreateError => EventKind::RecordCreateError,
            Slot::RecordUpdate => EventKind::RecordUpdate,
            Slot::RecordUpdateSuccess => EventKind::RecordUpdateSuccess,
            Slot::RecordUpdateError => EventKind::RecordUpdateError,
            Slot::RecordDelete => EventKind::RecordDelete,
            Slot::RecordDeleteSuccess => EventKind::RecordDeleteSuccess,
            Slot::RecordDeleteError => EventKind::RecordDeleteError,
            Slot::RecordValidate => EventKind::RecordValidate,
            Slot::RecordCreateExecute => EventKind::RecordCreateExecute,
            Slot::RecordUpdateExecute => EventKind::RecordUpdateExecute,
            Slot::RecordDeleteExecute => EventKind::RecordDeleteExecute,
            Slot::RecordEnrich => EventKind::RecordEnrich,
            Slot::RecordsListQuery => EventKind::RecordsListQuery,
            Slot::RecordViewQuery => EventKind::RecordViewQuery,
            Slot::RecordUpdateQuery => EventKind::RecordUpdateQuery,
            Slot::RecordDeleteQuery => EventKind::RecordDeleteQuery,
            Slot::RecordCreateRequest => EventKind::RecordCreateRequest,
            Slot::RecordUpdateRequest => EventKind::RecordUpdateRequest,
            Slot::RecordDeleteRequest => EventKind::RecordDeleteRequest,
            Slot::RecordsListRequest => EventKind::RecordsListRequest,
            Slot::RecordViewRequest => EventKind::RecordViewRequest,
            Slot::RecordAuthRequest => EventKind::RecordAuthRequest,
            Slot::RecordAuthWithPasswordRequest => EventKind::RecordAuthWithPasswordRequest,
            Slot::RecordAuthWithOtpRequest => EventKind::RecordAuthWithOtpRequest,
            Slot::RecordAuthRefreshRequest => EventKind::RecordAuthRefreshRequest,
            Slot::RecordRequestOtpRequest => EventKind::RecordRequestOtpRequest,
            Slot::RecordRequestPasswordResetRequest => EventKind::RecordRequestPasswordResetRequest,
            Slot::RecordRequestVerificationRequest => EventKind::RecordRequestVerificationRequest,
            Slot::RecordRequestEmailChangeRequest => EventKind::RecordRequestEmailChangeRequest,
            Slot::RecordConfirmPasswordResetRequest => EventKind::RecordConfirmPasswordResetRequest,
            Slot::RecordConfirmVerificationRequest => EventKind::RecordConfirmVerificationRequest,
            Slot::RecordConfirmEmailChangeRequest => EventKind::RecordConfirmEmailChangeRequest,
            Slot::RecordAuthWithOauth2Request => EventKind::RecordAuthWithOauth2Request,
            Slot::MailerSend => EventKind::MailerSend,
            Slot::MailerRecordPasswordResetSend => EventKind::MailerRecordPasswordResetSend,
            Slot::MailerRecordVerificationSend => EventKind::MailerRecordVerificationSend,
            Slot::MailerRecordEmailChangeSend => EventKind::MailerRecordEmailChangeSend,
            Slot::MailerRecordOtpSend => EventKind::MailerRecordOtpSend,
            Slot::MailerRecordAuthAlertSend => EventKind::MailerRecordAuthAlertSend,
            Slot::BatchRequest => EventKind::BatchRequest,
            Slot::FileDownload => EventKind::FileDownload,
            Slot::FileToken => EventKind::FileToken,
            Slot::RealtimeConnect => EventKind::RealtimeConnect,
            Slot::RealtimeSubscribe => EventKind::RealtimeSubscribe,
            Slot::RealtimeMessage => EventKind::RealtimeMessage,
        }
    }
}

impl From<EventKind> for Slot {
    /// Exhaustive on purpose, same reason as the opposite direction.
    fn from(event: EventKind) -> Self {
        match event {
            EventKind::Bootstrap => Slot::Bootstrap,
            EventKind::BootstrapClear => Slot::BootstrapClear,
            EventKind::Terminate => Slot::Terminate,
            EventKind::SettingsReload => Slot::SettingsReload,
            EventKind::FilesystemCreate => Slot::FilesystemCreate,
            EventKind::SettingsListRequest => Slot::SettingsListRequest,
            EventKind::SettingsUpdateRequest => Slot::SettingsUpdateRequest,
            EventKind::BackupCreate => Slot::BackupCreate,
            EventKind::BackupRestore => Slot::BackupRestore,
            EventKind::CollectionCreate => Slot::CollectionCreate,
            EventKind::CollectionUpdate => Slot::CollectionUpdate,
            EventKind::CollectionDelete => Slot::CollectionDelete,
            EventKind::CollectionValidate => Slot::CollectionValidate,
            EventKind::CollectionCreateExecute => Slot::CollectionCreateExecute,
            EventKind::CollectionUpdateExecute => Slot::CollectionUpdateExecute,
            EventKind::CollectionDeleteExecute => Slot::CollectionDeleteExecute,
            EventKind::CollectionCreateRequest => Slot::CollectionCreateRequest,
            EventKind::CollectionUpdateRequest => Slot::CollectionUpdateRequest,
            EventKind::CollectionDeleteRequest => Slot::CollectionDeleteRequest,
            EventKind::CollectionViewRequest => Slot::CollectionViewRequest,
            EventKind::CollectionsListRequest => Slot::CollectionsListRequest,
            EventKind::CollectionsImportRequest => Slot::CollectionsImportRequest,
            EventKind::CollectionAfterCreateSuccess => Slot::CollectionAfterCreateSuccess,
            EventKind::CollectionAfterUpdateSuccess => Slot::CollectionAfterUpdateSuccess,
            EventKind::CollectionAfterDeleteSuccess => Slot::CollectionAfterDeleteSuccess,
            EventKind::CollectionAfterCreateError => Slot::CollectionAfterCreateError,
            EventKind::CollectionAfterUpdateError => Slot::CollectionAfterUpdateError,
            EventKind::CollectionAfterDeleteError => Slot::CollectionAfterDeleteError,
            EventKind::ModelValidate => Slot::ModelValidate,
            EventKind::ModelCreate => Slot::ModelCreate,
            EventKind::ModelCreateExecute => Slot::ModelCreateExecute,
            EventKind::ModelAfterCreateSuccess => Slot::ModelAfterCreateSuccess,
            EventKind::ModelAfterCreateError => Slot::ModelAfterCreateError,
            EventKind::ModelUpdate => Slot::ModelUpdate,
            EventKind::ModelUpdateExecute => Slot::ModelUpdateExecute,
            EventKind::ModelAfterUpdateSuccess => Slot::ModelAfterUpdateSuccess,
            EventKind::ModelAfterUpdateError => Slot::ModelAfterUpdateError,
            EventKind::ModelDelete => Slot::ModelDelete,
            EventKind::ModelDeleteExecute => Slot::ModelDeleteExecute,
            EventKind::ModelAfterDeleteSuccess => Slot::ModelAfterDeleteSuccess,
            EventKind::ModelAfterDeleteError => Slot::ModelAfterDeleteError,
            EventKind::RecordCreate => Slot::RecordCreate,
            EventKind::RecordCreateSuccess => Slot::RecordCreateSuccess,
            EventKind::RecordCreateError => Slot::RecordCreateError,
            EventKind::RecordUpdate => Slot::RecordUpdate,
            EventKind::RecordUpdateSuccess => Slot::RecordUpdateSuccess,
            EventKind::RecordUpdateError => Slot::RecordUpdateError,
            EventKind::RecordDelete => Slot::RecordDelete,
            EventKind::RecordDeleteSuccess => Slot::RecordDeleteSuccess,
            EventKind::RecordDeleteError => Slot::RecordDeleteError,
            EventKind::RecordValidate => Slot::RecordValidate,
            EventKind::RecordCreateExecute => Slot::RecordCreateExecute,
            EventKind::RecordUpdateExecute => Slot::RecordUpdateExecute,
            EventKind::RecordDeleteExecute => Slot::RecordDeleteExecute,
            EventKind::RecordEnrich => Slot::RecordEnrich,
            EventKind::RecordsListQuery => Slot::RecordsListQuery,
            EventKind::RecordViewQuery => Slot::RecordViewQuery,
            EventKind::RecordUpdateQuery => Slot::RecordUpdateQuery,
            EventKind::RecordDeleteQuery => Slot::RecordDeleteQuery,
            EventKind::RecordCreateRequest => Slot::RecordCreateRequest,
            EventKind::RecordUpdateRequest => Slot::RecordUpdateRequest,
            EventKind::RecordDeleteRequest => Slot::RecordDeleteRequest,
            EventKind::RecordsListRequest => Slot::RecordsListRequest,
            EventKind::RecordViewRequest => Slot::RecordViewRequest,
            EventKind::RecordAuthRequest => Slot::RecordAuthRequest,
            EventKind::RecordAuthWithPasswordRequest => Slot::RecordAuthWithPasswordRequest,
            EventKind::RecordAuthWithOtpRequest => Slot::RecordAuthWithOtpRequest,
            EventKind::RecordAuthRefreshRequest => Slot::RecordAuthRefreshRequest,
            EventKind::RecordRequestOtpRequest => Slot::RecordRequestOtpRequest,
            EventKind::RecordRequestPasswordResetRequest => Slot::RecordRequestPasswordResetRequest,
            EventKind::RecordRequestVerificationRequest => Slot::RecordRequestVerificationRequest,
            EventKind::RecordRequestEmailChangeRequest => Slot::RecordRequestEmailChangeRequest,
            EventKind::RecordConfirmPasswordResetRequest => Slot::RecordConfirmPasswordResetRequest,
            EventKind::RecordConfirmVerificationRequest => Slot::RecordConfirmVerificationRequest,
            EventKind::RecordConfirmEmailChangeRequest => Slot::RecordConfirmEmailChangeRequest,
            EventKind::RecordAuthWithOauth2Request => Slot::RecordAuthWithOauth2Request,
            EventKind::MailerSend => Slot::MailerSend,
            EventKind::MailerRecordPasswordResetSend => Slot::MailerRecordPasswordResetSend,
            EventKind::MailerRecordVerificationSend => Slot::MailerRecordVerificationSend,
            EventKind::MailerRecordEmailChangeSend => Slot::MailerRecordEmailChangeSend,
            EventKind::MailerRecordOtpSend => Slot::MailerRecordOtpSend,
            EventKind::MailerRecordAuthAlertSend => Slot::MailerRecordAuthAlertSend,
            EventKind::BatchRequest => Slot::BatchRequest,
            EventKind::FileDownload => Slot::FileDownload,
            EventKind::FileToken => Slot::FileToken,
            EventKind::RealtimeConnect => Slot::RealtimeConnect,
            EventKind::RealtimeSubscribe => Slot::RealtimeSubscribe,
            EventKind::RealtimeMessage => Slot::RealtimeMessage,
        }
    }
}

/// One declarative hook collected from the crate that declares it.
///
/// The attribute macros submit an instance; user code normally never builds
/// one by hand, but the struct is public so a crate can register a hook
/// without the attribute (for example from generated code) by submitting
/// [`inventory::submit!`] directly.
pub struct HookRegistration {
    /// The `AppHooks` slot the handler binds to.
    pub event: EventKind,
    /// Collection tags the handler is bound to, empty for an untagged handler.
    ///
    /// This is metadata: installation already closed over the tags, and it is
    /// exposed so a caller can inspect what a binary registered.
    pub tags: &'static [&'static str],
    /// PocketBase's `Handler.Priority`; lower runs first.
    pub priority: i32,
    /// Binds the handler onto an app's hook registry.
    ///
    /// A function pointer rather than a closure, so the registration stays a
    /// `'static` value with no captured state.
    pub install: fn(&mut AppHooks),
}

impl std::fmt::Debug for HookRegistration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HookRegistration")
            .field("event", &self.event)
            .field("tags", &self.tags)
            .field("priority", &self.priority)
            .finish_non_exhaustive()
    }
}

inventory::collect!(HookRegistration);

/// Binds every declarative hook collected in this binary onto `hooks`.
///
/// Each registration is installed through its own `install` function, which is
/// the same `bind`/`bind_tagged`/`bind_handler` call a hand-written hook uses. Install order
/// is the linker's inventory order; the `AsyncHook` trigger still sorts by
/// priority (registration order only breaks ties), so the order is not part of
/// the observable contract.
///
/// Installing the same hooks twice binds them twice.
pub fn install_all(hooks: &mut AppHooks) {
    for registration in inventory::iter::<HookRegistration> {
        (registration.install)(hooks);
    }
}

/// Binds every declarative hook onto `app`.
///
/// Convenience wrapper over [`install_all`]. It takes `&mut App` because
/// [`App::hooks_mut`] copy-on-writes the shared registry: mutating a cloned
/// app would leave the original app's hooks untouched, so an `&App` overload
/// would be a silently useless API.
pub fn install_all_for(app: &mut App) {
    install_all(app.hooks_mut());
}

/// Convenience accessors for the hook event types that carry request metadata.
///
/// The native events already expose `request()` and the response builders;
/// this trait is the two-line shape a declarative handler usually wants:
/// reject the event when the caller is not an HTTP request, or answer it
/// inline.
///
/// ```ignore
/// use ferrobase_api::decl::EventExt;
///
/// async fn answer(event: &mut ferrobase_core::RecordRequestEvent) -> ferrobase_core::Result<()> {
///     let request = event.request_result()?;
///     if request.header("x-tenant").is_none() {
///         event.json_reply(403, serde_json::json!({"message": "missing tenant"}))?;
///     }
///     Ok(())
/// }
/// ```
///
/// Implemented for [`RecordRequestEvent`], [`RecordQueryEvent`] and
/// [`RecordsListQueryEvent`] — the record hook events that carry a request
/// snapshot. [`json_reply`](EventExt::json_reply) is available when the event
/// also implements [`ResponseSlot`] (the record request events); the query
/// events have no response slot, so they can only use the request accessors.
pub trait EventExt: Sized {
    /// The HTTP request that triggered the hook, when the event came from one.
    fn request_context(&self) -> Option<&RequestContext>;

    /// The HTTP request that triggered the hook, or a hook error when the
    /// event was built on the service path (no HTTP request).
    ///
    /// The error is [`Error::Hook`], so it propagates exactly like any other
    /// handler error and the endpoint maps it to its stage envelope.
    fn request_result(&self) -> Result<&RequestContext> {
        self.request_context()
            .ok_or_else(|| Error::Hook("the hook event has no HTTP request attached".to_owned()))
    }

    /// Answers the request with `value` serialized as JSON and `status`.
    ///
    /// Wraps [`ferrobase_api::HookResponseExt::set_json`]: the response is
    /// stored only when serialization succeeds, and a failed serialization is
    /// returned as [`Error::Hook`]. Available on the events that implement
    /// [`ResponseSlot`]; the query events do not.
    fn json_reply(&mut self, status: u16, value: impl Serialize) -> Result<()>
    where
        Self: ResponseSlot,
    {
        let status = axum::http::StatusCode::from_u16(status)
            .map_err(|error| Error::Hook(format!("invalid JSON reply status {status}: {error}")))?;
        self.set_json(status, value)
            .map_err(|error| Error::Hook(format!("failed to serialize the JSON reply: {error}")))
    }
}

impl EventExt for RecordRequestEvent {
    fn request_context(&self) -> Option<&RequestContext> {
        self.request()
    }
}

impl EventExt for RecordQueryEvent {
    fn request_context(&self) -> Option<&RequestContext> {
        self.request()
    }
}

impl EventExt for RecordsListQueryEvent {
    fn request_context(&self) -> Option<&RequestContext> {
        self.request()
    }
}
