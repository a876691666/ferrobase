//! Application lifecycle: bootstrap order and the plugin entry point.
//!
//! Bootstrap mirrors PocketBase's sequence that matters for compatibility:
//! ensure data directory → open SQLite → apply PRAGMAs/bootstrap schema →
//! register plugins → fire the bootstrap hook. Later milestones append
//! collection cache reload, settings load and system migrations in the same
//! order as `core/base.go`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ferrobase_db::{Database, DatabaseOptions};
use ferrobase_files::{AsyncStorage, S3ObjectStore, Storage};
use ferrobase_jobs::backup::BackupManager;
use ferrobase_jobs::cron::Scheduler;
use ferrobase_jobs::logs::LogStore;
use ferrobase_jobs::mailer::{
    Mailer, Message, SendmailMailer, SmtpAuthMethod, SmtpConfig, SmtpMailer,
};
use ferrobase_plugin_api::HookKind;
use ferrobase_realtime::Broker;
use ferrobase_schema::Field;
use rusqlite::OptionalExtension;

/// Re-export of the collection model app-aware migrations and events carry.
///
/// [`AppMigration`] bodies and the CLI's automigrate hook need to name
/// [`Collection`] without taking a direct `ferrobase-schema` dependency, so the
/// type is reachable as `ferrobase_core::app::Collection` too.
pub use ferrobase_schema::Collection;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::async_hooks::{AsyncHook, BoxHookFuture};
use crate::config::Config;
use crate::cron::{self, CronRuntime};
use crate::error::{Error, Result};
use crate::events::{
    BackupAction, BackupEvent, BatchRequestEvent, CollectionAction, CollectionErrorEvent,
    CollectionEvent, CollectionRequestEvent, CollectionsImportRequestEvent,
    CollectionsListRequestEvent, FileEvent, MailerEvent, MailerRecordEvent, ModelAction,
    ModelErrorEvent, ModelEvent, ModelValue, RealtimeConnectEvent, RealtimeMessageEvent,
    RealtimeSubscribeEvent, RecordAuthRefreshRequestEvent, RecordAuthRequestEvent,
    RecordAuthWithOAuth2RequestEvent, RecordAuthWithOtpRequestEvent,
    RecordAuthWithPasswordRequestEvent, RecordConfirmEmailChangeRequestEvent,
    RecordConfirmPasswordResetRequestEvent, RecordConfirmVerificationRequestEvent,
    RecordEnrichEvent, RecordErrorEvent, RecordEvent, RecordQueryEvent,
    RecordRequestEmailChangeRequestEvent, RecordRequestEvent, RecordRequestOtpRequestEvent,
    RecordRequestPasswordResetRequestEvent, RecordRequestVerificationRequestEvent,
    RecordsListQueryEvent, SettingsEvent, SettingsListRequestEvent, SettingsReloadSource,
    SettingsUpdateRequestEvent,
};
use crate::hooks::Hook;
use crate::notify_watcher::{COLLECTIONS_MARKER_PREFIX, NotifyWatcher, SETTINGS_MARKER_PREFIX};
use crate::restore::{self, RestartHandler, RestoreOutcome};
use crate::settings::{S3Config, Settings, SharedSettings};
use crate::store::ExpiringStore;
use crate::system::CollectionsCache;

/// The future a [`CollectionSaveValidation`] stage returns.
pub type CollectionValidationFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// The model-validation stage of [`App::save_collection_with_validation`].
///
/// PocketBase needs no injection point here because `Save` calls the model
/// validator directly (`Collection.Validate()`, `core/db.go:252-310`).
/// Ferrobase keeps the collection schema/rule/uniqueness checks in the API
/// layer (they need its database helpers), so the API supplies them as this
/// function; it receives the app, the collection after the before hooks, and
/// the previously persisted collection for an update (`None` for a create).
pub type CollectionSaveValidation = for<'a> fn(
    &'a App,
    &'a mut Collection,
    Option<&'a Collection>,
) -> CollectionValidationFuture<'a>;

/// The no-op validation stage of [`App::save_collection`].
fn no_collection_validation<'a>(
    _app: &'a App,
    _collection: &'a mut Collection,
    _old: Option<&'a Collection>,
) -> CollectionValidationFuture<'a> {
    Box::pin(async { Ok(()) })
}

/// The error a deferred after-success slot reports when its transaction rolled
/// back.
///
/// PocketBase hands `OnModelAfter*Error` the transaction error itself
/// (`core/db.go:337-372`); `transaction_scoped` is generic over the caller's
/// error type, so the deferred collection slot reports this rollback marker
/// instead of losing the failure entirely.
fn transaction_rollback_error() -> Error {
    Error::Hook("the surrounding transaction was rolled back".to_owned())
}

/// The error type of one collection write inside [`App::transaction_scoped`].
///
/// It carries the collection value the pipeline ended with so the caller's
/// `&mut Collection` keeps the before/execute hook mutations even when the
/// write failed (`Error` itself is neither `Clone` nor able to own it).
struct CollectionWriteFailure {
    /// The pipeline error: a write failure or a failed `BEGIN`/`COMMIT`.
    error: Error,
    /// The collection value to restore into the caller's reference.
    collection: Collection,
}

/// Compares two view field lists ignoring the generated field ids, matching
/// Go's `resaveViewsWithChangedFields` (which clears every field id before
/// comparing the JSON encodings).
fn view_fields_match(existing: &[Field], derived: &[Field]) -> bool {
    existing.len() == derived.len()
        && existing.iter().zip(derived).all(|(old, new)| {
            let mut old = old.clone();
            let mut new = new.clone();
            old.id.clear();
            new.id.clear();
            old == new
        })
}

/// Lifecycle event shared by bootstrap and bootstrap-clear.
///
/// `on_bootstrap` receives it once initialization finishes;
/// `on_bootstrap_clear` receives the same shape when that state is released
/// (PocketBase uses a single `BootstrapEvent` for both hooks).
#[derive(Debug, Clone)]
pub struct BootstrapEvent {
    /// Handle to the app that is being bootstrapped/cleared (PocketBase's
    /// `BootstrapEvent.App`). `None` when the router that installs
    /// [`App::install_self_handle`] has not been built yet — the normal case for
    /// the very first bootstrap.
    pub app: Option<AppHandle>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

/// Event fired while the process shuts down.
#[derive(Debug, Clone)]
pub struct TerminateEvent {
    /// Handle to the app that is terminating (PocketBase's
    /// `TerminateEvent.App`).
    pub app: Option<AppHandle>,
    /// Timestamp of shutdown.
    pub at: DateTime<Utc>,
}

/// The filesystem a [`FilesystemCreateEvent`] is about.
///
/// Mirrors the PocketBase fork's `FilesystemKindStorage`/`FilesystemKindBackups`
/// string constants (`core/events.go`): the value is also the provider's own
/// kind for extensible mounts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FilesystemKind {
    /// `App.NewFilesystem()`: record uploads (`<data_dir>/storage` locally or
    /// the `settings.s3` bucket).
    Storage,
    /// `App.NewBackupsFilesystem()`: backup archives.
    ///
    /// Declared for naming parity; Ferrobase's backup manager still owns its
    /// own destination, so no hook is fired for it yet.
    Backups,
    /// A plugin-defined filesystem kind.
    Other(String),
}

impl FilesystemKind {
    /// PocketBase's constant value (`"storage"`/`"backups"`).
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            FilesystemKind::Storage => "storage",
            FilesystemKind::Backups => "backups",
            FilesystemKind::Other(kind) => kind,
        }
    }
}

impl std::fmt::Display for FilesystemKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Event fired before a new filesystem is created.
///
/// Mirrors the PocketBase fork's `OnFilesystemCreate`/`FilesystemCreateEvent`
/// (`core/events.go`, `core/base.go:createFilesystem`): the event starts with
/// [`FilesystemCreateEvent::filesystem`] empty, a handler may set it to mount
/// its own backend, and when it is still empty after the handlers run the local
/// or S3 filesystem selected by the current settings is built (PocketBase's
/// terminal default). PocketBase's `e.Next()` has no Ferrobase equivalent on
/// this plain event: handlers just return `Ok(())` and the default runs after
/// them.
///
/// Ferrobase caches the resulting filesystem per settings snapshot, so the hook
/// fires once per **construction** (first access after bootstrap, or the next
/// access after a settings save invalidated the cache), not once per request
/// like PocketBase's per-request `NewFilesystem`.
#[derive(Debug, Clone)]
pub struct FilesystemCreateEvent {
    /// Which filesystem is being created (PocketBase's `e.Kind`).
    pub kind: FilesystemKind,
    /// The filesystem a handler supplied, or `None` to let the app build the
    /// settings-selected default after the handlers run (PocketBase's
    /// `e.Filesystem`).
    pub filesystem: Option<Arc<Storage>>,
    /// Handle to the app that is creating the filesystem (PocketBase's `e.App`).
    pub app: Option<AppHandle>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl FilesystemCreateEvent {
    /// Builds a filesystem-create event with no filesystem supplied yet.
    #[must_use]
    pub fn new(kind: FilesystemKind) -> Self {
        Self {
            kind,
            filesystem: None,
            app: None,
            at: Utc::now(),
        }
    }

    /// Supplies the filesystem the app should use instead of the default.
    pub fn set_filesystem(&mut self, filesystem: Arc<Storage>) {
        self.filesystem = Some(filesystem);
    }
}

/// All app-level hooks.
///
/// Lifecycle hooks ([`AppHooks::on_bootstrap`], [`AppHooks::on_bootstrap_clear`]
/// and [`AppHooks::on_terminate`]) stay synchronous for backwards compatibility.
/// Everything that can reasonably need database, storage or mailer work uses
/// [`AsyncHook`]: settings reload, backup create/restore, collection writes,
/// the shared record pipeline and the model lifecycle slots that pipeline
/// drives.
///
/// # Record vs model hooks
///
/// The `on_record_*` slots are Ferrobase's outer, record-specific lifecycle
/// (the equivalent of PocketBase's `OnRecord*` layer), while the `on_model_*`
/// slots are the model layer (`OnModelValidate`/`OnModelCreate`/...). A write
/// through the shared record pipeline fires both, in this deterministic order:
///
/// ```text
/// create: on_record_create -> on_model_create -> ... rule/uploads ...
///         -> on_model_validate -> validation -> on_model_create_execute
///         -> SQL -> on_record_create_success -> on_model_after_create_success
/// update: on_record_update -> on_model_update -> ... rule/load/prepare ...
///         -> on_model_validate -> validation -> on_model_update_execute
///         -> SQL -> on_record_update_success -> on_model_after_update_success
/// delete: on_record_delete -> on_model_delete -> rule/load
///         -> on_model_delete_execute -> cascade/realtime
///         -> on_record_delete_success -> on_model_after_delete_success
/// ```
///
/// The record slot runs **before** the model after-success slot because
/// PocketBase binds its record proxy as a `-99` handler on the
/// `OnModelAfter*Success` chain (`core/record_model.go:112`, `:184`, `:256`)
/// and `tools/hook/hook.go:98-100` runs handlers in ascending priority; a
/// default-priority (`0`) model handler therefore observes the record slot
/// first.
///
/// On failure the record error slot also fires **before** the matching model
/// after-error slot (`on_record_create_error` → `on_model_after_create_error`,
/// and likewise for update/delete), by the same `-99` proxy rule on the
/// `OnModelAfter*Error` chains (`core/record_model.go:130`, `:202`, `:274`).
/// Model hooks fire once per operation because both the HTTP handlers and the
/// Rust `RecordService` share the same pipeline.
///
/// Collection writes use the same model slots with [`ModelValue::Collection`]
/// and add the dedicated `on_collection_*` lifecycle, which PocketBase binds to
/// the model hooks (`core/collection_model.go`, priority `-99`). The resulting
/// order is:
///
/// ```text
/// create: on_collection_create -> on_model_create
///         -> validation
///         -> on_collection_validate -> on_model_validate
///         -> on_model_create_execute -> on_collection_create_execute
///         -> SQL
///         -> on_collection_after_create_success -> on_model_after_create_success
/// update: on_collection_update -> on_model_update
///         -> validation
///         -> on_collection_validate -> on_model_validate
///         -> on_model_update_execute -> on_collection_update_execute
///         -> SQL
///         -> on_collection_after_update_success -> on_model_after_update_success
/// delete: on_collection_delete -> on_model_delete -> on_model_delete_execute
///         -> on_collection_delete_execute -> drop table/row
///         -> on_collection_after_delete_success -> on_model_after_delete_success
/// ```
///
/// That collection-success-then-model-success order is the same `-99` proxy
/// shape as the record domain: PocketBase binds `OnCollectionAfter*Success` as
/// a `-99` handler on the `OnModelAfter*Success` chain
/// (`core/collection_model.go:88`, `:160`, `:232`), so the collection slot
/// reaches a default-priority model handler first. Ferrobase keeps that order
/// unchanged; collection writes never go through the record success slot.
///
/// `validation` is the model-validation stage of
/// [`App::save_collection_with_validation`] (the API's schema/rule/uniqueness
/// pass); [`App::save_collection`] leaves that stage empty. Both fire it after
/// the before hooks, so a create/update hook mutation is what validation and
/// the write see.
///
/// The collection validate/create/update/delete hooks may mutate
/// `event.collection`; the mutation is written back to the model and is what the
/// following hooks validate and persist (PocketBase's
/// `syncModelEventWithCollectionEvent`). Collection events are tagged with
/// `[collection.id, collection.name]`; record events use
/// `[collection.name, collection.id]`.
///
/// A pre-write hook error aborts the save as [`Error::Hook`] (the API maps it to
/// the generic `400`) and fires the collection after-error slot, which receives
/// the original message and can never mask it. The `after_*_success` slots run
/// after the commit; unlike the record and model success slots, a handler error
/// there is returned to the caller ([`Error::Hook`]) even though the write
/// already committed, matching PocketBase's `OnCollectionAfter*Success`.
#[derive(Default, Clone)]
pub struct AppHooks {
    /// Runs after the database and plugins are ready.
    pub on_bootstrap: Hook<BootstrapEvent>,
    /// Runs before the current bootstrap state is released.
    ///
    /// Fired by [`App::clear_bootstrap`] (and therefore by [`App::terminate`],
    /// following PocketBase's `App.Terminate` → `ClearBootstrap` order). A
    /// re-bootstrap fires it too, because [`App::bootstrap`] clears the
    /// previous state first, exactly like `core/base.go`.
    pub on_bootstrap_clear: Hook<BootstrapEvent>,
    /// Runs during graceful shutdown.
    pub on_terminate: Hook<TerminateEvent>,
    /// Runs after a settings snapshot was published.
    ///
    /// Fired at the end of [`App::reload_settings`] and [`App::save_settings`]
    /// (after log retention and after the new `Arc<Settings>` is visible through
    /// [`App::settings`]), and during [`App::bootstrap`] after plugins are registered
    /// (PocketBase registers plugins before `Bootstrap` and bootstrap calls
    /// `ReloadSettings`, whose `OnSettingsReload` hook is the same trigger). The event's `source` distinguishes the three paths and
    /// `old`/`new` expose both snapshots. A handler error is returned to the
    /// caller, mirroring Go's trigger return value.
    pub on_settings_reload: AsyncHook<SettingsEvent>,
    /// Runs before a new record-filesystem is created.
    ///
    /// Mirrors the PocketBase fork's `OnFilesystemCreate` (`FilesystemCreateEvent`):
    /// the event's [`FilesystemCreateEvent::filesystem`] starts empty, a handler
    /// may set it to mount its own backend (for example a bucket that steps
    /// aside from `settings.s3`, like the `s3-fallback` extension), and when it
    /// is still empty after the handlers run the local or S3 filesystem selected
    /// by the current settings is built (PocketBase's terminal default).
    ///
    /// Fired from [`App::async_storage`] whenever a filesystem is actually
    /// constructed — the first access after [`App::bootstrap`], and the next
    /// access after a settings save invalidated the cached one — and once from
    /// [`App::bootstrap`] itself when a handler is already bound. The hook is
    /// **not** tagged. A handler error aborts the construction and is returned
    /// to the caller ([`App::bootstrap`] fails, a request maps it to the
    /// filesystem-initialization failure).
    ///
    /// PocketBase's `e.Next()` has no equivalent here: handlers return
    /// `Ok(())` and the default construction happens after them.
    pub on_filesystem_create: AsyncHook<FilesystemCreateEvent>,
    /// Runs at the start of `GET /api/settings`, before the response is built.
    ///
    /// PocketBase's `OnSettingsListRequest`. The event carries the current
    /// settings snapshot, the actor and the request context. The hook is
    /// untagged (PocketBase declares it as a plain `Hook`). A handler error
    /// aborts the response with PocketBase's settings error envelope.
    pub on_settings_list_request: AsyncHook<SettingsListRequestEvent>,
    /// Runs at the start of `PATCH /api/settings`, before the patch is
    /// validated, applied and persisted.
    ///
    /// PocketBase's `OnSettingsUpdateRequest`. A handler may replace
    /// [`SettingsUpdateRequestEvent::new`], and the replacement is the snapshot
    /// that gets validated and stored (`event.New`). The hook is untagged. A
    /// handler error aborts before anything is persisted and maps to
    /// PocketBase's settings error envelope.
    pub on_settings_update_request: AsyncHook<SettingsUpdateRequestEvent>,
    /// Runs after a backup archive was created successfully.
    ///
    /// Fired by the API create endpoint and by [`App::trigger_backup_create`]
    /// callers after the archive is stored (the manager's active-operation slot
    /// is released by then, so a handler may start another backup). The
    /// automatic `__pbAutoBackup__` cron reports through the same slot via
    /// [`App::start_backup_hook_bridge`], so both paths fire exactly once per
    /// archive. Handler errors are logged and do not fail the completed
    /// operation.
    pub on_backup_create: AsyncHook<BackupEvent>,
    /// Runs after a backup archive was committed by a live restore, before the
    /// process restart.
    ///
    /// The database pools are already closed at this point (the restore is
    /// quiescing), so a handler should only inspect data it already holds. A
    /// handler error is logged and never blocks the restart. Handler errors and
    /// failed restores do not fire this slot (it is the observable
    /// after-commit point, not PocketBase's pre-restore `OnBackupRestore`).
    pub on_backup_restore: AsyncHook<BackupEvent>,
    /// Runs when a new collection enters the model create stage.
    ///
    /// PocketBase's `OnCollectionCreate`, bound to `OnModelCreate` with priority
    /// runs **before** [`AppHooks::on_model_create`]. The event
    /// carries the collection as prepared so far; a handler may mutate
    /// `event.collection` and the mutation is what the following hooks and the
    /// write see. A handler error aborts the save as [`Error::Hook`] and fires
    /// [`AppHooks::on_collection_after_create_error`]. Tag = collection id +
    /// name.
    pub on_collection_create: AsyncHook<CollectionEvent>,
    /// Runs when an existing collection enters the model update stage.
    ///
    /// PocketBase's `OnCollectionUpdate`, bound to `OnModelUpdate` with priority
    /// `-99`, so it runs **before** [`AppHooks::on_model_update`]. Same payload,
    /// mutation and error semantics as [`AppHooks::on_collection_create`]. Tag =
    /// collection id + name.
    pub on_collection_update: AsyncHook<CollectionEvent>,
    /// Runs when a collection enters the model delete stage.
    ///
    /// PocketBase's `OnCollectionDelete`, bound to `OnModelDelete`; it fires at
    /// the start of [`App::delete_collection`] before the reference integrity
    /// check and before [`AppHooks::on_model_delete`]. A handler may mutate
    /// `event.collection`, and the mutation is what the following delete hooks
    /// operate on. A handler error aborts the delete as [`Error::Hook`] and fires
    /// [`AppHooks::on_collection_after_delete_error`]. Tag = collection id +
    /// name.
    pub on_collection_delete: AsyncHook<CollectionEvent>,
    /// Runs at the validate stage of a collection create/update save.
    ///
    /// PocketBase's `OnCollectionValidate`, bound to `OnModelValidate` with
    /// priority `-99`, so it runs **before** [`AppHooks::on_model_validate`] for
    /// both a create and an update. Ferrobase fires it after the before hooks and
    /// after the caller's validation stage
    /// ([`App::save_collection_with_validation`]), so the event carries the
    /// already-validated collection, which a handler may still mutate; the
    /// mutation is what the execute slots and the write see. A handler error
    /// aborts the save as [`Error::Hook`] (the API maps it to the generic `400`)
    /// and fires the matching `on_collection_after_*_error` slot. Tag =
    /// collection id + name.
    pub on_collection_validate: AsyncHook<CollectionEvent>,
    /// Runs after collection validation succeeded and before the create SQL.
    ///
    /// PocketBase's `OnCollectionCreateExecute`, bound to
    /// `OnModelCreateExecute`; in Ferrobase it fires after
    /// [`AppHooks::on_model_create_execute`] and before
    /// [`App::save_collection_without_cache`]. The event carries the validated
    /// collection (with its id and generated fields); a handler may mutate it and
    /// the change is persisted. A handler error aborts the create before anything
    /// is written and fires [`AppHooks::on_collection_after_create_error`]. Tag =
    /// collection id + name.
    pub on_collection_create_execute: AsyncHook<CollectionEvent>,
    /// Runs after collection validation succeeded and before the update SQL.
    ///
    /// PocketBase's `OnCollectionUpdateExecute`; same payload and error semantics
    /// as [`AppHooks::on_collection_create_execute`], after
    /// [`AppHooks::on_model_update_execute`]. Tag = collection id + name.
    pub on_collection_update_execute: AsyncHook<CollectionEvent>,
    /// Runs after the delete model slots and before the table/row are dropped.
    ///
    /// PocketBase's `OnCollectionDeleteExecute`, bound to
    /// `OnModelDeleteExecute`; in Ferrobase it fires after
    /// [`AppHooks::on_model_delete_execute`] and before
    /// [`App::delete_collection_without_cache`]. A handler may mutate the
    /// collection and the mutation is what gets deleted. A handler error aborts
    /// before the write, so neither the row nor its table is removed, and fires
    /// [`AppHooks::on_collection_after_delete_error`]. Tag = collection id +
    /// name.
    pub on_collection_delete_execute: AsyncHook<CollectionEvent>,
    /// Runs at the start of a `POST /api/collections` request, before the body
    /// is parsed.
    ///
    /// PocketBase's `OnCollectionCreateRequest`. No collection exists yet, so the
    /// event carries only the actor and request context. The hook is untagged,
    /// like PocketBase's collection request hooks. A handler error aborts the
    /// request with PocketBase's `Failed to create collection.` `400` envelope.
    pub on_collection_create_request: AsyncHook<CollectionRequestEvent>,
    /// Runs at the start of a collection update request, before the body is
    /// parsed.
    ///
    /// PocketBase's `OnCollectionUpdateRequest`. The event carries the resolved
    /// collection; a handler may replace it and the handler then operates on the
    /// replacement. The hook is untagged. A handler error aborts the request with
    /// PocketBase's `400` collections envelope.
    pub on_collection_update_request: AsyncHook<CollectionRequestEvent>,
    /// Runs at the start of a collection delete request, before the row is
    /// loaded or removed.
    ///
    /// PocketBase's `OnCollectionDeleteRequest`. The event carries the resolved
    /// collection and is untagged. A handler error aborts before the delete
    /// transaction and maps to PocketBase's `400` collections envelope.
    pub on_collection_delete_request: AsyncHook<CollectionRequestEvent>,
    /// Runs at the start of a collection view request, before the row is loaded.
    ///
    /// PocketBase's `OnCollectionViewRequest`. The event carries the resolved
    /// collection and is untagged. A handler error aborts before the row load and
    /// maps to PocketBase's `400` collections envelope.
    pub on_collection_view_request: AsyncHook<CollectionRequestEvent>,
    /// Runs at the start of `GET /api/collections`, before any row is loaded.
    ///
    /// PocketBase's `OnCollectionsListRequest`. The event carries the actor and
    /// request context only; the hook is untagged. A handler error aborts the
    /// request with PocketBase's `400` collections envelope.
    pub on_collections_list_request: AsyncHook<CollectionsListRequestEvent>,
    /// Runs at the start of `PUT /api/collections/import`, before the payload is
    /// applied.
    ///
    /// PocketBase's `OnCollectionsImportRequest`. Both the submitted collections
    /// and the `delete_missing` flag are mutable, and the resulting values are
    /// what gets imported. The hook is untagged. A handler error aborts the
    /// import before any write and maps to PocketBase's collections envelope.
    pub on_collections_import_request: AsyncHook<CollectionsImportRequestEvent>,
    /// Runs after a collection create committed and the cache was refreshed.
    ///
    /// PocketBase's `OnCollectionAfterCreateSuccess`. It fires once per
    /// successful save, after [`AppHooks::on_collection_create_execute`] and the
    /// commit, and replaces the old Ferrobase "after write" meaning of
    /// [`AppHooks::on_collection_create`]. Unlike the record and model success
    /// slots, a handler error is returned to the caller as [`Error::Hook`]: the
    /// collection already exists and cannot be rolled back, but PocketBase still
    /// reports the hook failure. Tag = collection id + name.
    pub on_collection_after_create_success: AsyncHook<CollectionEvent>,
    /// Runs after a collection update committed and the cache was refreshed.
    ///
    /// PocketBase's `OnCollectionAfterUpdateSuccess`; same payload and
    /// propagated-error semantics as
    /// [`AppHooks::on_collection_after_create_success`]. Tag = collection id +
    /// name.
    pub on_collection_after_update_success: AsyncHook<CollectionEvent>,
    /// Runs after a collection and its table were deleted and the cache
    /// reloaded.
    ///
    /// PocketBase's `OnCollectionAfterDeleteSuccess`; the event carries the
    /// removed collection. A handler error is returned to the caller as
    /// [`Error::Hook`] even though the delete already committed (PocketBase
    /// reports it too). Tag = collection id + name.
    pub on_collection_after_delete_success: AsyncHook<CollectionEvent>,
    /// Runs when a collection create failed.
    ///
    /// PocketBase's `OnCollectionAfterCreateError`. The event carries the
    /// attempted collection, the action and the original error message. It fires
    /// for every failed create: a validate/create/execute hook error and a
    /// persistence error. Handler errors are logged only and never mask the
    /// original failure. Tag = collection id + name.
    pub on_collection_after_create_error: AsyncHook<CollectionErrorEvent>,
    /// Runs when a collection update failed.
    ///
    /// PocketBase's `OnCollectionAfterUpdateError`; see
    /// [`AppHooks::on_collection_after_create_error`] for the payload and the
    /// log-only error semantics. Tag = collection id + name.
    pub on_collection_after_update_error: AsyncHook<CollectionErrorEvent>,
    /// Runs when a collection delete failed.
    ///
    /// PocketBase's `OnCollectionAfterDeleteError`; the original error is
    /// preserved and handler errors are logged only. Tag = collection id + name.
    pub on_collection_after_delete_error: AsyncHook<CollectionErrorEvent>,
    /// Runs immediately before the schema validation pass of a model save.
    ///
    /// PocketBase's `OnModelValidate`. Ferrobase has no generic reflected
    /// `Model`, so this slot fires for records through the shared record
    /// pipeline ([`crate::events::ModelValue::Record`]), for collection writes
    /// ([`crate::events::ModelValue::Collection`]) and for request activity
    /// logs written outside either pipeline ([`crate::events::ModelValue::Other`]
    /// with table `_logs`). The event carries the model as prepared so far
    /// (`action` distinguishes a create from an update). A handler error aborts
    /// the save with the generic `400` envelope and fires the matching
    /// `on_model_after_*_error` slot.
    pub on_model_validate: AsyncHook<ModelEvent>,
    /// Runs at the start of a record create, before the create rule, uploads
    /// and validation.
    ///
    /// PocketBase's `OnModelCreate`; the record-level
    /// [`AppHooks::on_record_create`] fires first because it is the outer
    /// Ferrobase layer. A handler error aborts the create with the generic `400`
    /// envelope and fires the error slots without writing anything.
    pub on_model_create: AsyncHook<ModelEvent>,
    /// Runs after validation succeeded and before the create SQL is executed.
    ///
    /// PocketBase's `OnModelCreateExecute`. A handler error aborts before the
    /// row is written and fires the error slots (uploads are cleaned up first).
    pub on_model_create_execute: AsyncHook<ModelEvent>,
    /// Runs after a create committed, before the record-level success hook.
    ///
    /// PocketBase's `OnModelAfterCreateSuccess`. The event carries the stored
    /// record (including `expand`); handler errors are logged because the row
    /// already exists.
    pub on_model_after_create_success: AsyncHook<ModelEvent>,
    /// Runs when a create failed after the model create stage began.
    ///
    /// PocketBase's `OnModelAfterCreateError`; fires before the record-level
    /// error hook. Handler errors are logged and never mask the original
    /// failure.
    pub on_model_after_create_error: AsyncHook<ModelErrorEvent>,
    /// Runs at the start of a record update, before the update rule, form
    /// preparation and validation (and after [`AppHooks::on_record_update`]).
    ///
    /// PocketBase's `OnModelUpdate`. A handler error aborts with the generic
    /// `400` envelope and fires the error slots before anything is written.
    pub on_model_update: AsyncHook<ModelEvent>,
    /// Runs after update validation succeeded and before the update SQL.
    ///
    /// PocketBase's `OnModelUpdateExecute`. A handler error aborts before the
    /// row is written and fires the error slots (staged uploads are cleaned up).
    pub on_model_update_execute: AsyncHook<ModelEvent>,
    /// Runs after an update committed, before the record-level success hook.
    ///
    /// PocketBase's `OnModelAfterUpdateSuccess`; the event carries the stored
    /// record (including `expand`). Handler errors are logged.
    pub on_model_after_update_success: AsyncHook<ModelEvent>,
    /// Runs when an update failed after the model update stage began.
    ///
    /// PocketBase's `OnModelAfterUpdateError`, before the record-level error
    /// hook. Handler errors are logged and never mask the original failure.
    pub on_model_after_update_error: AsyncHook<ModelErrorEvent>,
    /// Runs at the start of a record delete, before the delete rule check and
    /// the row load (and after [`AppHooks::on_record_delete`]).
    ///
    /// PocketBase's `OnModelDelete`; the event initially carries only the
    /// target id. A handler error aborts with the generic `400` envelope and
    /// fires the error slots without deleting anything.
    pub on_model_delete: AsyncHook<ModelEvent>,
    /// Runs after the row was loaded and before the delete transaction/cascade.
    ///
    /// PocketBase's `OnModelDeleteExecute`; the event carries the stored record.
    /// A handler error aborts before the transaction so nothing is deleted and
    /// fires the error slots.
    pub on_model_delete_execute: AsyncHook<ModelEvent>,
    /// Runs after a delete committed and the realtime effects were dispatched,
    /// before the record-level success hook.
    ///
    /// PocketBase's `OnModelAfterDeleteSuccess`. Handler errors are logged; the
    /// row is already gone.
    pub on_model_after_delete_success: AsyncHook<ModelEvent>,
    /// Runs when a delete failed after the model delete stage began.
    ///
    /// PocketBase's `OnModelAfterDeleteError`, before the record-level error
    /// hook. Handler errors are logged and never mask the original failure.
    pub on_model_after_delete_error: AsyncHook<ModelErrorEvent>,
    /// Runs before a record create is written by the shared record pipeline
    /// (HTTP `POST .../records`, the internal create and
    /// `RecordService::save`).
    ///
    /// This is PocketBase's `OnRecordCreate` stage: the submitted data is
    /// prepared and has an id, while the pipeline's rule check and validation
    /// still run afterwards. A handler error aborts the write with the generic
    /// `400` envelope and fires `on_record_create_error`.
    pub on_record_create: AsyncHook<RecordEvent>,
    /// Runs after a record create succeeded.
    ///
    /// The event carries the hydrated stored record (including `expand` when
    /// the request asked for it), after the row was committed and the realtime
    /// event broadcast. Handler errors are logged; the row already exists.
    pub on_record_create_success: AsyncHook<RecordEvent>,
    /// Runs after a record create failed, for any failure after
    /// [`AppHooks::on_record_create`]. The event carries the attempted record
    /// and the prepared API error message. Handler errors are logged and never
    /// mask the original failure.
    pub on_record_create_error: AsyncHook<RecordErrorEvent>,
    /// Runs before a record update is written by the shared record pipeline
    /// (HTTP record update and `RecordService::save`).
    ///
    /// Fires after the `nil`-rule gate and before the update rule, form
    /// preparation and validation; see [`AppHooks::on_record_create`] for the
    /// abort/error semantics.
    pub on_record_update: AsyncHook<RecordEvent>,
    /// Runs after a record update succeeded (see
    /// [`AppHooks::on_record_create_success`]).
    pub on_record_update_success: AsyncHook<RecordEvent>,
    /// Runs after a record update failed (see
    /// [`AppHooks::on_record_create_error`]).
    pub on_record_update_error: AsyncHook<RecordErrorEvent>,
    /// Runs before a record delete by the shared record pipeline (HTTP
    /// `DELETE` and `RecordService::delete`), after the `nil`-rule gate and
    /// before the delete rule check.
    ///
    /// The before/error event initially carries only the target id (the row is
    /// loaded after the rule); later failures and the success event carry the
    /// stored record.
    pub on_record_delete: AsyncHook<RecordEvent>,
    /// Runs after a record delete succeeded, after the relation cascade
    /// committed and the realtime effects were dispatched.
    pub on_record_delete_success: AsyncHook<RecordEvent>,
    /// Runs after a record delete failed (see
    /// [`AppHooks::on_record_create_error`]).
    pub on_record_delete_error: AsyncHook<RecordErrorEvent>,
    /// Runs before the record schema validation pass of a create or update,
    /// after the rule check and form preparation.
    ///
    /// PocketBase's `OnRecordValidate` (`RecordEvent`). It fires before
    /// [`AppHooks::on_record_create_execute`]/
    /// [`AppHooks::on_record_update_execute`] and before any schema validation,
    /// once per create/update through both the HTTP handlers and
    /// `RecordService`. A handler error aborts the write with PocketBase's `400`
    /// validation envelope. Tag = the collection name.
    pub on_record_validate: AsyncHook<RecordEvent>,
    /// Runs after validation succeeded and immediately before the INSERT.
    ///
    /// PocketBase's `OnRecordCreateExecute`. It is the last hook before the row
    /// is written, so mutations made here are persisted (PocketBase's documented
    /// "force a field after validation" use case). A handler error aborts the
    /// write with the generic `400` envelope and fires the create error slots.
    /// Tag = the collection name.
    pub on_record_create_execute: AsyncHook<RecordEvent>,
    /// Runs after validation succeeded and immediately before the UPDATE.
    ///
    /// PocketBase's `OnRecordUpdateExecute`; mutations are persisted and a
    /// handler error aborts before the row is written. Tag = the collection
    /// name.
    pub on_record_update_execute: AsyncHook<RecordEvent>,
    /// Runs after the record row was loaded and immediately before the DELETE
    /// (and its relation cascade).
    ///
    /// PocketBase's `OnRecordDeleteExecute`. The event carries the stored record;
    /// a handler error aborts before the delete transaction, so nothing is
    /// removed. Tag = the collection name.
    pub on_record_delete_execute: AsyncHook<RecordEvent>,
    /// Runs before a record is serialized into a list/view/create/update
    /// response, after the expand.
    ///
    /// PocketBase's `OnRecordEnrich` (`RecordEnrichEvent`). It fires once per
    /// serialized record and before the response body is built; mutations are
    /// visible in the response only and are never persisted. A handler error
    /// aborts the response with the generic `400` envelope. Tag = the collection
    /// name.
    pub on_record_enrich: AsyncHook<RecordEnrichEvent>,
    /// Runs after the records-list query (page and count) was built and before
    /// it executes.
    ///
    /// PocketBase's `OnRecordsListQuery` (`RecordsListQueryEvent`). The event
    /// carries the built `SelectQuery` (`query_mut()`): a handler may append
    /// `AND`/`OR` conditions, change the ordering, `LIMIT`/`OFFSET` or the
    /// skip-total flag, and both the returned page and its `totalItems` follow
    /// the mutated handle. `resolver_mut()` maps dotted field paths to SQL. A
    /// handler error aborts the list request with the generic `400` envelope.
    /// Tag = the collection name.
    pub on_records_list_query: AsyncHook<RecordsListQueryEvent>,
    /// Runs after the single-record view query was built and before it
    /// executes.
    ///
    /// PocketBase's `OnRecordViewQuery` (`RecordQueryEvent`). The event carries
    /// the built `SelectQuery` (`query_mut()`, rule clause included) and the
    /// endpoint's resolver; a handler may narrow it, and a query that matches no
    /// row follows the normal `404` path. A handler error aborts the request with
    /// the generic `400` envelope. Tag = the collection name.
    pub on_record_view_query: AsyncHook<RecordQueryEvent>,
    /// Runs after the single-record update query was built and before it
    /// executes.
    ///
    /// PocketBase's `OnRecordUpdateQuery`; same payload, mutation and error
    /// semantics as [`AppHooks::on_record_view_query`]. Tag = the collection
    /// name.
    pub on_record_update_query: AsyncHook<RecordQueryEvent>,
    /// Runs after the single-record delete query was built and before it
    /// executes.
    ///
    /// PocketBase's `OnRecordDeleteQuery`; same payload, mutation and error
    /// semantics as [`AppHooks::on_record_view_query`]. Tag = the collection
    /// name.
    pub on_record_delete_query: AsyncHook<RecordQueryEvent>,
    /// Runs at the start of an HTTP `POST /api/collections/{collection}/records`
    /// request, before the request body is parsed.
    ///
    /// This is PocketBase's `OnRecordCreateRequest` API-layer hook, distinct
    /// from the model-stage [`AppHooks::on_record_create`]. The collection is
    /// resolved and the event carries it with the actor and request context; no
    /// record exists yet. A handler error aborts the request with the generic
    /// `400` envelope before any body parsing or write happens.
    pub on_record_create_request: AsyncHook<RecordRequestEvent>,
    /// Runs at the start of an HTTP record update request, before the body is
    /// parsed.
    ///
    /// PocketBase's `OnRecordUpdateRequest`. The event carries the resolved
    /// collection, the target id and the request metadata. A handler error
    /// aborts before parsing, rule evaluation or the pipeline call.
    pub on_record_update_request: AsyncHook<RecordRequestEvent>,
    /// Runs at the start of an HTTP record delete request.
    ///
    /// PocketBase's `OnRecordDeleteRequest`. The event carries the resolved
    /// collection, the target id and the request metadata. A handler error
    /// aborts before the pipeline loads or deletes the row.
    pub on_record_delete_request: AsyncHook<RecordRequestEvent>,
    /// Runs at the start of an HTTP records list request, before the query
    /// parameters are parsed and before any row is loaded.
    ///
    /// PocketBase's `OnRecordsListRequest`. The event carries the resolved
    /// collection and the request metadata (no record). A handler error aborts
    /// the request with the generic `400` envelope.
    pub on_records_list_request: AsyncHook<RecordRequestEvent>,
    /// Runs at the start of an HTTP record view request, after collection/auth
    /// resolution and before the row is loaded.
    ///
    /// PocketBase's `OnRecordViewRequest`. The event carries the resolved
    /// collection, the target id and the request metadata. A handler error
    /// aborts the request with the generic `400` envelope.
    pub on_record_view_request: AsyncHook<RecordRequestEvent>,
    /// Runs after a record authenticated successfully and before the auth token
    /// response is built (`AuthFlow::Auth`).
    ///
    /// PocketBase's `OnRecordAuthRequest`. A handler may replace the signed
    /// `token` and `meta`, and the response reflects the replacement. A handler
    /// error aborts the token response. Tag = the auth collection name.
    pub on_record_auth_request: AsyncHook<RecordAuthRequestEvent>,
    /// Runs before the identity/password credential check
    /// (`AuthFlow::WithPassword`).
    ///
    /// PocketBase's `OnRecordAuthWithPasswordRequest`. `identity`,
    /// `identity_field` and `password` are mutable, so a handler may normalize or
    /// replace the credentials that are then verified. A handler error aborts
    /// before the check. Tag = the auth collection name.
    pub on_record_auth_with_password_request: AsyncHook<RecordAuthWithPasswordRequestEvent>,
    /// Runs before the one-time-password code is verified
    /// (`AuthFlow::WithOtp`).
    ///
    /// PocketBase's `OnRecordAuthWithOTPRequest`. The event carries the `_otps`
    /// record the submitted id resolved to; a handler may replace it. A handler
    /// error aborts before the code check. Tag = the auth collection name.
    pub on_record_auth_with_otp_request: AsyncHook<RecordAuthWithOtpRequestEvent>,
    /// Runs before an auth token is refreshed (`AuthFlow::Refresh`).
    ///
    /// PocketBase's `OnRecordAuthRefreshRequest`; a handler error aborts the
    /// refresh before a new token is signed. Tag = the auth collection name.
    pub on_record_auth_refresh_request: AsyncHook<RecordAuthRefreshRequestEvent>,
    /// Runs before a new one-time password is generated and mailed
    /// (`AuthFlow::RequestOtp`).
    ///
    /// PocketBase's `OnRecordRequestOTPRequest`. `password` carries the plaintext
    /// of the generated OTP and is mutable before the mail is rendered. A handler
    /// error aborts before the OTP record is created. Tag = the auth collection
    /// name.
    pub on_record_request_otp_request: AsyncHook<RecordRequestOtpRequestEvent>,
    /// Runs before a password-reset token and mail are created
    /// (`AuthFlow::RequestPasswordReset`).
    ///
    /// PocketBase's `OnRecordRequestPasswordResetRequest`; a handler error aborts
    /// the request before the reset token/mail is produced. Tag = the auth
    /// collection name.
    pub on_record_request_password_reset_request: AsyncHook<RecordRequestPasswordResetRequestEvent>,
    /// Runs before a verification token and mail are created
    /// (`AuthFlow::RequestVerification`).
    ///
    /// PocketBase's `OnRecordRequestVerificationRequest`; a handler error aborts
    /// the request before the verification token/mail is produced. Tag = the auth
    /// collection name.
    pub on_record_request_verification_request: AsyncHook<RecordRequestVerificationRequestEvent>,
    /// Runs before an email-change token and mail are created
    /// (`AuthFlow::RequestEmailChange`).
    ///
    /// PocketBase's `OnRecordRequestEmailChangeRequest`. `new_email` is mutable
    /// and is the address the change mail is sent to. A handler error aborts the
    /// request. Tag = the auth collection name.
    pub on_record_request_email_change_request: AsyncHook<RecordRequestEmailChangeRequestEvent>,
    /// Runs before a password reset is confirmed and applied
    /// (`AuthFlow::ConfirmPasswordReset`).
    ///
    /// PocketBase's `OnRecordConfirmPasswordResetRequest`. `token` and `password`
    /// are mutable; an invalid token still returns PocketBase's `400`. A handler
    /// error aborts the confirmation. Tag = the auth collection name.
    pub on_record_confirm_password_reset_request: AsyncHook<RecordConfirmPasswordResetRequestEvent>,
    /// Runs before a verification is confirmed (`AuthFlow::ConfirmVerification`).
    ///
    /// PocketBase's `OnRecordConfirmVerificationRequest`; `token` is mutable and
    /// an invalid token still returns PocketBase's `400`. A handler error aborts
    /// the confirmation. Tag = the auth collection name.
    pub on_record_confirm_verification_request: AsyncHook<RecordConfirmVerificationRequestEvent>,
    /// Runs before an email change is confirmed and applied
    /// (`AuthFlow::ConfirmEmailChange`).
    ///
    /// PocketBase's `OnRecordConfirmEmailChangeRequest`; `token` and `new_email`
    /// are mutable. A handler error aborts the confirmation. Tag = the auth
    /// collection name.
    pub on_record_confirm_email_change_request: AsyncHook<RecordConfirmEmailChangeRequestEvent>,
    /// Runs after an OAuth2 provider user info was fetched and before the
    /// external-auth record is created or updated (`AuthFlow::WithOAuth2`).
    ///
    /// PocketBase's `OnRecordAuthWithOAuth2Request`
    /// (`core/base.go:1166`, triggered from
    /// `apis/record_auth_with_oauth2.go:154`). The event carries `provider`,
    /// `is_new_record`, the provider user info in `meta`, and the resolved
    /// `record` once linked. A handler error aborts before the external-auth
    /// insert/link. Tag = the auth collection name.
    pub on_record_auth_with_oauth2_request: AsyncHook<RecordAuthWithOAuth2RequestEvent>,
    /// Runs before an outgoing mail message is handed to the transport.
    ///
    /// Fired exactly once per [`App::send_mail`] call (PocketBase registers
    /// this on the mailer's `SendInterceptor`, so every transport send passes
    /// through it). The handler may replace [`MailerEvent::message`]; the
    /// resulting message is what the transport sends. A handler error aborts
    /// the send and is returned to the caller.
    pub on_mailer_send: AsyncHook<MailerEvent>,
    /// Runs after a password-reset mail was rendered and before the transport
    /// send (`MailerRecordFlow::PasswordReset`).
    ///
    /// PocketBase's `OnMailerRecordPasswordResetSend`. `message` and `meta` are
    /// mutable; a handler error aborts the send and propagates to the caller.
    /// This flow-specific slot runs before [`AppHooks::on_mailer_send`]. Tag =
    /// the auth collection name.
    pub on_mailer_record_password_reset_send: AsyncHook<MailerRecordEvent>,
    /// Runs after a verification mail was rendered and before the transport send
    /// (`MailerRecordFlow::Verification`).
    ///
    /// PocketBase's `OnMailerRecordVerificationSend`; see
    /// [`AppHooks::on_mailer_record_password_reset_send`] for the mutation/error
    /// semantics and the ordering before the generic mailer hook. Tag = the auth
    /// collection name.
    pub on_mailer_record_verification_send: AsyncHook<MailerRecordEvent>,
    /// Runs after an email-change mail was rendered and before the transport
    /// send (`MailerRecordFlow::EmailChange`).
    ///
    /// PocketBase's `OnMailerRecordEmailChangeSend`; see
    /// [`AppHooks::on_mailer_record_password_reset_send`] for the mutation/error
    /// semantics. Tag = the auth collection name.
    pub on_mailer_record_email_change_send: AsyncHook<MailerRecordEvent>,
    /// Runs after a one-time-password mail was rendered and before the transport
    /// send (`MailerRecordFlow::Otp`).
    ///
    /// PocketBase's `OnMailerRecordOTPSend`; see
    /// [`AppHooks::on_mailer_record_password_reset_send`] for the mutation/error
    /// semantics. Tag = the auth collection name.
    pub on_mailer_record_otp_send: AsyncHook<MailerRecordEvent>,
    /// Runs after an auth-alert mail was rendered and before the transport send
    /// (`MailerRecordFlow::AuthAlert`).
    ///
    /// PocketBase's `OnMailerRecordAuthAlertSend`; the alert is mailed after a
    /// successful password auth from a new device/location. See
    /// [`AppHooks::on_mailer_record_password_reset_send`] for the mutation/error
    /// semantics. Tag = the auth collection name.
    pub on_mailer_record_auth_alert_send: AsyncHook<MailerRecordEvent>,
    /// Runs at the start of `POST /api/batch`, before the first sub-request
    /// executes.
    ///
    /// PocketBase's `OnBatchRequest` (`BatchRequestEvent`). `items` is mutable:
    /// method/url/body/headers changes are applied and items may be dropped or
    /// added (changing the count or order drops the staged uploads, see
    /// [`crate::events::BatchItem`]). A handler error aborts the whole batch with
    /// the generic `400` envelope. The hook is untagged.
    pub on_batch_request: AsyncHook<BatchRequestEvent>,
    /// Runs after a file download resolved and authorized the record/file and
    /// before any bytes are read or streamed.
    ///
    /// Fired once per `GET`/`HEAD /api/files/{collection}/{record}/{filename}`
    /// after the collection, record, file field, protected-file authorization
    /// and thumbnail fallback are resolved. A handler error aborts the
    /// download; the API maps it to PocketBase's generic `400` error envelope.
    pub on_file_download: AsyncHook<FileEvent>,
    /// Runs after a short-lived file token was signed and before the
    /// `{"token": ...}` response.
    ///
    /// Fired once per `POST /api/files/token`. The handler sees the addressed
    /// record and may replace [`FileEvent::token`] (PocketBase's
    /// `FileTokenRequestEvent.Token`). A handler error aborts the response;
    /// the API maps it to PocketBase's generic `400` error envelope.
    pub on_file_token: AsyncHook<FileEvent>,
    /// Runs when a realtime SSE client is about to be registered.
    ///
    /// Fired by `GET /api/realtime` after the fresh [`crate::App::realtime_broker`]
    /// client was created and its IP metadata was stored, before the broker
    /// registers it and before the `PB_CONNECT` frame is queued. The event is
    /// PocketBase's `OnRealtimeConnectRequest`: a handler may add
    /// [`RealtimeConnectEvent::subscriptions`] and a handler error aborts the
    /// connection before registration, so no dangling client is left behind.
    /// Raw handler errors map to PocketBase's generic `400` envelope.
    pub on_realtime_connect: AsyncHook<RealtimeConnectEvent>,
    /// Runs when a realtime client updates its subscriptions.
    ///
    /// Fired by `POST /api/realtime` after the form was validated, the client
    /// was resolved and the auth transition was checked, before the broker
    /// applies the new list. A handler may replace
    /// [`RealtimeSubscribeEvent::subscriptions`]; the resulting list replaces
    /// **all** previous subscriptions, like PocketBase's
    /// `RealtimeSubscribeRequestEvent`. A handler error aborts the update
    /// without touching the client's current subscriptions and maps to
    /// PocketBase's generic `400` envelope.
    pub on_realtime_subscribe: AsyncHook<RealtimeSubscribeEvent>,
    /// Runs before every realtime SSE frame is written to a client.
    ///
    /// Fired by the `GET /api/realtime` stream for the `PB_CONNECT` frame and
    /// every broadcast message, after the message left the broker outbox and
    /// before it is framed. A handler may replace
    /// [`RealtimeMessageEvent::name`]/[`RealtimeMessageEvent::message`]; the
    /// stream writes the resulting values. A handler error closes the
    /// connection without writing the frame (PocketBase's
    /// `OnRealtimeMessageSend` abort path). With no handler bound the stream
    /// keeps its plain framing fast path and bytes are unchanged.
    pub on_realtime_message: AsyncHook<RealtimeMessageEvent>,
}

impl AppHooks {
    /// Returns whether at least one handler is registered for `kind`.
    ///
    /// This is the bridge between the stable [`HookKind`] plugin ABI and the
    /// host slots: every kind maps to exactly one [`AppHooks`] field. The check
    /// is `is_empty()`-fast, so a hot trigger point may call it before building
    /// an event payload.
    ///
    /// [`HookKind::Serve`] always returns `false`: it is not an [`AppHooks`]
    /// slot but the host lifecycle hook behind `ServerBuilder::on_serve`.
    #[must_use]
    pub fn is_bound(&self, kind: HookKind) -> bool {
        use HookKind::*;

        match kind {
            // Lifecycle: the host fires these directly.
            Bootstrap => !self.on_bootstrap.is_empty(),
            BootstrapClear => !self.on_bootstrap_clear.is_empty(),
            Terminate => !self.on_terminate.is_empty(),
            // Host lifecycle hook (`ServerBuilder::on_serve`), not an AppHooks slot.
            Serve => false,
            // Filesystem.
            FilesystemCreate => !self.on_filesystem_create.is_empty(),
            // Settings.
            SettingsReload => !self.on_settings_reload.is_empty(),
            SettingsListRequest => !self.on_settings_list_request.is_empty(),
            SettingsUpdateRequest => !self.on_settings_update_request.is_empty(),
            // Backups.
            BackupCreate => !self.on_backup_create.is_empty(),
            BackupRestore => !self.on_backup_restore.is_empty(),
            // Collections.
            CollectionCreate => !self.on_collection_create.is_empty(),
            CollectionUpdate => !self.on_collection_update.is_empty(),
            CollectionDelete => !self.on_collection_delete.is_empty(),
            CollectionValidate => !self.on_collection_validate.is_empty(),
            CollectionCreateExecute => !self.on_collection_create_execute.is_empty(),
            CollectionUpdateExecute => !self.on_collection_update_execute.is_empty(),
            CollectionDeleteExecute => !self.on_collection_delete_execute.is_empty(),
            CollectionCreateRequest => !self.on_collection_create_request.is_empty(),
            CollectionUpdateRequest => !self.on_collection_update_request.is_empty(),
            CollectionDeleteRequest => !self.on_collection_delete_request.is_empty(),
            CollectionViewRequest => !self.on_collection_view_request.is_empty(),
            CollectionsListRequest => !self.on_collections_list_request.is_empty(),
            CollectionsImportRequest => !self.on_collections_import_request.is_empty(),
            CollectionAfterCreateSuccess => !self.on_collection_after_create_success.is_empty(),
            CollectionAfterCreateError => !self.on_collection_after_create_error.is_empty(),
            CollectionAfterUpdateSuccess => !self.on_collection_after_update_success.is_empty(),
            CollectionAfterUpdateError => !self.on_collection_after_update_error.is_empty(),
            CollectionAfterDeleteSuccess => !self.on_collection_after_delete_success.is_empty(),
            CollectionAfterDeleteError => !self.on_collection_after_delete_error.is_empty(),
            // Models.
            ModelValidate => !self.on_model_validate.is_empty(),
            ModelCreate => !self.on_model_create.is_empty(),
            ModelCreateExecute => !self.on_model_create_execute.is_empty(),
            ModelAfterCreateSuccess => !self.on_model_after_create_success.is_empty(),
            ModelAfterCreateError => !self.on_model_after_create_error.is_empty(),
            ModelUpdate => !self.on_model_update.is_empty(),
            ModelUpdateExecute => !self.on_model_update_execute.is_empty(),
            ModelAfterUpdateSuccess => !self.on_model_after_update_success.is_empty(),
            ModelAfterUpdateError => !self.on_model_after_update_error.is_empty(),
            ModelDelete => !self.on_model_delete.is_empty(),
            ModelDeleteExecute => !self.on_model_delete_execute.is_empty(),
            ModelAfterDeleteSuccess => !self.on_model_after_delete_success.is_empty(),
            ModelAfterDeleteError => !self.on_model_after_delete_error.is_empty(),
            // Record pipeline.
            RecordCreate => !self.on_record_create.is_empty(),
            RecordCreateSuccess => !self.on_record_create_success.is_empty(),
            RecordCreateError => !self.on_record_create_error.is_empty(),
            RecordUpdate => !self.on_record_update.is_empty(),
            RecordUpdateSuccess => !self.on_record_update_success.is_empty(),
            RecordUpdateError => !self.on_record_update_error.is_empty(),
            RecordDelete => !self.on_record_delete.is_empty(),
            RecordDeleteSuccess => !self.on_record_delete_success.is_empty(),
            RecordDeleteError => !self.on_record_delete_error.is_empty(),
            RecordValidate => !self.on_record_validate.is_empty(),
            RecordCreateExecute => !self.on_record_create_execute.is_empty(),
            RecordUpdateExecute => !self.on_record_update_execute.is_empty(),
            RecordDeleteExecute => !self.on_record_delete_execute.is_empty(),
            RecordEnrich => !self.on_record_enrich.is_empty(),
            // Record queries.
            RecordsListQuery => !self.on_records_list_query.is_empty(),
            RecordViewQuery => !self.on_record_view_query.is_empty(),
            RecordUpdateQuery => !self.on_record_update_query.is_empty(),
            RecordDeleteQuery => !self.on_record_delete_query.is_empty(),
            // Record HTTP requests.
            RecordCreateRequest => !self.on_record_create_request.is_empty(),
            RecordUpdateRequest => !self.on_record_update_request.is_empty(),
            RecordDeleteRequest => !self.on_record_delete_request.is_empty(),
            RecordsListRequest => !self.on_records_list_request.is_empty(),
            RecordViewRequest => !self.on_record_view_request.is_empty(),
            // Record auth.
            RecordAuthRequest => !self.on_record_auth_request.is_empty(),
            RecordAuthWithPasswordRequest => !self.on_record_auth_with_password_request.is_empty(),
            RecordAuthWithOtpRequest => !self.on_record_auth_with_otp_request.is_empty(),
            RecordAuthRefreshRequest => !self.on_record_auth_refresh_request.is_empty(),
            RecordAuthWithOauth2Request => !self.on_record_auth_with_oauth2_request.is_empty(),
            RecordRequestOtpRequest => !self.on_record_request_otp_request.is_empty(),
            RecordRequestPasswordResetRequest => {
                !self.on_record_request_password_reset_request.is_empty()
            }
            RecordRequestVerificationRequest => {
                !self.on_record_request_verification_request.is_empty()
            }
            RecordRequestEmailChangeRequest => {
                !self.on_record_request_email_change_request.is_empty()
            }
            RecordConfirmPasswordResetRequest => {
                !self.on_record_confirm_password_reset_request.is_empty()
            }
            RecordConfirmVerificationRequest => {
                !self.on_record_confirm_verification_request.is_empty()
            }
            RecordConfirmEmailChangeRequest => {
                !self.on_record_confirm_email_change_request.is_empty()
            }
            // Mailer.
            MailerSend => !self.on_mailer_send.is_empty(),
            MailerRecordPasswordResetSend => !self.on_mailer_record_password_reset_send.is_empty(),
            MailerRecordVerificationSend => !self.on_mailer_record_verification_send.is_empty(),
            MailerRecordEmailChangeSend => !self.on_mailer_record_email_change_send.is_empty(),
            MailerRecordOtpSend => !self.on_mailer_record_otp_send.is_empty(),
            MailerRecordAuthAlertSend => !self.on_mailer_record_auth_alert_send.is_empty(),
            // Batch.
            BatchRequest => !self.on_batch_request.is_empty(),
            // Files.
            FileDownload => !self.on_file_download.is_empty(),
            FileToken => !self.on_file_token.is_empty(),
            // Realtime.
            RealtimeConnect => !self.on_realtime_connect.is_empty(),
            RealtimeSubscribe => !self.on_realtime_subscribe.is_empty(),
            RealtimeMessageSend => !self.on_realtime_message.is_empty(),
            // `HookKind` is `#[non_exhaustive]`: a kind added by a newer plugin
            // ABI has no slot in this build.
            _ => false,
        }
    }

    /// Returns every kind that currently has at least one handler.
    ///
    /// The result follows [`HookKind::ALL`] order, so it is stable for
    /// diagnostics and tests. [`HookKind::Serve`] is never included because it
    /// has no [`AppHooks`] slot.
    #[must_use]
    pub fn bound_kinds(&self) -> Vec<HookKind> {
        HookKind::ALL
            .iter()
            .copied()
            .filter(|kind| self.is_bound(*kind))
            .collect()
    }
}

/// Compile-time extension point.
///
/// Implement this trait in your own crate and register it with
/// [`App::use_plugin`]. Registration runs before the bootstrap hook, so a
/// plugin can bind hooks and inspect app state. There is no plugin route
/// registry yet; see `docs/rfc/0001-dbx-layer.md` and the Rust Routing page.
pub trait Plugin: Send + Sync {
    /// Stable plugin name used in logs and diagnostics.
    fn name(&self) -> &'static str;

    /// Called once during bootstrap.
    fn register(&self, _app: &mut App) -> Result<()> {
        Ok(())
    }
}

/// Record-file storage built for one settings snapshot.
///
/// Keeping the snapshot `Arc` around makes the cache self-invalidating: a new
/// `save_settings`/`reload_settings` publishes a different `Arc<Settings>`, so
/// a stale store is never reused even if invalidation is missed.
struct CachedStorage {
    settings: SharedSettings,
    storage: Arc<Storage>,
}

/// A weak, cloneable handle to the running [`App`].
///
/// This is Ferrobase's counterpart of PocketBase's `e.App` field: every hook
/// event carries `app: Option<AppHandle>` so a handler can reach the
/// application (settings, collections, database, backups, ...) without the
/// payload owning it.
///
/// The handle is intentionally weak. An event may outlive the app (a queued
/// hook, a test that dropped the router), and holding a strong reference would
/// keep the database and background tasks alive forever. Call
/// [`AppHandle::upgrade`] to get the `Arc<App>` for the duration of the
/// handler; [`AppHandle::is_alive`] answers the same question without keeping
/// it alive.
///
/// The handle is only installed by the composition roots that own an
/// `Arc<App>` (the HTTP router builders and the server lifecycle). An app that
/// was built and bootstrapped directly (a unit test, an embedder that never
/// built a router) has no handle yet, so events carry `None` — exactly like
/// PocketBase before `App.Bootstrap` finishes wiring.
#[derive(Clone)]
pub struct AppHandle(Weak<App>);

impl AppHandle {
    /// Returns the live app, or `None` when it was already dropped.
    #[must_use]
    pub fn upgrade(&self) -> Option<Arc<App>> {
        self.0.upgrade()
    }

    /// Returns whether the app is still alive.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

impl std::fmt::Debug for AppHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Printing the `Weak<App>` would require `App: Debug` (and would leak a
        // large, lock-holding value into every log line); the liveness flag is
        // the only useful, cheap property.
        formatter
            .debug_struct("AppHandle")
            .field("alive", &self.is_alive())
            .finish()
    }
}

/// The Ferrobase application.
pub struct App {
    config: Config,
    db: Option<Database>,
    /// Pooled auxiliary database (`auxiliary.db`, 20 readers like PocketBase).
    aux_db: Option<Database>,
    plugins: Vec<Arc<dyn Plugin>>,
    /// Shared hook registry (PocketBase's `*hook.Hook` pointers): cloning an
    /// app view keeps the same registry instead of copying every slot.
    hooks: Arc<AppHooks>,
    settings: Arc<ArcSwap<Settings>>,
    collections: Arc<CollectionsCache>,
    cron: Scheduler,
    backups: BackupManager,
    restart_handler: RwLock<Option<RestartHandler>>,
    realtime_broker: Arc<Broker>,
    /// Shared in-memory key store (PocketBase's `*store.Store` pointer). A
    /// scoped app view must see the same entries as the pooled app.
    store: Arc<ExpiringStore>,
    mailer_override: Arc<RwLock<Option<Arc<dyn Mailer>>>>,
    storage_cache: Arc<RwLock<Option<CachedStorage>>>,
    /// Marker-name suffix that distinguishes this app instance from other
    /// processes sharing the same data directory (`core/notify_watcher.go`).
    notify_instance_id: String,
    /// Cross-process `.notify/` watcher, started by `serve`.
    notify_watcher: RwLock<Option<NotifyWatcher>>,
    /// Sender half of the automatic-backup hook bridge.
    ///
    /// [`App::bootstrap`] creates the channel and hands a clone of this sender
    /// to every [`CronRuntime`] so a stored `@auto_pb_backup_*` archive can be
    /// reported without `ferrobase-core` depending on its own hook type from
    /// the jobs layer.
    backup_hook_tx: RwLock<Option<UnboundedSender<String>>>,
    /// Receiver half, drained by [`App::start_backup_hook_bridge`].
    backup_hook_rx: RwLock<Option<UnboundedReceiver<String>>>,
    /// The bridge task, aborted on terminate/clear so it cannot outlive a
    /// bootstrap state.
    backup_hook_task: RwLock<Option<JoinHandle<()>>>,
    /// Whether [`App::bootstrap`] completed and the resources are live.
    ///
    /// Mirrors PocketBase's `IsBootstrapped()`: `clear_bootstrap` is a no-op
    /// when this is `false`, so the hook only fires for an actual bootstrap
    /// state (including the initial bootstrap's implicit clear, which does
    /// nothing).
    bootstrapped: AtomicBool,
    /// Whether [`App::terminate`] already ran, making the terminate sequence
    /// exactly-once even when several `Arc<App>` holders release the app in
    /// arbitrary order.
    terminated: AtomicBool,
    started_at: DateTime<Utc>,
    /// The transaction this app view is bound to, if any (PocketBase's
    /// `BaseApp.txInfo`; `None` on the pooled app). Every database operation of
    /// a bound view runs on the scope's connection, and
    /// [`App::is_transactional`] reports `true`, mirroring PocketBase's
    /// `IsTransactional()`.
    tx: Option<Arc<AppTransaction>>,
    /// Weak self reference installed by the composition root that owns the
    /// `Arc<App>` (see [`App::install_self_handle`]).
    ///
    /// A `RwLock` keeps [`App::new`] cheap, makes installation idempotent (the
    /// first router build wins, later ones are ignored) and lets
    /// [`App::clear_self_handle`] drop the weak reference again — a live
    /// `Weak<App>` inside `App` otherwise blocks `Arc::get_mut` for composition
    /// roots that unwrap the app during teardown. [`App::handle`] takes a read
    /// lock.
    self_handle: std::sync::RwLock<Option<Weak<App>>>,
}

impl std::fmt::Debug for App {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `App` holds locks, pools and hook registries; printing them would
        // either leak large values into every log line or require `Debug` on
        // every field type. The transaction binding is the one property a
        // caller debugging a scoped view needs.
        formatter
            .debug_struct("App")
            .field("transactional", &self.is_transactional())
            .finish_non_exhaustive()
    }
}

/// How the outermost transaction a deferred completion belongs to ended.
///
/// PocketBase hands its `TxAppInfo.OnComplete` callbacks the transaction error
/// (`nil` on commit, the rollback cause otherwise) and its after-success hooks
/// branch on it (`core/db.go:337-372`). Ferrobase's `transaction_scoped` is
/// generic over the caller's error type, so the outcome is the only part this
/// crate can report without flattening that type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionOutcome {
    /// The outermost transaction committed.
    Committed,
    /// The outermost transaction rolled back (or failed to commit).
    RolledBack,
}

/// The future a deferred transaction completion returns.
pub type TransactionCompletionFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// A callback run once the transaction bound to an app view has finished.
///
/// This is PocketBase's `TxAppInfo.OnComplete` (`core/db_tx.go:74-96`): the
/// record/collection pipelines register their after-success slots here so they
/// run only after the **outermost** transaction commits, and the same callback
/// fires the after-error slots instead when that transaction rolls back.
pub type TransactionCompletion =
    Box<dyn FnOnce(TransactionOutcome) -> TransactionCompletionFuture + Send + 'static>;

/// The live transaction a scoped [`App`] view is bound to.
///
/// Mirrors PocketBase's `TxAppInfo` (`core/db_tx.go:71-96`) to the extent this
/// crate needs it: the database layer's [`ferrobase_db::TransactionScope`] owns
/// the connection, commit/rollback and task-local routing, while this wrapper
/// records whether the scope is still open and the completions registered
/// against it.
///
/// `scope` is `None` when the view was made inside a transaction the app does
/// not own (the batch endpoint opens a task-local scope and hands every item the
/// pooled app). The database operations of such a view still join that
/// transaction through the task-local routing; only the commit/rollback owner
/// stays outside this type, which is why only an owned scope collects
/// completions (an ambient view has no owner to run them).
struct AppTransaction {
    scope: Option<Arc<ferrobase_db::TransactionScope>>,
    live: AtomicBool,
    /// Callbacks registered by a nested save, in registration order. Run by the
    /// owner of the transaction once it has committed or rolled back.
    completions: Mutex<Vec<TransactionCompletion>>,
}

impl AppTransaction {
    fn owned(scope: Arc<ferrobase_db::TransactionScope>) -> Self {
        Self {
            scope: Some(scope),
            live: AtomicBool::new(true),
            completions: Mutex::new(Vec::new()),
        }
    }

    fn ambient() -> Self {
        Self {
            scope: None,
            live: AtomicBool::new(true),
            completions: Mutex::new(Vec::new()),
        }
    }

    fn is_live(&self) -> bool {
        self.live.load(Ordering::SeqCst)
    }

    fn finish(&self) {
        self.live.store(false, Ordering::SeqCst);
    }

    /// Registers `completion` against this transaction.
    fn push_completion(&self, completion: TransactionCompletion) {
        self.completions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(completion);
    }

    /// Runs every registered completion with `outcome`, in registration order.
    ///
    /// PocketBase's `runAfterFuncs` (`core/db_tx.go:104-126`) joins the callback
    /// errors; the record/collection slots already log their own handler errors
    /// and never replace the write's result, so this returns `()`.
    async fn run_completions(&self, outcome: TransactionOutcome) {
        let completions = std::mem::take(
            &mut *self
                .completions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for completion in completions {
            completion(outcome).await;
        }
    }
}

impl Clone for App {
    /// Returns an owned app **view** that shares every resource with `self`.
    ///
    /// The chain terminal defaults must be `'static`, so they capture a clone
    /// instead of borrowing `&self`. The clone keeps the transaction binding and
    /// the self handle (a nested hook event fired through it resolves the same
    /// app) and, like [`App::clone_view`], never owns process teardown.
    fn clone(&self) -> Self {
        let view = self.clone_view(self.tx.clone());
        if let (Ok(source), Ok(mut target)) = (self.self_handle.read(), view.self_handle.write()) {
            target.clone_from(&source);
        }
        view
    }
}

impl App {
    /// Creates an unbootstrapped app.
    #[must_use]
    pub fn new(config: Config) -> Self {
        // The manager is shared by every backup endpoint and the automatic
        // backup cron so PocketBase's single `@activeBackup` guard is
        // process-wide. Per-request clones only change the app name used by
        // generated archive names.
        let backups = BackupManager::new(config.data_dir.clone());

        Self {
            config,
            db: None,
            aux_db: None,
            plugins: Vec::new(),
            hooks: Arc::new(AppHooks::default()),
            settings: Arc::new(ArcSwap::from_pointee(Settings::default())),
            collections: Arc::new(CollectionsCache::new()),
            cron: Scheduler::new(),
            backups,
            restart_handler: RwLock::new(None),
            realtime_broker: Arc::new(Broker::new()),
            store: Arc::new(ExpiringStore::new()),
            mailer_override: Arc::new(RwLock::new(None)),
            storage_cache: Arc::new(RwLock::new(None)),
            notify_instance_id: crate::notify_watcher::new_instance_id(),
            notify_watcher: RwLock::new(None),
            backup_hook_tx: RwLock::new(None),
            backup_hook_rx: RwLock::new(None),
            backup_hook_task: RwLock::new(None),
            bootstrapped: AtomicBool::new(false),
            terminated: AtomicBool::new(false),
            started_at: Utc::now(),
            tx: None,
            self_handle: std::sync::RwLock::new(None),
        }
    }

    /// Installs the weak self reference that [`App::handle`] hands to events.
    ///
    /// Called by the composition roots that wrap the app in an
    /// [`Arc`] — [`crate::App`]'s HTTP router builders (`router`,
    /// `router_with_request_log`, `ServerBuilder`/`router_with_custom`) — before
    /// any request can run, so every hook event fired from a served app carries
    /// `Some(AppHandle)`. PocketBase does the equivalent through `e.App` being
    /// the app itself.
    ///
    /// Idempotent: the first installation wins and later calls are ignored (a
    /// second router built for the same app still sees the original handle).
    /// Calling it from several threads is safe: the write lock serializes the
    /// race and the first value wins.
    pub fn install_self_handle(&self, handle: &Arc<App>) {
        if let Ok(mut slot) = self.self_handle.write()
            && slot.is_none()
        {
            *slot = Some(Arc::downgrade(handle));
        }
    }

    /// Drops the self handle so the app can be mutably unwrapped again.
    ///
    /// Holding a `Weak<App>` inside `App` itself makes `Arc::get_mut` (and thus
    /// `TestApp::shutdown`) fail even at strong count 1, because a live weak
    /// reference counts as an outstanding borrow. Composition roots that need
    /// exclusive mutable access call this first; production never needs it.
    pub fn clear_self_handle(&self) {
        if let Ok(mut slot) = self.self_handle.write() {
            *slot = None;
        }
    }

    /// Returns the hook-facing handle, or `None` while it was not installed.
    ///
    /// `None` is the documented pre-router state (a directly bootstrapped app in
    /// a unit test or an embedder without a router); it never panics and never
    /// forces installation.
    #[must_use]
    pub fn handle(&self) -> Option<AppHandle> {
        self.self_handle
            .read()
            .ok()
            .and_then(|slot| slot.clone())
            .map(AppHandle)
    }

    /// Reports whether this app view is bound to a live transaction.
    ///
    /// PocketBase's `App.IsTransactional()` (`core/base.go:406-408`). The
    /// pooled app always reports `false`; a view made by [`App::scoped`] or
    /// handed to [`App::transaction_scoped`]'s closure reports `true` until the
    /// transaction finishes.
    #[must_use]
    pub fn is_transactional(&self) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.is_live())
    }

    /// Returns the transaction scope this view is bound to, when the app owns it.
    ///
    /// `None` on the pooled app and on views made inside a transaction the app
    /// does not own (the batch endpoint's task-local scope).
    #[must_use]
    pub fn tx_scope(&self) -> Option<Arc<ferrobase_db::TransactionScope>> {
        self.tx
            .as_ref()
            .and_then(|tx| tx.scope.as_ref().map(Arc::clone))
    }

    /// Registers `completion` to run when this view's transaction finishes.
    ///
    /// This is PocketBase's `txInfo.OnComplete` (`core/db_tx.go:74-96`): a save
    /// that runs inside a surrounding transaction must not fire its
    /// after-success slot yet — the slot waits for the **outermost** commit, and
    /// the same callback fires the after-error slot when that transaction rolls
    /// back (`core/db.go:337-372`).
    ///
    /// Returns `true` when the callback was deferred. `false` means the view is
    /// not bound to an app-owned live transaction (the pooled app, a finished
    /// scope, or the batch endpoint's ambient scope whose owner does not run
    /// them), so the caller runs the work inline exactly like before.
    #[must_use]
    pub fn defer_transaction_completion(&self, completion: TransactionCompletion) -> bool {
        // An ambient scope (`scope == None`) has an owner outside this crate —
        // there is nothing here that could run the callback, so it must not be
        // swallowed.
        match self
            .tx
            .as_ref()
            .filter(|tx| tx.is_live() && tx.scope.is_some())
        {
            Some(tx) => {
                tx.push_completion(completion);
                true
            }
            None => false,
        }
    }

    /// Returns a shallow-cloned app view bound to `scope`.
    ///
    /// This is PocketBase's `createTxApp` (`core/db_tx.go:51-69`): the clone
    /// shares the hook registry, the settings/collections snapshots, the
    /// realtime broker, the key store, the storage/mailer and the database
    /// pools with the original app; only the database binding differs. Every
    /// database operation awaited through the view while
    /// [`ferrobase_db::TransactionScope::run`] is active runs on the scope's
    /// connection (the database layer's task-local transaction routing), so a
    /// hook's `app.db()` write joins the save instead of opening an independent
    /// unit of work.
    ///
    /// [`App::handle`] on the returned view answers with a handle to the view
    /// itself, so the events a hook fires through it carry the scoped app
    /// (PocketBase's `e.App = txApp` in `core/collection_model.go:716`).
    ///
    /// The caller owns the transaction: run the work inside
    /// [`ferrobase_db::TransactionScope::run`] and commit/rollback the scope.
    /// [`App::transaction_scoped`] does that in one step and is the entry point
    /// the record pipelines use.
    pub fn scoped(&self, scope: Arc<ferrobase_db::TransactionScope>) -> Arc<App> {
        self.scoped_with(Arc::new(AppTransaction::owned(scope)))
    }

    /// Builds the view around an already-constructed transaction binding.
    fn scoped_with(&self, tx: Arc<AppTransaction>) -> Arc<App> {
        let scoped = Arc::new(self.clone_view(Some(tx)));
        // The view is a fresh allocation, so its self handle must point at the
        // view: a hook that upgrades `event.app()` must reach the transaction-
        // bound app, not the pooled one (PocketBase's `e.App` is the txApp).
        scoped.install_self_handle(&scoped);
        scoped
    }

    /// Shallow-clones the app state, sharing every resource the original owns.
    ///
    /// Process-level resources stay with the original: the `.notify/` watcher
    /// and the automatic-backup bridge task are not cloned (a short-lived
    /// transaction view must not own or abort them). The backup sender is
    /// shared so a write performed through the view can still report its
    /// automatic-backup outcome to the bridge.
    fn clone_view(&self, tx: Option<Arc<AppTransaction>>) -> App {
        App {
            config: self.config.clone(),
            db: self.db.clone(),
            aux_db: self.aux_db.clone(),
            plugins: self.plugins.clone(),
            hooks: Arc::clone(&self.hooks),
            settings: Arc::clone(&self.settings),
            collections: Arc::clone(&self.collections),
            cron: self.cron.clone(),
            backups: self.backups.clone(),
            restart_handler: RwLock::new(
                self.restart_handler
                    .read()
                    .ok()
                    .and_then(|slot| slot.clone()),
            ),
            realtime_broker: Arc::clone(&self.realtime_broker),
            store: Arc::clone(&self.store),
            mailer_override: Arc::clone(&self.mailer_override),
            storage_cache: Arc::clone(&self.storage_cache),
            notify_instance_id: self.notify_instance_id.clone(),
            notify_watcher: RwLock::new(None),
            backup_hook_tx: RwLock::new(
                self.backup_hook_tx
                    .read()
                    .ok()
                    .and_then(|slot| slot.clone()),
            ),
            backup_hook_rx: RwLock::new(None),
            backup_hook_task: RwLock::new(None),
            bootstrapped: AtomicBool::new(self.bootstrapped.load(Ordering::SeqCst)),
            // The view never owns teardown: terminating it must not close the
            // shared database or abort the bridge task.
            terminated: AtomicBool::new(true),
            started_at: self.started_at,
            tx,
            self_handle: std::sync::RwLock::new(None),
        }
    }

    /// Runs `f` with an app view bound to one database transaction.
    ///
    /// This is PocketBase's `RunInTransaction` + `e.App = txApp` pattern
    /// (`core/db_tx.go:14-49`, `core/collection_model.go:716`): the
    /// transaction is opened first, `f` receives the transaction-bound view,
    /// and the unit of work commits when `f` succeeds or rolls back when it
    /// returns `Err`.
    ///
    /// - **`f` sees the uncommitted writes.** Every database operation awaited
    ///   through the view (a hook's `app.db().with_write(...)`, a nested
    ///   `app.transaction(...)` savepoint, a record save) runs on the scope's
    ///   connection, so it commits and rolls back with the enclosing unit.
    /// - **Nested calls reuse the surrounding transaction.** Called on a view
    ///   that is already [`App::is_transactional`], `f` runs inside that
    ///   transaction with a view bound to it, without opening a second one
    ///   (PocketBase's `case *dbx.Tx: return fn(app)`, `core/db_tx.go:27-30`).
    ///   The same holds inside a task-local scope the app does not own (the
    ///   batch endpoint): the closure joins it and the owner still decides
    ///   commit/rollback.
    /// - **Transient lock contention is retried.** Opening the transaction uses
    ///   PocketBase's `execLockRetry` schedule
    ///   ([`ferrobase_db::LOCK_RETRY_MAX_ATTEMPTS`]); `f` itself is never
    ///   re-run, so hook side effects happen exactly once.
    ///
    /// `map_db_error` converts the driver error of a failed `BEGIN`/`COMMIT`
    /// into the caller's error type. It is needed because a transaction that
    /// cannot start must answer with the operation's own envelope (the record
    /// handlers map it to their `400 Failed to ... record.` response, keeping
    /// the driver text as `raw_data`) instead of flattening every caller into
    /// one error type.
    ///
    /// The transaction ends before the return value is observed: a success
    /// path has committed, an error path has rolled back.
    ///
    /// The record write pipelines (create/update/delete) and the collection
    /// write pipeline ([`App::save_collection_with_validation`] /
    /// [`App::delete_collection`]) use it around their execute slots and SQL,
    /// so their after-error hooks fire inside the transaction with the scoped
    /// app (`core/db.go:337-372`).
    pub async fn transaction_scoped<T, E, F, Fut, M>(
        &self,
        f: F,
        map_db_error: M,
    ) -> std::result::Result<T, E>
    where
        F: FnOnce(Arc<App>) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, E>>,
        M: Fn(ferrobase_db::Error) -> E,
    {
        self.transaction_scoped_with_begin_retries(
            f,
            map_db_error,
            ferrobase_db::LOCK_RETRY_MAX_ATTEMPTS,
        )
        .await
    }

    /// [`App::transaction_scoped`] with an explicit `BEGIN` retry budget.
    ///
    /// The default is PocketBase's `execLockRetry` schedule
    /// ([`ferrobase_db::LOCK_RETRY_MAX_ATTEMPTS`]). A caller that already owns
    /// an outer retry loop around the whole unit of work (the record delete
    /// handler retries its cascade scope on lock contention) passes `0` so a
    /// busy `BEGIN` reaches that loop immediately instead of being retried by
    /// both layers.
    pub async fn transaction_scoped_with_begin_retries<T, E, F, Fut, M>(
        &self,
        f: F,
        map_db_error: M,
        begin_retries: u32,
    ) -> std::result::Result<T, E>
    where
        F: FnOnce(Arc<App>) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, E>>,
        M: Fn(ferrobase_db::Error) -> E,
    {
        // Already inside a transaction: reuse it with a view bound to the same
        // state (PocketBase's `runInTransaction` `*dbx.Tx` branch).
        if let Some(tx) = self.tx.as_ref().filter(|tx| tx.is_live()) {
            return f(self.scoped_with(Arc::clone(tx))).await;
        }
        // A task-local scope opened by an outer owner (the batch endpoint).
        // Its connection is already routing this task's database calls; the
        // view only makes the binding visible as `is_transactional()`.
        if self.db().in_transaction_scope() {
            return f(self.scoped_with(Arc::new(AppTransaction::ambient()))).await;
        }

        let scope = {
            let mut attempt = 0;
            loop {
                match self.db().begin_transaction_scope().await {
                    Ok(scope) => break Arc::new(scope),
                    Err(error) => {
                        if error.is_lock_error() && attempt < begin_retries {
                            attempt += 1;
                            tokio::time::sleep(ferrobase_db::lock_retry_delay(attempt)).await;
                            continue;
                        }
                        return Err(map_db_error(error));
                    }
                }
            }
        };

        let tx = Arc::new(AppTransaction::owned(Arc::clone(&scope)));
        let scoped = self.scoped_with(Arc::clone(&tx));
        let result = scope.run(f(Arc::clone(&scoped))).await;
        match result {
            Ok(value) => match scope.commit() {
                Ok(()) => {
                    // The scope finished: a stale view must not claim to be
                    // transactional while the deferred after-success slots run
                    // (PocketBase's `runAfterFuncs` runs after `Transactional`
                    // returns, with the txInfo still attached).
                    tx.finish();
                    tx.run_completions(TransactionOutcome::Committed).await;
                    Ok(value)
                }
                Err(error) => {
                    tx.finish();
                    tx.run_completions(TransactionOutcome::RolledBack).await;
                    Err(map_db_error(error))
                }
            },
            Err(error) => {
                let _ = scope.rollback();
                tx.finish();
                tx.run_completions(TransactionOutcome::RolledBack).await;
                Err(error)
            }
        }
    }

    /// Registers a compile-time plugin.
    pub fn use_plugin<P: Plugin + 'static>(&mut self, plugin: P) -> &mut Self {
        tracing::debug!(plugin = plugin.name(), "registering plugin");
        self.plugins.push(Arc::new(plugin));
        self
    }

    /// Starts watching `<dataDir>/.notify/` for changes from another process.
    ///
    /// `serve` calls this after bootstrap and after wrapping the app in an
    /// [`Arc`], once the settings/collections caches exist. Reloads go through
    /// [`App::reload_settings`] and [`App::reload_collections`], so a
    /// cross-process change follows exactly the same path as an in-process one.
    /// Calling it twice is a no-op.
    pub fn start_notify_watcher(self: &Arc<Self>) -> Result<()> {
        let mut watcher = self
            .notify_watcher
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if watcher.is_some() {
            return Ok(());
        }

        let dir = self.notify_dir();
        std::fs::create_dir_all(&dir)?;
        *watcher = Some(NotifyWatcher::start(
            self,
            dir,
            self.notify_instance_id.clone(),
        )?);
        Ok(())
    }

    /// Stops the `.notify/` watcher and waits for the reload task to exit.
    ///
    /// Used by `serve` before releasing the app, so a reload cannot race the
    /// database shutdown.
    pub async fn stop_notify_watcher(&self) {
        let watcher = self
            .notify_watcher
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(watcher) = watcher {
            watcher.stop().await;
        }
    }

    /// Synchronous watcher stop for [`App::shutdown`].
    ///
    /// The task holds only a [`std::sync::Weak`] app reference, so aborting it
    /// here cannot keep the database or the app alive.
    fn stop_notify_watcher_now(&self) {
        let watcher = self
            .notify_watcher
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        drop(watcher);
    }

    /// Starts delivering automatic-backup archive keys to `on_backup_create`.
    ///
    /// The `__pbAutoBackup__` cron body lives in [`CronRuntime`], which cannot
    /// trigger [`AppHooks`] directly without a dependency cycle. [`App::bootstrap`]
    /// therefore owns a tokio channel and gives the runtime only its sender;
    /// this method drains the receiver and calls
    /// [`App::trigger_backup_create`] for every stored key, so an automatic
    /// backup fires the same hook as `POST /api/backups` (exactly once: the
    /// manual endpoint triggers the hook itself and never goes through this
    /// channel).
    ///
    /// `serve` calls this once the app is wrapped in an [`Arc`] and before the
    /// server owns it; embedders and tests may call it directly. It is
    /// idempotent: the first call takes the bootstrap-created receiver, later
    /// calls are no-ops. The spawned task holds only a
    /// [`std::sync::Weak`] app reference, so it can never keep the app (or its
    /// databases) alive; it also exits as soon as the app is dropped and the
    /// cron runtime's sender goes away. [`App::terminate`] and
    /// [`App::clear_bootstrap`] abort it explicitly so no hook runs against a
    /// shutting-down app.
    pub fn start_backup_hook_bridge(self: &Arc<Self>) {
        let receiver = self
            .backup_hook_rx
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(mut receiver) = receiver else {
            tracing::debug!("backup hook bridge already started or app not bootstrapped");
            return;
        };

        let app = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            while let Some(name) = receiver.recv().await {
                let Some(app) = app.upgrade() else {
                    // The app is gone: nothing can observe the remaining keys.
                    break;
                };
                app.trigger_backup_create(&name).await;
            }
        });

        let mut slot = self
            .backup_hook_task
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = slot.replace(task) {
            previous.abort();
        }
    }

    /// Aborts the automatic-backup hook bridge and drops its queue.
    ///
    /// Called from [`App::trigger_bootstrap_clear`], so a re-bootstrap installs
    /// a fresh channel and a terminated app cannot run a queued hook.
    fn stop_backup_hook_bridge(&self) {
        if let Some(task) = self
            .backup_hook_task
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            task.abort();
        }
        // When the bridge was never started the receiver still lives here; drop
        // it so the runtime's `send` becomes a harmless no-op.
        let _ = self
            .backup_hook_rx
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        // The next bootstrap creates a new channel/sender pair.
        let _ = self
            .backup_hook_tx
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }

    /// Clones the sender half of the automatic-backup hook bridge.
    fn backup_hook_sender(&self) -> Option<UnboundedSender<String>> {
        self.backup_hook_tx
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The `.notify/` directory used for cross-process marker files.
    #[must_use]
    pub fn notify_dir(&self) -> std::path::PathBuf {
        self.config
            .data_dir
            .join(ferrobase_jobs::backup::NOTIFY_DIR_NAME)
    }

    /// Writes and removes a marker so other processes reload the given cache.
    ///
    /// Mirrors PocketBase's `OnModelAfter*Success` notify hooks: the marker is
    /// best-effort (a failure only logs a warning and never fails the save) and
    /// is removed again immediately, matching Go's write-then-remove protocol.
    async fn notify_other_processes(&self, prefix: &str) {
        let path = self
            .notify_dir()
            .join(format!("{prefix}{}", self.notify_instance_id));

        if let Err(error) = tokio::fs::write(&path, []).await {
            tracing::warn!(path = %path.display(), %error, "Failed to write watcher file");
            return;
        }
        if let Err(error) = tokio::fs::remove_file(&path).await {
            tracing::warn!(path = %path.display(), %error, "Failed to remove watcher file");
        }
    }

    /// Publishes a collections-changed marker for bulk writes.
    ///
    /// Single collection saves/deletes notify automatically. The transactional
    /// collections import publishes its cache once at commit time, so it calls
    /// this instead of emitting a marker per uncommitted save.
    pub async fn notify_collections_changed(&self) {
        self.notify_other_processes(COLLECTIONS_MARKER_PREFIX).await;
    }

    /// Removes this instance's marker files during shutdown.
    fn remove_notify_markers(&self) {
        let dir = self.notify_dir();
        for prefix in [SETTINGS_MARKER_PREFIX, COLLECTIONS_MARKER_PREFIX] {
            let path = dir.join(format!("{prefix}{}", self.notify_instance_id));
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(path = %path.display(), %error, "Failed to remove watcher file");
            }
        }
    }

    /// Bootstraps the app (idempotent).
    ///
    /// Following PocketBase's `App.Bootstrap`, the previous bootstrap state is
    /// released with [`App::clear_bootstrap`] first (a no-op before the first
    /// bootstrap), which fires `on_bootstrap_clear` on re-bootstrap but never
    /// `on_terminate`.
    pub async fn bootstrap(&mut self) -> Result<()> {
        self.clear_bootstrap().await;
        // `clear_bootstrap` is `&self`, so the closed handles are still stored;
        // drop them before opening the new ones.
        self.db = None;
        self.aux_db = None;
        self.terminated.store(false, Ordering::SeqCst);

        tokio::fs::create_dir_all(&self.config.data_dir).await?;

        // PocketBase's `.notify` watcher creates `<dataDir>/.notify` on every
        // bootstrap (`core/notify_watcher.go`, priority -998). The directory is
        // observable (and excluded from backups), so a fresh data dir must
        // contain it even before `serve` starts the actual watcher.
        let notify_dir = self
            .config
            .data_dir
            .join(ferrobase_jobs::backup::NOTIFY_DIR_NAME);
        match tokio::fs::create_dir_all(&notify_dir).await {
            Ok(()) => {}
            Err(error) => {
                // Go only logs a warning when the watcher directory cannot be
                // created; bootstrap continues.
                tracing::warn!(path = %notify_dir.display(), %error, "failed to create notify dir");
            }
        }

        let db_path = self.config.data_dir.join("data.db");
        // `--queryTimeout` is only the per-SELECT deadline PocketBase enforces
        // through `Database::with_conn`; the SQLite lock wait is PocketBase's
        // fixed 10 s (T10 profile), not the query timeout.
        let db = Database::open_with_options(
            db_path,
            DatabaseOptions::default()
                .with_busy_timeout(self.config.db_busy_timeout)
                .with_query_timeout(self.config.query_timeout),
        )
        .await?;
        db.ping().await?;
        self.db = Some(db);

        // PocketBase opens both data.db and auxiliary.db through the same
        // builder; the auxiliary pool is capped at 20 readers (T10).
        let aux_db = Database::open_with_options(
            self.config.data_dir.join("auxiliary.db"),
            DatabaseOptions::auxiliary().with_busy_timeout(self.config.db_busy_timeout),
        )
        .await?;
        aux_db.ping().await?;
        self.aux_db = Some(aux_db);

        // PocketBase's jsvm plugin refreshes `<dataDir>/types.d.ts` on every
        // bootstrap. The declaration file is part of `pb_data`, so backups must
        // contain it too; a failure is only a warning upstream.
        match crate::types_decl::refresh(&self.config.data_dir) {
            Ok(true) => tracing::debug!("refreshed app types file"),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, "unable to refresh app types file");
            }
        }

        crate::system::bootstrap(self.db()).await?;
        let collections = crate::system::load(self.db()).await?;
        self.collections.store(collections);

        let previous_settings = self.settings();
        let settings =
            Settings::load_or_create(self.db(), &self.config.settings_encryption()).await?;
        // PocketBase's bootstrap calls `ReloadSettings`, whose
        // `OnSettingsReload` hook purges logs that no longer match
        // `logs.maxDays` / `logs.minLevel`.
        self.apply_log_retention(&settings).await;
        let settings = Arc::new(settings);
        self.settings.store(Arc::clone(&settings));
        self.invalidate_storage();

        // PocketBase removes `.pb_temp_to_delete` on every bootstrap
        // (`core/base.go`): it may hold the previous data directory left
        // behind by a restore, which is safe to delete only once the restored
        // database is open again.
        let temp_dir = self
            .config
            .data_dir
            .join(ferrobase_jobs::backup::TEMP_DIR_NAME);
        match tokio::fs::remove_dir_all(&temp_dir).await {
            Ok(()) => {
                tracing::debug!(path = %temp_dir.display(), "removed backup restore scratch directory")
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(path = %temp_dir.display(), error = %err, "failed to remove backup restore scratch directory")
            }
        }

        // The automatic backup job runs inside the scheduler and therefore
        // cannot reach `AppHooks` without a `ferrobase-jobs` -> `core` cycle.
        // Bootstrap owns the channel; each `CronRuntime` (the one built here
        // and the one `save_settings` rebuilds) only gets the sender, and
        // `start_backup_hook_bridge` later drains it into `on_backup_create`.
        self.stop_backup_hook_bridge();
        let (backup_hook_tx, backup_hook_rx) = tokio::sync::mpsc::unbounded_channel();
        *self
            .backup_hook_tx
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(backup_hook_tx);
        *self
            .backup_hook_rx
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(backup_hook_rx);

        // Register PocketBase's internal jobs (DB optimize, MFA/OTP/logs
        // cleanup) and the conditional automatic backup job
        // (`settings.backups.cron`, absent by default). Registration never
        // starts the ticker: `serve` calls `start_cron` explicitly, keeping
        // unit-test bootstraps deterministic.
        let runtime = self
            .cron_runtime()
            .expect("bootstrap opened both database handles");
        cron::register_default_jobs(&self.cron, Arc::clone(&runtime))?;
        cron::register_autobackup_job(&self.cron, runtime);

        let plugins = self.plugins.clone();
        for plugin in &plugins {
            plugin.register(self)?;
        }

        // PocketBase fires `OnSettingsReload` from `ReloadSettings`, so the
        // initial bootstrap triggers it too. It runs after the new snapshot is
        // published, after log retention and after plugin registration (a
        // PocketBase plugin is registered before `Bootstrap`), so a plugin can
        // bind the hook and still observe the initial event. `new` is the
        // currently published snapshot in case a plugin saved settings in
        // `register`.
        let mut settings_event = SettingsEvent::new(
            previous_settings,
            self.settings(),
            SettingsReloadSource::Bootstrap,
        );
        settings_event.app = self.handle();
        self.hooks
            .on_settings_reload
            .trigger(&mut settings_event)
            .await?;

        // PocketBase's `NewFilesystem` fires `OnFilesystemCreate` when the
        // record filesystem is created. Bootstrap is this app's filesystem
        // construction point for the freshly published settings snapshot, so a
        // plugin that bound the hook in `register` can mount its own backend
        // before the first request needs the storage.
        self.initialize_storage_filesystem().await?;

        let mut event = BootstrapEvent {
            app: self.handle(),
            at: Utc::now(),
        };
        self.hooks.on_bootstrap.trigger(&mut event)?;

        let sqlite_version = self.db().sqlite_version().await?;
        tracing::info!(
            version = crate::VERSION,
            compat = crate::COMPAT_POCKETBASE_VERSION,
            data_dir = %self.config.data_dir.display(),
            sqlite = %sqlite_version,
            "Ferrobase bootstrapped"
        );
        self.bootstrapped.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Runs PocketBase's terminate sequence exactly once.
    ///
    /// Works through `&self` so callers do not need to own the app: holding
    /// another `Arc<App>` (the request-log writer, a watcher task, the router)
    /// no longer suppresses the hook. The sequence mirrors `core/base.go`'s
    /// `App.Terminate` → `ClearBootstrap` order:
    ///
    /// 1. stop/join the `.notify` watcher,
    /// 2. stop the cron ticker,
    /// 3. fire every [`AppHooks::on_terminate`] handler,
    /// 4. remove this instance's notify markers,
    /// 5. [`App::clear_bootstrap`], which fires `on_bootstrap_clear`, stops the
    ///    cron again and quiesces the SQLite handles.
    ///
    /// Idempotent: later calls (and [`App::shutdown`]) are no-ops.
    pub async fn terminate(&self) {
        if self.terminated.swap(true, Ordering::SeqCst) {
            return;
        }

        // Stop the watcher first: its reload task uses the database, so it must
        // not race `clear_bootstrap`'s close step.
        self.stop_notify_watcher().await;
        self.cron.stop();
        let mut event = TerminateEvent {
            app: self.handle(),
            at: Utc::now(),
        };
        if let Err(err) = self.hooks.on_terminate.trigger(&mut event) {
            tracing::warn!(error = %err, "terminate hook failed");
        }
        self.remove_notify_markers();
        self.clear_bootstrap().await;
    }

    /// Releases one bootstrap state and fires `on_bootstrap_clear`.
    ///
    /// No-op when the app is not bootstrapped (PocketBase's `ClearBootstrap`
    /// checks `IsBootstrapped`), so the initial [`App::bootstrap`] does not
    /// fire the hook, while a re-bootstrap does. The request-log flush stays
    /// outside core (it depends on the API crate); the server calls
    /// [`crate::App::terminate`] only after flushing it.
    ///
    /// [`Database::close`] takes `&self`, so the stored handles are
    /// **quiesced** rather than dropped: `try_db()` still returns the closed
    /// handle until the next bootstrap replaces it or the process exits.
    pub async fn clear_bootstrap(&self) {
        if !self.trigger_bootstrap_clear() {
            return;
        }

        // A direct caller may still have the cross-process watcher running;
        // join its reload task before the database is quiesced. `terminate`
        // already stopped it, in which case this is a no-op.
        self.stop_notify_watcher().await;
        if let Some(db) = self.db.as_ref() {
            db.close().await;
        }
        if let Some(aux_db) = self.aux_db.as_ref() {
            aux_db.close().await;
        }
    }

    /// Shared synchronous part of [`App::clear_bootstrap`].
    ///
    /// Returns `false` when there was nothing to clear (or it was already
    /// cleared), which makes the hook exactly-once per bootstrap state.
    ///
    /// The hook runs before the cron stop, mirroring PocketBase where the core
    /// `__pbCronStop__` handler is just another (priority 999) clear handler.
    /// Cleanup continues even if a handler returns an error, unlike Go's chain,
    /// so a bad hook cannot leak SQLite handles.
    fn trigger_bootstrap_clear(&self) -> bool {
        if !self.bootstrapped.swap(false, Ordering::SeqCst) {
            return false;
        }

        let mut event = BootstrapEvent {
            app: self.handle(),
            at: Utc::now(),
        };
        if let Err(err) = self.hooks.on_bootstrap_clear.trigger(&mut event) {
            tracing::warn!(error = %err, "bootstrap clear hook failed");
        }
        self.cron.stop();
        // No queued archive may trigger a hook against a cleared app.
        self.stop_backup_hook_bridge();
        self.remove_notify_markers();
        true
    }

    /// Releases resources and fires the terminate hook.
    ///
    /// Synchronous compatibility wrapper for non-runtime callers (the
    /// `superuser` commands and tests). The server's serve path uses
    /// [`App::terminate`], which also awaits [`Database::close`]. Both share
    /// the exactly-once guard, so calling them in any order fires
    /// `on_terminate` at most once.
    pub fn shutdown(&mut self) {
        if self.terminated.swap(true, Ordering::SeqCst) {
            return;
        }

        // PocketBase's notify watcher closes before the app releases the
        // database. The watcher task holds only a Weak app reference, so
        // aborting it here cannot keep the database or the app alive.
        self.stop_notify_watcher_now();
        self.cron.stop();
        let mut event = TerminateEvent {
            app: self.handle(),
            at: Utc::now(),
        };
        if let Err(err) = self.hooks.on_terminate.trigger(&mut event) {
            tracing::warn!(error = %err, "terminate hook failed");
        }
        self.remove_notify_markers();
        // `App.Terminate` calls `ClearBootstrap`; outside async context fire the
        // hook and drop the handles instead of awaiting `Database::close`.
        self.trigger_bootstrap_clear();
        self.aux_db = None;
        self.db = None;
    }

    /// Returns the configuration.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Returns the database handle, panicking if the app is not bootstrapped.
    ///
    /// On a transaction-bound view ([`App::scoped`], the closure argument of
    /// [`App::transaction_scoped`]) every operation awaited through the handle
    /// runs on the transaction's connection instead of a pooled one: the
    /// database layer routes the current task through the
    /// [`ferrobase_db::TransactionScope`] that
    /// [`ferrobase_db::TransactionScope::run`] installed, so a hook's
    /// `app.db().with_write(...)` (or a nested `app.transaction(...)`, which
    /// becomes a `SAVEPOINT`) joins the enclosing save. On the pooled app it is
    /// the ordinary pooled handle.
    #[must_use]
    pub fn db(&self) -> &Database {
        self.db
            .as_ref()
            .expect("app accessed before bootstrap completed")
    }

    /// Runs a single-column SQL query and returns the first row's value.
    ///
    /// PocketBase's `app.DB().NewQuery(sql).One(&value)` shape: the SQL stays
    /// visible at the call site, while the prepared-statement/row plumbing and
    /// the query deadline come from [`Database::with_conn`]. An empty result is
    /// `Ok(None)`; a statement, conversion or timeout failure is `Err`.
    ///
    /// # Errors
    ///
    /// Returns the database error when the statement fails, the column cannot
    /// be converted to `T`, or the query deadline expires. A missing row is
    /// not an error.
    pub async fn query_scalar<T, P>(&self, sql: &str, params: P) -> crate::Result<Option<T>>
    where
        T: rusqlite::types::FromSql,
        P: rusqlite::Params,
    {
        let value = self
            .db()
            .with_conn(|conn| {
                let mut statement = conn.prepare(sql)?;
                statement
                    .query_row(params, |row| row.get::<_, T>(0))
                    .optional()
            })
            .await?;
        Ok(value)
    }

    /// Executes one statement and returns the number of affected rows.
    ///
    /// The write-side twin of [`App::query_scalar`]; the transaction scope and
    /// the busy timeout behave exactly like a hand-written
    /// [`Database::with_conn`] call.
    ///
    /// # Errors
    ///
    /// Returns the database error when the statement fails or the busy timeout
    /// expires.
    pub async fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> crate::Result<usize> {
        let affected = self
            .db()
            .with_conn(|conn| conn.execute(sql, params))
            .await?;
        Ok(affected)
    }

    /// Runs a closure inside a SQLite transaction on the app's main database.
    ///
    /// This is the synchronous, closure-shaped transaction helper. For the
    /// PocketBase `e.App = txApp` pattern — where hooks fired inside the
    /// transaction must see an app bound to it — use
    /// [`App::transaction_scoped`], which additionally hands the closure a
    /// transaction-bound app view.
    ///
    /// The three properties below are the whole contract:
    ///
    /// - **It does not swap the app.** Only the closure gets the connection; a
    ///   running handler chain keeps using the app it was given. Use
    ///   [`App::transaction_scoped`] when the app identity itself must change
    ///   for hooks.
    /// - **A live transaction scope nests it as a `SAVEPOINT`.** When the
    ///   current task already runs inside a [`ferrobase_db::TransactionScope`]
    ///   created by [`ferrobase_db::Database::begin_transaction_scope`] (the
    ///   batch path, or the inside of [`App::transaction_scoped`]), the unit of
    ///   work becomes a `SAVEPOINT` on that scope's connection instead of a
    ///   second transaction; this is the same task-local routing
    ///   [`ferrobase_db::Database::transaction`] consults (see its
    ///   `transaction_with_behavior` documentation). The closure sees the
    ///   scope's uncommitted writes, shares its transaction, and an `Err` rolls
    ///   back only the savepoint while the outer scope can still commit.
    /// - **Otherwise it opens an independent transaction.** The method body's
    ///   writes are atomic with respect to each other, but they are *not* part
    ///   of whatever save/delete an outer handler is running: they commit (or
    ///   roll back) independently of it. `transaction_scoped`'s closure is the
    ///   way to write in the same transaction as the save itself.
    ///
    /// The closure is [`FnMut`] and may run more than once **for a top-level
    /// transaction**: a `SQLITE_BUSY`/`SQLITE_LOCKED` failure is retried with
    /// PocketBase's backoff schedule, and the failed attempt is rolled back
    /// first, so the closure must not have non-database side effects. The
    /// `SAVEPOINT` branch taken inside an existing [`ferrobase_db::TransactionScope`]
    /// is not retried (the outer scope owns the gate and the commit).
    ///
    /// # Example
    ///
    /// The argument is a `rusqlite::Connection`, not the Ferrobase record
    /// layer, so the hook executes the SQL itself (pseudo-code):
    ///
    /// ```text
    /// let Some(app) = event.app.clone().and_then(|handle| handle.upgrade()) else {
    ///     return;
    /// };
    /// app.transaction(|conn| {
    ///     // `conn` is a rusqlite::Connection.
    ///     conn.execute(
    ///         "INSERT INTO audit_log (collection, record) VALUES (?1, ?2)",
    ///         (&event.collection.name, &event.record.id),
    ///     )?;
    ///     Ok(())
    /// })
    /// .await?;
    /// ```
    pub async fn transaction<T>(
        &self,
        f: impl FnMut(&rusqlite::Connection) -> ferrobase_db::Result<T>,
    ) -> crate::Result<T> {
        // `?` maps `ferrobase_db::Error` into `crate::Error::Db`.
        let value = self.db().transaction(f).await?;
        Ok(value)
    }

    /// Returns the pooled auxiliary database (`auxiliary.db`).
    ///
    /// PocketBase uses a 20-connection pool for auxiliary data; logs and
    /// retention use this handle instead of opening a fresh SQLite connection
    /// per request.
    #[must_use]
    pub fn aux_db(&self) -> &Database {
        self.aux_db
            .as_ref()
            .expect("app accessed before bootstrap completed")
    }

    /// Returns the database handle when bootstrapped.
    #[must_use]
    pub fn try_db(&self) -> Option<&Database> {
        self.db.as_ref()
    }

    /// Returns `true` while one bootstrap state is live.
    ///
    /// Mirrors PocketBase's `IsBootstrapped()`: it becomes `false` as soon as
    /// [`App::clear_bootstrap`] starts (before the hook runs), and `true` again
    /// only after a successful [`App::bootstrap`].
    #[must_use]
    pub fn is_bootstrapped(&self) -> bool {
        self.bootstrapped.load(Ordering::SeqCst)
    }

    /// Returns a snapshot of all collections.
    #[must_use]
    pub fn collections(&self) -> Arc<Vec<Collection>> {
        self.collections.all()
    }

    /// Finds a collection by name or id.
    #[must_use]
    pub fn collection(&self, name_or_id: &str) -> Option<Arc<Collection>> {
        self.collections.find(name_or_id)
    }

    /// Returns the cached collections whose relation fields reference
    /// `collection`, with the matching fields.
    ///
    /// Mirrors PocketBase's `FindCachedCollectionReferences`
    /// (`core/collection_query.go`), which the collection delete integrity check
    /// uses: see [`crate::collections::find_references`] for the scanning and
    /// ordering rules. Pass the collection's own id in `exclude` to ignore
    /// self references, exactly like Go's delete hook.
    #[must_use]
    pub fn find_collection_references(
        &self,
        collection: &Collection,
        exclude: &[String],
    ) -> Vec<(Collection, Vec<Field>)> {
        crate::collections::find_references(self.collections.all().as_slice(), collection, exclude)
    }

    /// Fires the matching collection model after-error slot.
    ///
    /// Called for both a pre-write hook failure and a persistence failure; the
    /// original error is never masked.
    async fn trigger_collection_model_error(
        &self,
        action: ModelAction,
        collection: &Collection,
        message: impl Into<String>,
    ) {
        let hook = match action {
            ModelAction::Create => &self.hooks.on_model_after_create_error,
            ModelAction::Update => &self.hooks.on_model_after_update_error,
            ModelAction::Delete => &self.hooks.on_model_after_delete_error,
        };
        if hook.is_empty() {
            return;
        }
        let tag = collection.name.clone();
        let mut event = ModelErrorEvent::new(
            ModelValue::Collection(collection.clone()),
            action,
            message.into(),
        );
        event.app = self.handle();
        if let Err(error) = hook.trigger_tagged(&tag, &mut event).await {
            tracing::warn!(collection = %tag, ?action, %error, "collection model error hook failed");
        }
    }

    /// Returns the collection after-success slot for `action`.
    fn collection_after_success_hook(
        &self,
        action: CollectionAction,
    ) -> &AsyncHook<CollectionEvent> {
        match action {
            CollectionAction::Create => &self.hooks.on_collection_after_create_success,
            CollectionAction::Update => &self.hooks.on_collection_after_update_success,
            CollectionAction::Delete => &self.hooks.on_collection_after_delete_success,
        }
    }

    /// Returns the collection after-error slot for `action`.
    fn collection_after_error_hook(
        &self,
        action: CollectionAction,
    ) -> &AsyncHook<CollectionErrorEvent> {
        match action {
            CollectionAction::Create => &self.hooks.on_collection_after_create_error,
            CollectionAction::Update => &self.hooks.on_collection_after_update_error,
            CollectionAction::Delete => &self.hooks.on_collection_after_delete_error,
        }
    }

    /// Runs one collection lifecycle hook (`OnCollection*`) and returns its
    /// error.
    ///
    /// Collection events are tagged with `[collection.id, collection.name]`
    /// (PocketBase's `baseCollectionEventData.Tags()`), so a handler bound to
    /// either identifier observes the same event without running twice. A
    /// handler may mutate `event.collection`; the mutation is written back to
    /// `collection` even when the chain fails, mirroring the sync between
    /// PocketBase's collection and model events. A handler error becomes
    /// [`Error::Hook`]; a typed [`Error::Api`] passes through unchanged, so a
    /// hook can answer with its own status/`data` (Go's `e.ForbiddenError()`).
    async fn trigger_collection_lifecycle_hook(
        &self,
        hook: &AsyncHook<CollectionEvent>,
        action: CollectionAction,
        collection: &mut Collection,
        stage: &'static str,
    ) -> Result<()> {
        if hook.is_empty() {
            return Ok(());
        }
        let mut event = CollectionEvent::new(collection.clone(), action);
        event.app = self.handle();
        let id = collection.id.clone();
        let name = collection.name.clone();
        let result = hook
            .trigger_tagged_any(&[id.as_str(), name.as_str()], &mut event)
            .await;
        *collection = event.collection;
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                tracing::warn!(collection = %name, ?action, stage, %error, "collection hook failed");
                Err(match error {
                    Error::Hook(message) => Error::Hook(message),
                    // A handler-chosen envelope (Go's `*router.ApiError`) must
                    // survive the hook wrapper.
                    err @ Error::Api { .. } => err,
                    other => Error::Hook(other.to_string()),
                })
            }
        }
    }

    /// Fires the matching collection after-error slot.
    ///
    /// Handler errors are logged only: PocketBase joins them with the original
    /// failure, but [`Error`] has no joined variant, so the original error always
    /// wins (it is never swallowed by an error hook).
    async fn trigger_collection_after_error(
        &self,
        action: CollectionAction,
        collection: &Collection,
        message: String,
    ) {
        let hook = self.collection_after_error_hook(action);
        if hook.is_empty() {
            return;
        }
        let mut event = CollectionErrorEvent::new(collection.clone(), action, message);
        event.app = self.handle();
        let id = collection.id.clone();
        let name = collection.name.clone();
        if let Err(error) = hook
            .trigger_tagged_any(&[id.as_str(), name.as_str()], &mut event)
            .await
        {
            tracing::warn!(collection = %name, ?action, %error, "collection error hook failed");
        }
    }

    /// Fires both error slots for a failed collection write and returns the
    /// original error unchanged.
    ///
    /// PocketBase's model error event is the umbrella: its priority `-99`
    /// collection proxy runs `OnCollectionAfter*Error` first, then the model
    /// error handlers, so the collection slot is triggered first here too.
    async fn fail_collection_operation(
        &self,
        action: CollectionAction,
        model_action: ModelAction,
        collection: &Collection,
        error: Error,
    ) -> Error {
        self.fire_collection_write_error(action, model_action, collection, &error)
            .await;
        error
    }

    /// Fires the collection and model after-error slots on `self`.
    ///
    /// The view decides where the events land: [`App::save_collection_with_validation`]
    /// and [`App::delete_collection`] call this **inside** the write
    /// transaction with the transaction-bound view, so `event.app()` reports
    /// [`App::is_transactional`] and a handler can inspect (or compensate for)
    /// the uncommitted state before the rollback decision
    /// (`core/db.go:337-372`). Failures that happen before the write
    /// transaction (before/validate stages) call it with the pooled app.
    ///
    /// A handler error on either slot is logged only (see
    /// [`App::trigger_collection_after_error`]/[`App::trigger_collection_model_error`]),
    /// so the original failure is never masked. Nothing is fired when the
    /// original error is empty.
    async fn fire_collection_write_error(
        &self,
        action: CollectionAction,
        model_action: ModelAction,
        collection: &Collection,
        error: &Error,
    ) {
        let message = error.to_string();
        self.trigger_collection_after_error(action, collection, message.clone())
            .await;
        self.trigger_collection_model_error(model_action, collection, message)
            .await;
    }

    /// Persists a collection and synchronizes its physical table.
    ///
    /// This is PocketBase's `Save` pipeline (`core/db.go:252-310`): the
    /// create/update collection lifecycle hook runs first (PocketBase binds it
    /// at priority `-99` into the model chain), then the `OnModelCreate`/
    /// `OnModelUpdate` **chain** whose terminal default is
    /// validate → execute → SQL → cache reload, and finally the after-success
    /// slots (or the after-error slots when the chain failed). Direct service
    /// callers therefore observe the same order as the HTTP handlers.
    ///
    /// Callers that own a model-validation pass — the API handlers, whose
    /// schema/rule/uniqueness checks need database helpers — use
    /// [`App::save_collection_with_validation`] instead and pass that pass as
    /// the validation stage.
    ///
    /// The in-memory collections cache is reloaded from the database right
    /// after the write. Callers that run several writes inside one
    /// [`ferrobase_db::TransactionScope`] must use
    /// [`App::save_collection_without_cache`] instead (and reload once the
    /// transaction commits), otherwise uncommitted rows would be published to
    /// `/api/collections` readers and survive a rollback.
    pub async fn save_collection(
        &self,
        collection: &mut Collection,
        old: Option<&Collection>,
    ) -> Result<()> {
        self.save_collection_with_validation(collection, old, no_collection_validation)
            .await
    }

    /// Persists a collection with an explicit model-validation stage.
    ///
    /// Runs PocketBase's `Save` order (`core/db.go:252-310`) with the caller's
    /// validation in the slot Go fills with the model validator
    /// (`Collection.Validate()`):
    ///
    /// 1. The priority `-99` collection lifecycle proxy
    ///    (`OnCollectionCreate`/`OnCollectionUpdate`) runs before the model
    ///    handlers, exactly like PocketBase binds it into the same chain.
    /// 2. The `OnModelCreate`/`OnModelUpdate` **chain**. Its terminal default is
    ///    the rest of the save: the caller's validation, the validate slots, and
    ///    the `OnModel*Execute` chain (which owns the collection execute slot
    ///    and the SQL) — all of it runs **inside** the handler's
    ///    `event.next()`, so `event.next().await?` receives validation/SQL
    ///    errors and post-`next()` code observes the write
    ///    (`core/db.go:262-336`). The SQL runs inside
    ///    [`App::transaction_scoped`], and the cache reload, the dependent view
    ///    resync and the cross-process notification run after its commit.
    /// 3. After the chain returns `Ok`, PocketBase's `OnCollectionAfter*Success`
    ///    then `OnModelAfter*Success`; on an error the matching after-error slots
    ///    fire instead (`core/db.go:337-372`). A handler error raised after
    ///    `next()` therefore lands in the after-error slots, never the success
    ///    ones, because the chain result is the error. A **write** failure fires
    ///    them inside the write transaction first, with the transaction-bound
    ///    view (`event.app()` is [`App::is_transactional`]); the pre-write
    ///    stages keep firing them on the pooled app.
    ///
    /// A handler that returns without `event.next()` saves nothing and reports
    /// success (Go's `Save` returning the handler's `nil`). The caller's
    /// `collection` is updated to the value the pipeline produced (stored value,
    /// assigned id, normalize mutations).
    pub async fn save_collection_with_validation(
        &self,
        collection: &mut Collection,
        old: Option<&Collection>,
        validate: CollectionSaveValidation,
    ) -> Result<()> {
        let (action, model_action) = Self::collection_save_actions(old);
        let (collection_before, model_before) = if old.is_none() {
            (
                &self.hooks.on_collection_create,
                &self.hooks.on_model_create,
            )
        } else {
            (
                &self.hooks.on_collection_update,
                &self.hooks.on_model_update,
            )
        };
        // PocketBase binds `OnCollectionCreate`/`OnCollectionUpdate` at priority
        // `-99` inside the model chain, so the collection lifecycle hook always
        // runs before the model handlers (`core/collection_model.go:52-68`).
        if let Err(error) = self
            .trigger_collection_lifecycle_hook(collection_before, action, collection, "before")
            .await
        {
            return Err(self
                .fail_collection_operation(action, model_action, collection, error)
                .await);
        }
        let view: App = App::clone(self);
        let previous = old.cloned();
        // Set when the write transaction fires the after-error slots inside its
        // scope; this outer branch then leaves them alone (fire once).
        let error_hooks_fired = Arc::new(AtomicBool::new(false));
        let fired_for_body = Arc::clone(&error_hooks_fired);
        let result = self
            .trigger_collection_model_chain(
                model_before,
                model_action,
                collection,
                "before",
                move |collection| {
                    let view = view.clone();
                    let previous = previous.clone();
                    let fired = Arc::clone(&fired_for_body);
                    Box::pin(async move {
                        view.run_collection_save_body(
                            collection,
                            previous.as_ref(),
                            validate,
                            action,
                            model_action,
                            fired,
                        )
                        .await
                    })
                },
            )
            .await;
        match result {
            Ok(()) => {
                // PocketBase runs the success hooks only when the whole chain
                // (default included) returned nil (`core/db.go:337-350`), and it
                // defers them through `txInfo.OnComplete` when the save is
                // nested in a surrounding transaction: a rollback then fires the
                // error slots instead.
                let app = self.clone();
                let deferred_collection = collection.clone();
                let deferred = self.defer_transaction_completion(Box::new(move |outcome| {
                    Box::pin(async move {
                        match outcome {
                            TransactionOutcome::Committed => {
                                let mut collection = deferred_collection;
                                // A deferred success runs after the commit, so a
                                // handler error can no longer reject the save
                                // (PocketBase joins it into the transaction
                                // result; the slots only log here).
                                let _ = app
                                    .trigger_collection_success_slots(
                                        action,
                                        model_action,
                                        &mut collection,
                                    )
                                    .await;
                            }
                            TransactionOutcome::RolledBack => {
                                app.fire_collection_write_error(
                                    action,
                                    model_action,
                                    &deferred_collection,
                                    &transaction_rollback_error(),
                                )
                                .await;
                            }
                        }
                    })
                }));
                if deferred {
                    return Ok(());
                }
                self.trigger_collection_success_slots(action, model_action, collection)
                    .await
            }
            Err(error) => {
                // An error from the default itself (validation/SQL) or from a
                // handler after `next()` lands here, never in the success slots.
                // A write failure already fired the slots inside the write
                // transaction with the scoped app.
                if error_hooks_fired.load(Ordering::SeqCst) {
                    Err(error)
                } else {
                    Err(self
                        .fail_collection_operation(action, model_action, collection, error)
                        .await)
                }
            }
        }
    }

    /// Fires the collection then model after-success slots for `collection`.
    ///
    /// PocketBase binds the `OnCollectionAfter*Success` proxy at priority `-99`
    /// on the model chain, so a default-priority model handler observes the
    /// collection slot first. Handler mutations on the collection flow back into
    /// `collection`, like Go's shared `*core.Collection`.
    async fn trigger_collection_success_slots(
        &self,
        action: CollectionAction,
        model_action: ModelAction,
        collection: &mut Collection,
    ) -> Result<()> {
        self.trigger_collection_lifecycle_hook(
            self.collection_after_success_hook(action),
            action,
            collection,
            "after-success",
        )
        .await?;
        self.trigger_collection_model_success(model_action, collection)
            .await;
        Ok(())
    }

    /// Fires the collection and model after-error slots for a rejected prepared
    /// save and returns `error` unchanged.
    ///
    /// PocketBase reports a validation failure through
    /// `OnCollectionAfterCreateError`/`OnCollectionAfterUpdateError` once per
    /// failed `Save` (`core/db.go:329-342`).
    /// [`App::save_collection_with_validation`] already calls this for a
    /// validation-stage rejection; the public helper remains for callers that
    /// run their own validation outside the save pipeline. Handler errors on
    /// the after-error slots are logged only and never mask `error`.
    pub async fn fail_prepared_collection_save(
        &self,
        collection: &Collection,
        old: Option<&Collection>,
        error: Error,
    ) -> Error {
        let (action, model_action) = Self::collection_save_actions(old);
        self.fail_collection_operation(action, model_action, collection, error)
            .await
    }

    /// PocketBase's one-off `OnModelCreate`/`OnModelUpdate` default body.
    ///
    /// Runs inside the root chain's `e.Next()` (`core/db.go:262-336`): the
    /// caller's model validation, the collection/model validate slots, then the
    /// `OnModel*Execute` chain whose terminal default is the collection execute
    /// slot, the SQL and the cache reload. Every error returns to the handler's
    /// `next().await?` unchanged.
    ///
    /// The stage runs on `self` as an owned [`App::clone`] view: a chain
    /// terminal must be `'static`, so it cannot borrow the caller's `&App`.
    async fn run_collection_save_body(
        &self,
        collection: &mut Collection,
        old: Option<&Collection>,
        validate: CollectionSaveValidation,
        action: CollectionAction,
        model_action: ModelAction,
        error_hooks_fired: Arc<AtomicBool>,
    ) -> Result<()> {
        let model_execute = if old.is_none() {
            &self.hooks.on_model_create_execute
        } else {
            &self.hooks.on_model_update_execute
        };
        // PocketBase's `e.Model.Validate()`: the API layer owns the schema/rule/
        // uniqueness pass, so it is injected here instead of on the model.
        validate(self, collection, old).await?;
        // `OnCollectionValidate` runs before `OnModelValidate` (priority
        // `-99`), whose terminal default is PostValidate + the outer `e.Next()`
        // no-op for this pipeline.
        self.trigger_collection_lifecycle_hook(
            &self.hooks.on_collection_validate,
            action,
            collection,
            "validate",
        )
        .await?;
        self.trigger_collection_model_chain(
            &self.hooks.on_model_validate,
            model_action,
            collection,
            "validate",
            |_collection| Box::pin(async { Ok(()) }),
        )
        .await?;
        // `OnModel*Execute`'s terminal default: the collection execute slot and
        // the SQL. The write runs inside a transaction whose after-error slots
        // fire inside that transaction, before the rollback decision, with the
        // scoped app (`core/db.go:337-372`). The cache reload, the dependent
        // view resync and the cross-process notification run after the commit,
        // so an uncommitted schema is never published.
        let view = self.clone();
        let previous = old.cloned();
        let fired_for_execute = Arc::clone(&error_hooks_fired);
        self.trigger_collection_model_chain(
            model_execute,
            model_action,
            collection,
            "execute",
            move |collection| {
                let view = view.clone();
                let previous = previous.clone();
                let fired = Arc::clone(&fired_for_execute);
                Box::pin(async move {
                    let execute_hook = match action {
                        CollectionAction::Create => &view.hooks.on_collection_create_execute,
                        CollectionAction::Update => &view.hooks.on_collection_update_execute,
                        CollectionAction::Delete => &view.hooks.on_collection_delete_execute,
                    };
                    view.trigger_collection_lifecycle_hook(
                        execute_hook,
                        action,
                        collection,
                        "execute",
                    )
                    .await?;
                    let initial = collection.clone();
                    let initial_for_error = initial.clone();
                    let written = view
                        .transaction_scoped(
                            move |tx_app| {
                                let mut saved = initial;
                                let previous = previous.clone();
                                let fired = Arc::clone(&fired);
                                async move {
                                    match tx_app
                                        .save_collection_without_cache(
                                            &mut saved,
                                            previous.as_ref(),
                                        )
                                        .await
                                    {
                                        Ok(()) => Ok(saved),
                                        Err(error) => {
                                            tx_app
                                                .fire_collection_write_error(
                                                    action,
                                                    model_action,
                                                    &saved,
                                                    &error,
                                                )
                                                .await;
                                            fired.store(true, Ordering::SeqCst);
                                            Err(CollectionWriteFailure {
                                                error,
                                                collection: saved,
                                            })
                                        }
                                    }
                                }
                            },
                            |error| CollectionWriteFailure {
                                error: Error::Db(error),
                                collection: initial_for_error.clone(),
                            },
                        )
                        .await;
                    match written {
                        Ok(saved) => {
                            *collection = saved;
                            view.reload_collections().await?;
                            // Go's `OnModelSaveExecute` re-derives the fields of
                            // every view whose source collection schema changed.
                            // Errors are only logged there (a broken dependent
                            // view must not fail the base collection save).
                            if let Err(error) = view
                                .resync_view_fields(std::slice::from_ref(&collection.id))
                                .await
                            {
                                tracing::warn!(
                                    %error,
                                    "failed to resync dependent view collection fields"
                                );
                            }
                            view.notify_other_processes(COLLECTIONS_MARKER_PREFIX).await;
                            Ok(())
                        }
                        Err(failure) => {
                            *collection = failure.collection;
                            Err(failure.error)
                        }
                    }
                })
            },
        )
        .await
    }

    fn collection_save_actions(old: Option<&Collection>) -> (CollectionAction, ModelAction) {
        match old {
            Some(_) => (CollectionAction::Update, ModelAction::Update),
            None => (CollectionAction::Create, ModelAction::Create),
        }
    }

    /// Runs one collection-backed model hook as a PocketBase chain whose
    /// terminal element is `default`.
    ///
    /// Collections have no generic reflected model layer, so the collection is
    /// wrapped in [`ModelValue::Collection`] and the collection name + id are the
    /// tags (PocketBase's `baseCollectionEventData.Tags()`): a handler bound to
    /// either identifier observes the event exactly once.
    ///
    /// `default` is the stage's one-off handler — PocketBase passes the SQL, the
    /// collection execute slot, or the no-op PostValidate default as `oneOff` to
    /// `Hook.Trigger` (`tools/hook/hook.go:153`), so it runs **inside**
    /// [`ChainEvent::next`] and its error is what `next().await?` returns. The
    /// chain types require a `'static` terminal and the save body needs a
    /// `&App`, so the caller passes an owned [`App::clone`] view instead of a
    /// borrow.
    ///
    /// The stage works on a copy of the model and stores the final value back
    /// into `collection` when the chain returns: a mutation made before
    /// `next()` is seen by the default (PocketBase mutates the same object), one
    /// made after `next()` cannot change the SQL that already ran.
    async fn trigger_collection_model_chain<F>(
        &self,
        hook: &AsyncHook<ModelEvent>,
        action: ModelAction,
        collection: &mut Collection,
        stage: &'static str,
        default: F,
    ) -> Result<()>
    where
        F: for<'a> Fn(&'a mut Collection) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        let tag = collection.name.clone();
        let id = collection.id.clone();
        let mut event = ModelEvent::new(ModelValue::Collection(collection.clone()), action);
        event.app = self.handle();
        let default = Arc::new(default);
        let result = hook
            .trigger_chain_tagged_any(
                &[tag.as_str(), id.as_str()],
                &mut event,
                move |event: &mut ModelEvent| {
                    let default = Arc::clone(&default);
                    let mut model = match &event.model {
                        ModelValue::Collection(model) => model.clone(),
                        _ => {
                            return Box::pin(async {
                                Err(Error::Hook(
                                    "collection model chain received a non-collection model"
                                        .to_owned(),
                                ))
                            });
                        }
                    };
                    Box::pin(async move {
                        let result = default(&mut model).await;
                        // Keep the in-place model contract (Go's `e.Model` is
                        // the same object the default mutated): post-`next()`
                        // handlers observe the stored value, errors included.
                        event.model = ModelValue::Collection(model);
                        result
                    })
                },
            )
            .await;
        if let ModelValue::Collection(updated) = event.model {
            *collection = updated;
        }
        if let Err(error) = &result {
            tracing::warn!(collection = %tag, ?action, stage, %error, "collection model hook failed");
        }
        result
    }

    /// Fires the collection model after-success slot after a committed write.
    ///
    /// This is PocketBase's `OnModelAfter*Success` chain: the terminal default
    /// is a no-op, so a handler that returns without `next()` only skips the
    /// later success handlers. A handler error is logged only (the write is
    /// already committed).
    async fn trigger_collection_model_success(&self, action: ModelAction, collection: &Collection) {
        let hook = match action {
            ModelAction::Create => &self.hooks.on_model_after_create_success,
            ModelAction::Update => &self.hooks.on_model_after_update_success,
            ModelAction::Delete => &self.hooks.on_model_after_delete_success,
        };
        if hook.is_empty() {
            return;
        }
        let mut collection = collection.clone();
        let _ = self
            .trigger_collection_model_chain(
                hook,
                action,
                &mut collection,
                "after-success",
                |_collection| Box::pin(async { Ok(()) }),
            )
            .await;
    }

    /// Persists a collection **without** touching the in-memory cache.
    ///
    /// This is the cache-safe building block for multi-step writes: the caller
    /// owns the publication point and must call [`App::reload_collections`]
    /// after the surrounding transaction has committed (or rolled back).
    pub async fn save_collection_without_cache(
        &self,
        collection: &mut Collection,
        old: Option<&Collection>,
    ) -> Result<()> {
        let collections = self.collections.all();
        crate::collections::save(self.db(), collections.as_slice(), collection, old).await
    }

    /// Persists a collection against an explicit collections schema snapshot.
    ///
    /// Used by the transactional collections import: inside the scope the
    /// in-memory cache still holds the pre-import schema, while a view must be
    /// derived against the collections saved earlier in the same transaction.
    pub async fn save_collection_with_schema(
        &self,
        collection: &mut Collection,
        old: Option<&Collection>,
        collections: &[Collection],
    ) -> Result<()> {
        crate::collections::save(self.db(), collections, collection, old).await
    }

    /// Re-derives the fields of every view collection and saves the views whose
    /// derived schema changed (Go's `resaveViewsWithChangedFields`).
    ///
    /// Field ids are ignored during the comparison because Go regenerates the
    /// `_clone_*` ids on every view save. Failures are logged and skipped, like
    /// Go, so a single broken view cannot block unrelated collection saves.
    /// Returns the number of resaved views.
    pub async fn resync_view_fields(&self, exclude_ids: &[String]) -> Result<usize> {
        let mut schema = self.collections.all().as_ref().clone();
        let view_indexes: Vec<usize> = schema
            .iter()
            .enumerate()
            .filter(|(_, collection)| {
                collection.is_view()
                    && !exclude_ids
                        .iter()
                        .any(|excluded| excluded == &collection.id)
            })
            .map(|(index, _)| index)
            .collect();

        let mut resaved = 0usize;
        for index in view_indexes {
            let view = schema[index].clone();
            let query = view.view_query().to_owned();
            let collections = schema.clone();
            let derived = match self
                .db()
                .with_write(move |conn| {
                    Ok(crate::view_fields::derive_view_fields(
                        conn,
                        &collections,
                        &query,
                    ))
                })
                .await
            {
                Ok(Ok(derived)) => derived,
                Ok(Err(message)) => {
                    tracing::warn!(
                        view = %view.name,
                        %message,
                        "dependent view collection fields could not be derived"
                    );
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        view = %view.name,
                        %error,
                        "dependent view collection fields could not be derived"
                    );
                    continue;
                }
            };

            if view_fields_match(&view.fields, &derived.fields) {
                continue;
            }

            let mut updated = view.clone();
            updated.fields = derived.fields;
            if let Err(error) = self
                .save_collection_with_schema(&mut updated, Some(&view), schema.as_slice())
                .await
            {
                tracing::warn!(
                    view = %view.name,
                    %error,
                    "failed to resave dependent view collection"
                );
                continue;
            }
            if updated.is_view() {
                schema[index] = updated;
            }
            resaved += 1;
        }

        if resaved > 0 {
            self.reload_collections().await?;
        }
        Ok(resaved)
    }

    /// Deletes a collection and its table.
    ///
    /// The relation-reference integrity check runs **before** the write
    /// transaction, like PocketBase's `onCollectionDeleteExecute`: when other
    /// collections still point at it, neither the physical table nor the
    /// `_collections` row is touched and [`Error::CollectionReferences`] carries
    /// the referencing names. The collection's own id is excluded from the scan
    /// so self references do not block the delete.
    ///
    /// The collection lifecycle hooks bracket the work like PocketBase's model
    /// delete chain: [`AppHooks::on_collection_delete`] fires first (before the
    /// reference check), [`AppHooks::on_collection_delete_execute`] after the
    /// model delete slots and immediately before the table/row drop, and
    /// [`AppHooks::on_collection_after_delete_success`] after the commit.
    ///
    /// Like [`App::save_collection`], the cache is reloaded immediately; use
    /// [`App::delete_collection_without_cache`] inside a transaction scope
    /// (e.g. the collections import, which bypasses the integrity checks just
    /// like Go's `IntegrityChecks(false)`).
    ///
    /// The table/row drop runs inside [`App::transaction_scoped`], so a drop
    /// failure fires the after-error slots inside the transaction with the
    /// transaction-bound view (`event.app()` is [`App::is_transactional`]);
    /// the cache reload and the cross-process notification run after the
    /// commit.
    pub async fn delete_collection(&self, collection: &Collection) -> Result<()> {
        // PocketBase's `OnCollectionDelete` is bound to `OnModelDelete`, which
        // fires before the reference integrity check. A handler may mutate the
        // collection, so the rest of the delete works on the event value.
        let mut collection = collection.clone();
        if let Err(error) = self
            .trigger_collection_lifecycle_hook(
                &self.hooks.on_collection_delete,
                CollectionAction::Delete,
                &mut collection,
                "before",
            )
            .await
        {
            return Err(self
                .fail_collection_operation(
                    CollectionAction::Delete,
                    ModelAction::Delete,
                    &collection,
                    error,
                )
                .await);
        }

        if !collection.system {
            let references =
                self.find_collection_references(&collection, std::slice::from_ref(&collection.id));
            if !references.is_empty() {
                let error = Error::CollectionReferences {
                    collection: collection.name.clone(),
                    references: references
                        .into_iter()
                        .map(|(referencing, _)| referencing.name)
                        .collect(),
                };
                return Err(self
                    .fail_collection_operation(
                        CollectionAction::Delete,
                        ModelAction::Delete,
                        &collection,
                        error,
                    )
                    .await);
            }
        }

        // `OnModelDelete` is the chain's root: its terminal default is the
        // model execute chain (which owns the collection execute slot and the
        // SQL drop), so a handler that returns without `event.next()` deletes
        // nothing while a handler error after `next()` lands in the after-error
        // slots (`core/db.go:560-620`). The reference check above stays outside
        // the chain: it is a read-only guard PocketBase runs in the execute slot
        // and Ferrobase runs up front (documented order).
        let view: App = App::clone(self);
        // Set when the drop transaction fires the after-error slots inside its
        // scope; this outer branch then leaves them alone (fire once).
        let error_hooks_fired = Arc::new(AtomicBool::new(false));
        let fired_for_body = Arc::clone(&error_hooks_fired);
        let result = self
            .trigger_collection_model_chain(
                &self.hooks.on_model_delete,
                ModelAction::Delete,
                &mut collection,
                "before",
                move |collection| {
                    let view = view.clone();
                    let fired = Arc::clone(&fired_for_body);
                    Box::pin(
                        async move { view.run_collection_delete_body(collection, fired).await },
                    )
                },
            )
            .await;
        match result {
            Ok(()) => {
                self.trigger_collection_lifecycle_hook(
                    self.collection_after_success_hook(CollectionAction::Delete),
                    CollectionAction::Delete,
                    &mut collection,
                    "after-success",
                )
                .await?;
                self.trigger_collection_model_success(ModelAction::Delete, &collection)
                    .await;
                Ok(())
            }
            Err(error) => {
                // A failure before the drop transaction fires the slots here; a
                // drop failure already fired them inside the transaction with
                // the scoped app.
                if error_hooks_fired.load(Ordering::SeqCst) {
                    Err(error)
                } else {
                    Err(self
                        .fail_collection_operation(
                            CollectionAction::Delete,
                            ModelAction::Delete,
                            &collection,
                            error,
                        )
                        .await)
                }
            }
        }
    }

    /// PocketBase's one-off `OnModelDelete` default body.
    ///
    /// Runs inside the root chain's `e.Next()`: the `OnModelDeleteExecute` chain
    /// whose terminal default is the collection execute slot + the SQL drop, so
    /// `next().await?` receives the drop error (and a stopped execute chain
    /// skips the drop, exactly like Go's nested `OnModelDeleteExecute`). The
    /// drop runs inside a transaction whose after-error slots fire inside it,
    /// before the rollback decision, with the scoped app; the cache reload and
    /// the cross-process notification run after the commit.
    async fn run_collection_delete_body(
        &self,
        collection: &mut Collection,
        error_hooks_fired: Arc<AtomicBool>,
    ) -> Result<()> {
        let view = self.clone();
        self.trigger_collection_model_chain(
            &self.hooks.on_model_delete_execute,
            ModelAction::Delete,
            collection,
            "execute",
            move |collection| {
                let view = view.clone();
                let fired = Arc::clone(&error_hooks_fired);
                Box::pin(async move {
                    view.trigger_collection_lifecycle_hook(
                        &view.hooks.on_collection_delete_execute,
                        CollectionAction::Delete,
                        collection,
                        "execute",
                    )
                    .await?;
                    let initial = collection.clone();
                    let initial_for_error = initial.clone();
                    let written = view
                        .transaction_scoped(
                            move |tx_app| {
                                let saved = initial;
                                let fired = Arc::clone(&fired);
                                async move {
                                    match tx_app.delete_collection_without_cache(&saved).await {
                                        Ok(()) => Ok(saved),
                                        Err(error) => {
                                            tx_app
                                                .fire_collection_write_error(
                                                    CollectionAction::Delete,
                                                    ModelAction::Delete,
                                                    &saved,
                                                    &error,
                                                )
                                                .await;
                                            fired.store(true, Ordering::SeqCst);
                                            Err(CollectionWriteFailure {
                                                error,
                                                collection: saved,
                                            })
                                        }
                                    }
                                }
                            },
                            |error| CollectionWriteFailure {
                                error: Error::Db(error),
                                collection: initial_for_error.clone(),
                            },
                        )
                        .await;
                    match written {
                        Ok(saved) => {
                            *collection = saved;
                            view.reload_collections().await?;
                            view.notify_other_processes(COLLECTIONS_MARKER_PREFIX).await;
                            Ok(())
                        }
                        Err(failure) => {
                            *collection = failure.collection;
                            Err(failure.error)
                        }
                    }
                })
            },
        )
        .await
    }

    /// Deletes a collection **without** touching the in-memory cache.
    ///
    /// The caller must reload the cache after the surrounding transaction has
    /// committed or rolled back. This path intentionally keeps PocketBase's
    /// import behaviour: the reference integrity check is bypassed.
    pub async fn delete_collection_without_cache(&self, collection: &Collection) -> Result<()> {
        crate::collections::delete(self.db(), collection).await
    }

    /// Reloads the collection cache from `_collections`.
    pub async fn reload_collections(&self) -> Result<Arc<Vec<Collection>>> {
        let collections = crate::system::load(self.db()).await?;
        self.collections.store(collections);
        Ok(self.collections.all())
    }

    /// Returns the realtime broker.
    #[must_use]
    pub fn realtime_broker(&self) -> Arc<Broker> {
        Arc::clone(&self.realtime_broker)
    }

    /// Returns the process-wide in-memory key store.
    ///
    /// Mirrors PocketBase's `app.Store()`. The auth email handlers keep their
    /// two minute resend keys here; entries are never persisted and are gone
    /// after a restart, like Go.
    #[must_use]
    pub fn store(&self) -> &ExpiringStore {
        &self.store
    }

    /// Returns a snapshot of the current settings.
    #[must_use]
    pub fn settings(&self) -> SharedSettings {
        self.settings.load_full()
    }

    /// Reloads settings from `_params`, creating defaults when missing.
    ///
    /// The `--encryptionEnv` variable is resolved again on every reload, like
    /// Go's `loadParam`.
    pub async fn reload_settings(&self) -> Result<SharedSettings> {
        let previous = self.settings();
        let settings = Arc::new(
            Settings::load_or_create(self.db(), &self.config.settings_encryption()).await?,
        );
        self.apply_log_retention(&settings).await;
        self.settings.store(Arc::clone(&settings));
        self.invalidate_storage();
        self.sync_autobackup_job();
        // Go's `OnSettingsReload` destroys the rate limiters store and removes
        // its cleanup cron; the next rate-limited request re-creates both.
        self.cron.remove(crate::cron::RATE_LIMITERS_CLEANUP_JOB);
        let mut event = SettingsEvent::new(
            previous,
            Arc::clone(&settings),
            SettingsReloadSource::Reload,
        );
        event.app = self.handle();
        self.hooks.on_settings_reload.trigger(&mut event).await?;
        // The cache was invalidated above, so the next storage use will build a
        // new filesystem: fire `on_filesystem_create` now, while the hook can
        // still replace it.
        self.initialize_storage_filesystem().await?;
        Ok(settings)
    }

    /// Persists settings and updates the in-memory snapshot.
    ///
    /// Saving also re-synchronizes `__pbAutoBackup__` with
    /// `settings.backups.cron`, so a `PATCH /api/settings` changes the backup
    /// schedule without a restart (PocketBase's `OnSettingsReload` hook).
    ///
    /// The `--encryptionEnv` variable is resolved at save time, so a rotated
    /// key encrypts subsequent writes with the new value.
    pub async fn save_settings(&self, settings: Settings) -> Result<()> {
        let previous = self.settings();
        // PocketBase validates the model in `App.Save`; the API layer checks
        // `Settings::validate` first so it can return field-level errors.
        settings.validate().map_err(|errors| {
            Error::Settings(
                errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        })?;
        settings
            .save(self.db(), &self.config.settings_encryption())
            .await?;
        // PocketBase's `App.Save(settings)` -> `OnModelAfterUpdateSuccess` ->
        // `ReloadSettings()` -> `__pbAppLoggerOnSettingsReload__`, which deletes
        // the existing rows that the new `logs` config excludes.
        self.apply_log_retention(&settings).await;
        let settings = Arc::new(settings);
        self.settings.store(Arc::clone(&settings));
        self.invalidate_storage();
        self.sync_autobackup_job();
        // Go's `OnSettingsReload` destroys the rate limiters store and removes
        // its cleanup cron; the next rate-limited request re-creates both.
        self.cron.remove(crate::cron::RATE_LIMITERS_CLEANUP_JOB);
        self.notify_other_processes(SETTINGS_MARKER_PREFIX).await;
        let mut event =
            SettingsEvent::new(previous, Arc::clone(&settings), SettingsReloadSource::Save);
        event.app = self.handle();
        self.hooks.on_settings_reload.trigger(&mut event).await?;
        // The cache was invalidated above, so a new filesystem will be created
        // on the next storage use: fire `on_filesystem_create` now, while the
        // hook can still replace it.
        self.initialize_storage_filesystem().await?;
        Ok(())
    }

    /// Applies `Settings.Logs.MaxDays` / `MinLevel` to the **existing** log
    /// rows, mirroring PocketBase's `OnSettingsReload` hook:
    ///
    /// ```sql
    /// DELETE FROM _logs WHERE created <= now - maxDays OR level < minLevel
    /// ```
    ///
    /// followed by an `AuxVacuum()` when `maxDays == 0` (no logs are allowed).
    /// Failures only log a warning, exactly like PocketBase.
    async fn apply_log_retention(&self, settings: &Settings) {
        let max_days = settings.logs.max_days;
        let min_level =
            i32::try_from(settings.logs.min_level).unwrap_or(if settings.logs.min_level < 0 {
                i32::MIN
            } else {
                i32::MAX
            });

        let result = self
            .aux_db()
            .with_conn_result(|connection| -> ferrobase_jobs::Result<()> {
                let store = LogStore::new(connection);
                store.ensure_schema()?;

                let now = Utc::now();
                if max_days <= 0 {
                    store.delete_created_before(now)?;
                } else if let Some(days) = chrono::Duration::try_days(max_days)
                    && let Some(before) = now.checked_sub_signed(days)
                {
                    store.delete_created_before(before)?;
                }
                store.delete_below_level(min_level)?;

                // No logs are allowed -> try to free the unused disk space.
                if max_days == 0
                    && let Err(error) = store.vacuum()
                {
                    tracing::warn!(%error, "Failed to VACUUM auxiliary database");
                }
                Ok(())
            })
            .await;

        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "Failed to cleanup old logs"),
            Err(error) => tracing::warn!(%error, "Failed to cleanup old logs"),
        }
    }

    /// Returns the record-file storage for the current settings snapshot.
    ///
    /// This is the Rust counterpart of PocketBase's `App.NewFilesystem()`:
    /// local storage rooted at `<data_dir>/storage` by default, or the S3
    /// object store when `settings.s3.enabled` is true. Construction is cached
    /// and replaced when the settings snapshot changes (every
    /// [`App::save_settings`]/[`App::reload_settings`] publishes a new one), so
    /// the S3 connection pool is reused between requests. The cached value may
    /// be a filesystem a [`AppHooks::on_filesystem_create`] handler supplied;
    /// that hook only runs on the settings publication points because it is
    /// async.
    ///
    /// S3 operations are blocking, so HTTP handlers should await
    /// [`App::async_storage`] instead of calling the returned storage directly
    /// on the runtime thread.
    pub fn storage(&self) -> Result<Arc<Storage>> {
        let settings = self.settings();
        if let Some(cached) = self.cached_storage(&settings) {
            return Ok(cached);
        }

        let storage = Arc::new(build_storage(&self.config, &settings)?);
        self.cache_storage(settings, Arc::clone(&storage));
        Ok(storage)
    }

    /// Returns an [`AsyncStorage`] facade over [`App::storage`].
    ///
    /// Every call is moved to `tokio::task::spawn_blocking`, keeping axum
    /// workers free while a (possibly slow) S3 request is in flight.
    ///
    /// This stays synchronous on purpose: it returns the filesystem cached by
    /// [`App::storage`] (pre-built by [`App::bootstrap`],
    /// [`App::reload_settings`] or [`App::save_settings`] when a
    /// [`AppHooks::on_filesystem_create`] handler is bound), because an async
    /// hook cannot run from this sync path.
    pub fn async_storage(&self) -> Result<AsyncStorage> {
        Ok(AsyncStorage::from_shared(self.storage()?))
    }

    /// Creates the record filesystem for `settings`, giving
    /// [`AppHooks::on_filesystem_create`] a chance to supply its own.
    ///
    /// Matches PocketBase's `createFilesystem`: the event starts without a
    /// filesystem, handlers may set one, and the settings-selected local/S3
    /// backend is built as the default **after** the handlers ran. A handler
    /// error aborts the construction.
    async fn create_storage_filesystem(&self, settings: &SharedSettings) -> Result<Arc<Storage>> {
        let mut event = FilesystemCreateEvent::new(FilesystemKind::Storage);
        event.app = self.handle();
        if let Err(error) = self.hooks.on_filesystem_create.trigger(&mut event).await {
            tracing::warn!(%error, kind = %event.kind, "filesystem create hook failed");
            return Err(error);
        }
        Ok(match event.filesystem {
            Some(filesystem) => filesystem,
            None => Arc::new(build_storage(&self.config, settings)?),
        })
    }

    /// Builds and caches the filesystem, firing
    /// [`AppHooks::on_filesystem_create`] when a handler is bound.
    ///
    /// Called from the settings publication points ([`App::bootstrap`],
    /// [`App::reload_settings`], [`App::save_settings`]) because those are the
    /// places that know a new filesystem will be created and that can `await`
    /// the async hook. A cache already valid for the current snapshot is left
    /// untouched, so a handler that saves settings during bootstrap cannot make
    /// the hook fire twice.
    async fn initialize_storage_filesystem(&self) -> Result<()> {
        if self.hooks.on_filesystem_create.is_empty() {
            return Ok(());
        }
        let settings = self.settings();
        if self.cached_storage(&settings).is_some() {
            return Ok(());
        }
        let storage = self.create_storage_filesystem(&settings).await?;
        self.cache_storage(settings, storage);
        Ok(())
    }

    fn cache_storage(&self, settings: SharedSettings, storage: Arc<Storage>) {
        let mut cache = self
            .storage_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = Some(CachedStorage { settings, storage });
    }

    fn cached_storage(&self, settings: &SharedSettings) -> Option<Arc<Storage>> {
        let cache = self
            .storage_cache
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache
            .as_ref()
            .filter(|cached| Arc::ptr_eq(&cached.settings, settings))
            .map(|cached| Arc::clone(&cached.storage))
    }

    /// Drops the cached storage so the next [`App::storage`] call rebuilds it.
    fn invalidate_storage(&self) {
        let mut cache = self
            .storage_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = None;
    }

    /// Returns the process-wide backup manager.
    ///
    /// Clones share the single-active-operation slot
    /// ([`BackupManager::activity`]); override the app name per request with
    /// `with_app_name` so generated archives follow `settings.meta.appName`.
    #[must_use]
    pub fn backups(&self) -> &BackupManager {
        &self.backups
    }

    /// Fires [`AppHooks::on_backup_create`] after an archive was stored.
    ///
    /// The backup/restore API create endpoint calls this with the stored
    /// archive key, and [`App::start_backup_hook_bridge`] calls it for the
    /// `__pbAutoBackup__` cron job (before that job's retention pass). The
    /// manager's active-operation slot is released before the returned future
    /// is awaited (the create call returned), so a handler can safely start
    /// another backup. Handler errors are logged and swallowed: the archive
    /// already exists and the HTTP `204` must not turn into a failure.
    pub async fn trigger_backup_create(&self, name: &str) {
        let mut event = BackupEvent::new(name, BackupAction::Create);
        event.app = self.handle();
        if let Err(error) = self.hooks.on_backup_create.trigger(&mut event).await {
            tracing::warn!(backup = %name, %error, "backup create hook failed");
        }
    }

    /// Fires [`AppHooks::on_backup_restore`] after a staged archive committed.
    ///
    /// The live restore calls this between `commit_staged_restore` and the
    /// process restart. The database pools are already closed at that point, so
    /// handlers must not perform database work. Handler errors are logged and
    /// swallowed; a hook must never block the restart.
    pub async fn trigger_backup_restore(&self, name: &str) {
        let mut event = BackupEvent::new(name, BackupAction::Restore);
        event.app = self.handle();
        if let Err(error) = self.hooks.on_backup_restore.trigger(&mut event).await {
            tracing::warn!(backup = %name, %error, "backup restore hook failed");
        }
    }

    /// Prevents the process from touching the data directory any more.
    ///
    /// Stops the cron ticker and closes the SQLite writer/read pool. Called by
    /// the live restore before the `pb_data` swap; after it returns the app can
    /// only be restarted, not used.
    pub async fn quiesce_for_restore(&self) {
        self.cron.stop();
        if let Some(db) = self.try_db() {
            db.close().await;
        }
    }

    /// Replaces the process-restart step used after a live restore.
    ///
    /// Tests use this to observe a restore without replacing the test process;
    /// production should keep the default (re-exec the server binary).
    pub fn set_restart_handler(&self, handler: RestartHandler) {
        *self
            .restart_handler
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handler);
    }

    /// Restores the default re-exec restart step.
    pub fn clear_restart_handler(&self) {
        *self
            .restart_handler
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Runs the configured restart step after a live restore.
    ///
    /// The default implementation logs the outcome and re-executes the current
    /// binary; a custom [`RestartHandler`] may return instead.
    pub fn restart_after_restore(&self, outcome: &RestoreOutcome) {
        let handler = self
            .restart_handler
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        match handler {
            Some(handler) => handler(outcome),
            None => restore::default_restart(outcome),
        }
    }

    /// Applies the current `settings.backups.cron` to the scheduler.
    ///
    /// No-op before bootstrap (no database to back up); the bootstrap path
    /// registers the job itself once the initial settings are loaded.
    fn sync_autobackup_job(&self) {
        let Some(runtime) = self.cron_runtime() else {
            return;
        };
        cron::register_autobackup_job(&self.cron, runtime);
    }

    /// Builds the runtime shared by the built-in cron job bodies.
    ///
    /// The automatic-backup callback forwards each stored archive key into the
    /// hook bridge channel created by [`App::bootstrap`]. Both the bootstrap
    /// registration and every settings reload must use this constructor: a
    /// runtime without the callback would silently stop reporting automatic
    /// backups after the first `save_settings`/`reload_settings`.
    fn cron_runtime(&self) -> Option<Arc<CronRuntime>> {
        let db = self.try_db()?;
        let aux_db = self.aux_db.as_ref()?;
        let mut runtime = CronRuntime::new(
            db.clone(),
            aux_db.clone(),
            Arc::clone(&self.settings),
            Arc::clone(&self.collections),
            &self.config.data_dir,
        )
        .with_activity(self.backups.activity().clone());

        if let Some(sender) = self.backup_hook_sender() {
            runtime = runtime.with_backup_created(move |key| {
                // A closed receiver means no bridge is running (an embedder
                // that never served, or a cleared app); the archive is still
                // valid, so dropping the notification is not an error.
                let _ = sender.send(key);
            });
        }

        Some(Arc::new(runtime))
    }

    /// Returns the cron scheduler shared by `/api/crons` and plugins.
    ///
    /// Bootstrap registers PocketBase's four default jobs plus the conditional
    /// automatic backup job; the ticker is started only by [`App::start_cron`]
    /// (`serve`).
    #[must_use]
    pub fn cron(&self) -> &Scheduler {
        &self.cron
    }

    /// Starts the cron ticker on the current tokio runtime.
    ///
    /// Returns [`Error::Jobs`] wrapping [`ferrobase_jobs::JobsError::NoRuntime`]
    /// when called outside a runtime. Calling it while already running restarts
    /// the ticker, matching PocketBase's `Cron.Start`.
    pub fn start_cron(&self) -> Result<()> {
        self.cron.start().map_err(Error::from)
    }

    /// Stops the cron ticker (no-op when it is not running).
    pub fn stop_cron(&self) {
        self.cron.stop();
    }

    /// Returns the configured mail transport.
    /// Mirrors PocketBase's `App.NewMailClient`: SMTP when
    /// `settings.smtp.enabled` is true, otherwise the local `sendmail`
    /// fallback. Construction never opens a connection; I/O happens in
    /// [`Mailer::send`].
    #[must_use]
    pub fn mailer(&self) -> Arc<dyn Mailer> {
        if let Some(mailer) = self
            .mailer_override
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            return Arc::clone(mailer);
        }

        let settings = self.settings();
        if settings.smtp.enabled {
            Arc::new(SmtpMailer::new(SmtpConfig {
                enabled: true,
                host: settings.smtp.host.clone(),
                // Go keeps the SMTP port as a plain `int` and lets the dial
                // fail for out-of-range values; the transport struct keeps a
                // `u16`, so clamp instead of failing settings saves.
                port: u16::try_from(settings.smtp.port).unwrap_or_default(),
                username: settings.smtp.username.clone(),
                password: settings.smtp.password.clone(),
                tls: settings.smtp.tls,
                local_name: (!settings.smtp.local_name.is_empty())
                    .then(|| settings.smtp.local_name.clone()),
                auth_method: SmtpAuthMethod::from_name(&settings.smtp.auth_method),
            }))
        } else {
            Arc::new(SendmailMailer::new())
        }
    }

    /// Sends a message through the configured transport, firing
    /// [`AppHooks::on_mailer_send`] exactly once first.
    ///
    /// This is the single production send path (PocketBase's
    /// `OnMailerSend` interceptor on `NewMailClient`): the hook sees the fully
    /// rendered message and may replace it, and a hook error aborts the send
    /// before any transport I/O happens.
    ///
    /// The hook is a PocketBase chain: the **actual transport send** is the
    /// terminal default, so a handler that returns without `event.next()` sends
    /// nothing (Go's "the handler took over with `e.Next()`"). A handler that
    /// sets [`MailerEvent::skip_send`] — with or without `next()` — suppresses
    /// the transport too; the flag is the pre-chain approximation kept for
    /// compatibility. No "sent" log line is written when either the chain or
    /// the flag skips the send.
    ///
    /// # Errors
    ///
    /// Returns the handler error unchanged when the hook aborts, or the
    /// transport error wrapped in [`Error::Jobs`].
    pub async fn send_mail(&self, message: Message) -> Result<()> {
        self.send_mail_returning(message).await.map(|_| ())
    }

    /// Sends a message through the configured transport and reports the
    /// **final message object** of the [`AppHooks::on_mailer_send`] chain.
    ///
    /// This is [`App::send_mail`] with a return value: both share the exact same
    /// implementation (the hook chain, its error handling and the terminal
    /// transport default), so no caller can observe a different send.
    ///
    /// PocketBase's generic interceptor passes `e.Message` to the hook chain and
    /// the chain mutates that message in place (`core/base.go:691-700`);
    /// `mails/record.go:91-113` reads `e.Message.To[0]` only **after**
    /// `e.Mailer.Send(e.Message)` returned. The reported value is therefore the
    /// final message object of the chain, not the state frozen at `next()` time:
    ///
    /// - a `To` rewrite made before `event.next()` moves both the delivered and
    ///   the reported recipient;
    /// - a handler that takes the mail over (returns without `event.next()`) or
    ///   sets [`MailerEvent::skip_send`] sends nothing, yet the surviving
    ///   message is still reported — `Send` returns `nil` in Go, so
    ///   `mails/record.go` still writes `sentTo` from that message;
    /// - a mutation made *after* `event.next()` does not change what the
    ///   transport received, but it is still part of the reported message:
    ///   Go handlers mutate the same `*mailer.Message` that `record.go` reads
    ///   once `Send` returned.
    ///
    /// # Returns
    ///
    /// This method itself never returns `Ok(None)`: it always reports
    /// `Some(final message)`, because [`MailerEvent::message`] is not optional,
    /// so no handler can clear it (PocketBase's `*mailer.Message` can be set to
    /// `nil`, an edge this typed event cannot represent). A handler that wants
    /// to suppress the recipient empties `To` instead, which leaves the OTP
    /// `sentTo` empty exactly like PocketBase's `toAddress == ""` early return
    /// (`mails/record.go:91-97`).
    ///
    /// The `Option` exists for the **record-mail funnel**
    /// (`ferrobase_api::record_mails`), which reports `None` to its own caller
    /// only when a **flow** hook takes the mail over before the one-off handler
    /// that would deliver it ran (the handler answers without `event.next()`)
    /// or sets [`MailerEvent::skip_send`]. Either way the one-off is never
    /// executed, so there is no message to read a recipient from.
    ///
    /// # Errors
    ///
    /// Returns the handler error unchanged when the hook aborts, or the
    /// transport error wrapped in [`Error::Jobs`].
    pub async fn send_mail_returning(&self, message: Message) -> Result<Option<Message>> {
        let mailer = self.mailer();
        let mut event = MailerEvent::new(message);
        event.app = self.handle();
        // The terminal default is the real send, so `next()` runs it inline and
        // a handler that never calls it sends nothing. Whatever the terminal
        // did, the event keeps the final message object, which is what
        // PocketBase reads after `Send` returned.
        if let Err(error) = self
            .hooks
            .on_mailer_send
            .trigger_chain(&mut event, {
                let mailer = Arc::clone(&mailer);
                move |event: &mut MailerEvent| {
                    let mailer = Arc::clone(&mailer);
                    Box::pin(async move {
                        if event.skip_send {
                            return Ok(());
                        }
                        mailer.send(&event.message).await.map_err(Error::from)
                    })
                }
            })
            .await
        {
            tracing::warn!(%error, "mailer send hook failed");
            return Err(error);
        }
        Ok(Some(event.message))
    }

    /// Fires [`AppHooks::on_file_download`] **observe-only**, without the chain
    /// cursor.
    ///
    /// The HTTP download handler does not use this helper: it drives the hook as
    /// a PocketBase chain so that `event.next()` runs the response action
    /// (`fsys.Serve`) and a handler that stops the chain answers the empty
    /// `200 OK` (`ferrobase-api`'s `files.rs`). This helper remains for callers
    /// that only want the notification (no `next()` available) and keeps the
    /// pre-chain semantics. A handler error aborts the caller's download; the
    /// caller maps it to PocketBase's generic `400` envelope. The event is
    /// mutable so a handler can observe the full payload (including
    /// [`FileEvent::served_path`]/[`FileEvent::served_name`]/
    /// [`FileEvent::thumb_error`]); this helper itself performs no response
    /// work, so the caller is responsible for honouring the values a handler
    /// left behind.
    pub async fn trigger_file_download(&self, event: &mut FileEvent) -> Result<()> {
        if self.hooks.on_file_download.is_empty() {
            return Ok(());
        }
        event.app = self.handle();
        if let Err(error) = self.hooks.on_file_download.trigger(event).await {
            tracing::warn!(%error, "file download hook failed");
            return Err(error);
        }
        Ok(())
    }

    /// Fires [`AppHooks::on_file_token`] **observe-only**, without the chain
    /// cursor.
    ///
    /// The HTTP token handler drives the hook as a PocketBase chain instead
    /// (`ferrobase-api`'s `files.rs`): `event.next()` runs the `{"token": ...}`
    /// response and a stopped chain answers the empty `200 OK`. A handler may
    /// replace [`FileEvent::token`]; this helper responds with the value left in
    /// the event, and a handler error is mapped by the caller to PocketBase's
    /// generic `400` envelope.
    pub async fn trigger_file_token(&self, event: &mut FileEvent) -> Result<()> {
        if self.hooks.on_file_token.is_empty() {
            return Ok(());
        }
        event.app = self.handle();
        if let Err(error) = self.hooks.on_file_token.trigger(event).await {
            tracing::warn!(%error, "file token hook failed");
            return Err(error);
        }
        Ok(())
    }

    /// Fires [`AppHooks::on_realtime_connect`] **observe-only**, without the
    /// chain cursor.
    ///
    /// The HTTP connect handler drives the hook as a PocketBase chain instead
    /// (`ferrobase-api`'s `realtime.rs`): `event.next()` registers the client
    /// and starts the SSE stream, and a stopped chain answers the empty
    /// `200 OK` without registering anything. A handler may add subscriptions to
    /// the event; a handler error aborts the connection before registration and
    /// is mapped by the caller to PocketBase's generic `400` envelope.
    pub async fn trigger_realtime_connect(&self, event: &mut RealtimeConnectEvent) -> Result<()> {
        if self.hooks.on_realtime_connect.is_empty() {
            return Ok(());
        }
        event.app = self.handle();
        if let Err(error) = self.hooks.on_realtime_connect.trigger(event).await {
            tracing::warn!(%error, "realtime connect hook failed");
            return Err(error);
        }
        Ok(())
    }

    /// Fires [`AppHooks::on_realtime_subscribe`] as an observe-only pass.
    ///
    /// The API subscribe handler now drives the slot through
    /// [`AsyncHook::trigger_chain`](crate::AsyncHook::trigger_chain) so a
    /// handler that returns without calling `event.next()` skips the default
    /// subscription update. This helper stays public for callers that only want
    /// the legacy observe-and-rewrite pass (it does not expose the chain
    /// cursor); a handler error aborts the update without changing the client.
    pub async fn trigger_realtime_subscribe(
        &self,
        event: &mut RealtimeSubscribeEvent,
    ) -> Result<()> {
        if self.hooks.on_realtime_subscribe.is_empty() {
            return Ok(());
        }
        event.app = self.handle();
        if let Err(error) = self.hooks.on_realtime_subscribe.trigger(event).await {
            tracing::warn!(%error, "realtime subscribe hook failed");
            return Err(error);
        }
        Ok(())
    }

    /// Fires [`AppHooks::on_realtime_message`] as an observe-only pass.
    ///
    /// The API stream now drives the slot through
    /// [`AsyncHook::trigger_chain`](crate::AsyncHook::trigger_chain): a handler
    /// that returns without `event.next()` drops the frame while keeping the
    /// connection open. This helper stays public for the legacy
    /// observe-and-rewrite pass (it does not expose the chain cursor); a
    /// handler error closes the connection without writing the frame.
    pub async fn trigger_realtime_message(&self, event: &mut RealtimeMessageEvent) -> Result<()> {
        if self.hooks.on_realtime_message.is_empty() {
            return Ok(());
        }
        event.app = self.handle();
        if let Err(error) = self.hooks.on_realtime_message.trigger(event).await {
            tracing::warn!(%error, "realtime message hook failed");
            return Err(error);
        }
        Ok(())
    }

    /// Replaces the mail transport (tests, plugins and offline development).
    ///
    /// The override survives settings saves; call
    /// [`App::clear_mailer_override`] to restore the settings-derived
    /// transport.
    pub fn set_mailer_override(&self, mailer: Arc<dyn Mailer>) {
        *self
            .mailer_override
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(mailer);
    }

    /// Removes a previously installed transport override.
    pub fn clear_mailer_override(&self) {
        *self
            .mailer_override
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Returns the hooks registry.
    #[must_use]
    pub fn hooks(&self) -> &AppHooks {
        &self.hooks
    }

    /// Returns the mutable hooks registry.
    ///
    /// Binds a handler on this app instance. The registry is an `Arc` shared by
    /// every transaction-bound view of the app, so a bind made while no view is
    /// alive mutates the shared registry in place; if a view is alive the copy-
    /// on-write makes the bind private to this app (a scoped view never outlives
    /// the transaction that produced it, so production binding happens before
    /// requests).
    pub fn hooks_mut(&mut self) -> &mut AppHooks {
        Arc::make_mut(&mut self.hooks)
    }

    /// Fires the model-create hooks for an arbitrary table row.
    ///
    /// This is the generic counterpart of the record pipeline's model slots:
    /// it builds a [`ModelValue::Other`] and runs PocketBase's
    /// `OnModelCreate` → `OnModelValidate` → `OnModelCreateExecute` order.
    /// Prefer [`Self::write_other_model`], which wraps the SQL write and also
    /// fires the after-success/after-error slots. Call this directly only when
    /// the caller needs a custom write boundary; it must then call
    /// [`Self::trigger_other_model_create_success`] or
    /// [`Self::trigger_other_model_create_error`].
    pub async fn trigger_other_model_create(
        &self,
        table: impl Into<String>,
        value: serde_json::Value,
    ) -> Result<()> {
        let table = table.into();
        self.trigger_other_model_before(&table, &value, ModelAction::Create)
            .await
    }

    /// Fires the model before-update hooks for an arbitrary table row.
    pub async fn trigger_other_model_update(
        &self,
        table: impl Into<String>,
        value: serde_json::Value,
    ) -> Result<()> {
        let table = table.into();
        self.trigger_other_model_before(&table, &value, ModelAction::Update)
            .await
    }

    /// Fires the model before-delete hooks for an arbitrary table row.
    pub async fn trigger_other_model_delete(
        &self,
        table: impl Into<String>,
        value: serde_json::Value,
    ) -> Result<()> {
        let table = table.into();
        self.trigger_other_model_before(&table, &value, ModelAction::Delete)
            .await
    }

    /// Writes one row of an arbitrary table through the generic model pipeline.
    ///
    /// `write` owns the SQL statement and must not itself call the model
    /// triggers. The helper fires the action's before/validate/execute hooks,
    /// awaits the write, then fires the matching after-success or after-error
    /// slot. A before-hook error aborts without running `write`.
    ///
    /// The action's lifecycle slot (`OnModelCreate`/`OnModelUpdate`/
    /// `OnModelDelete`) is a PocketBase chain whose terminal default is the
    /// rest of this pipeline (validate, execute, `write`, after-success), so a
    /// handler that returns without `event.next()` writes nothing and reports
    /// success. The validate slot's default is PostValidate's no-op (stopping
    /// it only skips later validate handlers), and the execute slot's default
    /// is `write` itself: stopping that one skips the statement but still fires
    /// the success slot, exactly like Go's `Save` seeing a `nil` error.
    ///
    /// This is the extension point for compiled plugins and internal tables
    /// that live outside the record pipeline; it mirrors PocketBase's
    /// `OnModel*` family for a `core.Model` row without introducing a
    /// reflection-based model trait.
    pub async fn write_other_model<F, Fut>(
        &self,
        table: impl Into<String>,
        value: serde_json::Value,
        action: ModelAction,
        write: F,
    ) -> Result<()>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send,
    {
        let table = table.into();
        self.write_other_model_with_value(table, value, action, move |_value| write())
            .await
    }

    /// Writes one row of an arbitrary table and hands the model chain's final
    /// value to `write`.
    ///
    /// PocketBase's `OnModel*Execute` terminal exports the **live** `e.Model`
    /// (`core/db.go:283-307`), so a handler's `e.Model.Set(...)` is part of the
    /// inserted/updated row. This form lets the caller rebuild its statement
    /// from that value; [`App::write_other_model`] is the adapter for callers
    /// whose statement is already fixed.
    ///
    /// The row the chain carries at `next()` time is the one handed over (a
    /// mutation made after `next()` is too late for a statement that already
    /// ran, PocketBase's ordering).
    pub async fn write_other_model_with_value<F, Fut>(
        &self,
        table: impl Into<String>,
        value: serde_json::Value,
        action: ModelAction,
        write: F,
    ) -> Result<()>
    where
        F: FnOnce(serde_json::Value) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send,
    {
        let table = table.into();
        // The tags are PocketBase's `baseModelEventData.Tags()`: a table that
        // names a collection is a record proxy (`_otps`) and is addressable by
        // its collection id too; a plain table (`_logs`) keeps the physical
        // name alone (`core/events.go:31-41`).
        let tags = self.other_model_tags(&table);
        let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
        let mut value = value;
        // The write is the execute stage's one-off default, so it runs inside
        // the handler's `event.next()`; `Arc<Mutex<Option<_>>>` lets the `Fn`
        // terminal own it while still running it exactly once (a second
        // `next()` finds the slot empty, like a consumed one-off handler).
        let write = Arc::new(Mutex::new(Some(write)));
        let view: App = App::clone(self);
        let default_table = table.clone();
        let result = self
            .trigger_other_model_chain(
                self.other_model_lifecycle_hook(action),
                action,
                &tag_refs,
                &mut value,
                "before",
                move |value| {
                    let view = view.clone();
                    let table = default_table.clone();
                    let write = Arc::clone(&write);
                    Box::pin(async move {
                        let tags = view.other_model_tags(&table);
                        let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
                        // `OnModelValidate`'s terminal default is PostValidate's
                        // no-op (+ the outer `e.Next()` continuation).
                        view.trigger_other_model_chain(
                            &view.hooks.on_model_validate,
                            action,
                            &tag_refs,
                            value,
                            "validate",
                            |_value| Box::pin(async { Ok(()) }),
                        )
                        .await?;
                        // `OnModel*Execute`'s terminal default is `write`.
                        let execute_view = view.clone();
                        let execute_table = table.clone();
                        view.trigger_other_model_chain(
                            view.other_model_execute_hook(action),
                            action,
                            &tag_refs,
                            value,
                            "execute",
                            move |row: &mut serde_json::Value| {
                                let write = Arc::clone(&write);
                                let _ = &execute_table;
                                let _ = &execute_view;
                                // The row as the handlers left it at `next()`
                                // time (`e.Model` in Go).
                                let row = row.clone();
                                Box::pin(async move {
                                    let write = write.lock().unwrap().take();
                                    match write {
                                        Some(write) => write(row).await,
                                        // Only reachable if a handler called
                                        // `next()` twice; the one-off handler is
                                        // consumed by the first call.
                                        None => Ok(()),
                                    }
                                })
                            },
                        )
                        .await
                    })
                },
            )
            .await;
        match result {
            Ok(()) => {
                self.trigger_other_model_success(&tag_refs, &value, action)
                    .await;
                Ok(())
            }
            // A write/validation error or a handler error after `next()` lands
            // in the error slot, never the success one (Go's `save()`).
            Err(error) => {
                self.trigger_other_model_error(&tag_refs, &value, action, error.to_string())
                    .await;
                Err(error)
            }
        }
    }

    /// The tags one generic-table model event carries.
    ///
    /// PocketBase's `baseModelEventData.Tags()` returns `Model.HookTags()` when
    /// the model implements `HookTagger` and `[Model.TableName()]` otherwise
    /// (`core/events.go:31-41`). The `*OTP` proxy embeds `*Record`, so its tags
    /// are `[collection.Name, collection.Id]` of the `_otps` collection
    /// (`core/otp_model.go:35-48`, `core/record_model.go:599-602`); a plain
    /// table such as `_logs` (`core/log_model.go`) keeps its physical name
    /// alone.
    fn other_model_tags(&self, table: &str) -> Vec<String> {
        let id = self
            .collections
            .all()
            .iter()
            .find(|collection| collection.name == table)
            .map(|collection| collection.id.clone())
            .filter(|id| !id.is_empty());
        match id {
            Some(id) => vec![table.to_owned(), id],
            None => vec![table.to_owned()],
        }
    }

    /// Fires the model after-create-success hook for an arbitrary table row.
    ///
    /// The write is already committed, so a handler error is only logged.
    pub async fn trigger_other_model_create_success(
        &self,
        table: impl Into<String>,
        value: serde_json::Value,
    ) {
        let table = table.into();
        let tags = self.other_model_tags(&table);
        let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
        self.trigger_other_model_success(&tag_refs, &value, ModelAction::Create)
            .await;
    }

    /// Fires the model after-create-error hook for an arbitrary table row.
    pub async fn trigger_other_model_create_error(
        &self,
        table: impl Into<String>,
        value: serde_json::Value,
        message: impl Into<String>,
    ) {
        let table = table.into();
        let message = message.into();
        let tags = self.other_model_tags(&table);
        let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
        self.trigger_other_model_error(&tag_refs, &value, ModelAction::Create, message)
            .await;
    }

    fn other_model_lifecycle_hook(&self, action: ModelAction) -> &AsyncHook<ModelEvent> {
        match action {
            ModelAction::Create => &self.hooks.on_model_create,
            ModelAction::Update => &self.hooks.on_model_update,
            ModelAction::Delete => &self.hooks.on_model_delete,
        }
    }

    fn other_model_execute_hook(&self, action: ModelAction) -> &AsyncHook<ModelEvent> {
        match action {
            ModelAction::Create => &self.hooks.on_model_create_execute,
            ModelAction::Update => &self.hooks.on_model_update_execute,
            ModelAction::Delete => &self.hooks.on_model_delete_execute,
        }
    }

    fn other_model_success_hook(&self, action: ModelAction) -> &AsyncHook<ModelEvent> {
        match action {
            ModelAction::Create => &self.hooks.on_model_after_create_success,
            ModelAction::Update => &self.hooks.on_model_after_update_success,
            ModelAction::Delete => &self.hooks.on_model_after_delete_success,
        }
    }

    fn other_model_error_hook(&self, action: ModelAction) -> &AsyncHook<ModelErrorEvent> {
        match action {
            ModelAction::Create => &self.hooks.on_model_after_create_error,
            ModelAction::Update => &self.hooks.on_model_after_update_error,
            ModelAction::Delete => &self.hooks.on_model_after_delete_error,
        }
    }

    /// Runs one generic-model hook as a PocketBase chain whose terminal
    /// element is `default`.
    ///
    /// Same contract as [`App::trigger_collection_model_chain`]: the stage's
    /// one-off handler runs **inside** `e.Next()`, so its error is what
    /// `next().await?` returns and a post-`next()` mutation cannot reach a write
    /// that already ran. The table name is the hook tag. The row is copied into
    /// the event and stored back into `value` when the chain returns.
    async fn trigger_other_model_chain<F>(
        &self,
        hook: &AsyncHook<ModelEvent>,
        action: ModelAction,
        tags: &[&str],
        value: &mut serde_json::Value,
        stage: &'static str,
        default: F,
    ) -> Result<()>
    where
        F: for<'a> Fn(&'a mut serde_json::Value) -> BoxHookFuture<'a> + Send + Sync + 'static,
    {
        let table = tags.first().copied().unwrap_or_default().to_owned();
        let mut event = ModelEvent::new(
            ModelValue::Other {
                table: table.clone(),
                value: value.clone(),
            },
            action,
        );
        event.app = self.handle();
        let tag = table.clone();
        let default = Arc::new(default);
        let result = hook
            .trigger_chain_tagged_any(tags, &mut event, move |event: &mut ModelEvent| {
                let default = Arc::clone(&default);
                let mut row = match &event.model {
                    ModelValue::Other { value, .. } => value.clone(),
                    _ => {
                        return Box::pin(async {
                            Err(Error::Hook(
                                "other model chain received a non-row model".to_owned(),
                            ))
                        });
                    }
                };
                let table = tag.clone();
                Box::pin(async move {
                    let result = default(&mut row).await;
                    event.model = ModelValue::Other { table, value: row };
                    result
                })
            })
            .await;
        if let ModelValue::Other { value: updated, .. } = &event.model {
            *value = updated.clone();
        }
        if let Err(error) = &result {
            tracing::warn!(table = %table, ?action, stage, %error, "other model hook failed");
        }
        result
    }

    /// Fires the three generic-model before slots observe-only.
    ///
    /// Used by callers that own the write themselves (the request-log writer);
    /// they cannot gate the write from here, so the slots keep the pre-chain
    /// semantics. The chained write path is [`App::write_other_model`].
    async fn trigger_other_model_before(
        &self,
        table: &str,
        value: &serde_json::Value,
        action: ModelAction,
    ) -> Result<()> {
        let hooks = [
            self.other_model_lifecycle_hook(action),
            &self.hooks.on_model_validate,
            self.other_model_execute_hook(action),
        ];
        if hooks.iter().all(|hook| hook.is_empty()) {
            return Ok(());
        }
        for hook in hooks {
            let mut event = ModelEvent::new(
                ModelValue::Other {
                    table: table.to_owned(),
                    value: value.clone(),
                },
                action,
            );
            event.app = self.handle();
            hook.trigger_tagged(table, &mut event).await?;
        }
        Ok(())
    }

    /// Fires the generic-model after-success slot as a PocketBase chain.
    ///
    /// The terminal default is a no-op, so a handler that returns without
    /// `next()` only skips the later success handlers; a handler error is
    /// logged only (the write is already committed).
    async fn trigger_other_model_success(
        &self,
        tags: &[&str],
        value: &serde_json::Value,
        action: ModelAction,
    ) {
        let hook = self.other_model_success_hook(action);
        if hook.is_empty() {
            return;
        }
        let mut value = value.clone();
        let _ = self
            .trigger_other_model_chain(hook, action, tags, &mut value, "after-success", |_value| {
                Box::pin(async { Ok(()) })
            })
            .await;
    }

    async fn trigger_other_model_error(
        &self,
        tags: &[&str],
        value: &serde_json::Value,
        action: ModelAction,
        message: String,
    ) {
        let hook = self.other_model_error_hook(action);
        if hook.is_empty() {
            return;
        }
        let table = tags.first().copied().unwrap_or_default().to_owned();
        let mut event = ModelErrorEvent::new(
            ModelValue::Other {
                table: table.clone(),
                value: value.clone(),
            },
            action,
            message,
        );
        event.app = self.handle();
        if let Err(error) = hook.trigger_tagged_any(tags, &mut event).await {
            tracing::warn!(%error, table = %table, "other model error hook failed");
        }
    }

    /// Time when the app object was created.
    #[must_use]
    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }

    /// Current uptime in seconds.
    #[must_use]
    pub fn uptime_seconds(&self) -> i64 {
        (Utc::now() - self.started_at).num_seconds().max(0)
    }

    /// Returns a bootstrap error for code paths that require a plugin.
    pub fn unsupported(feature: &'static str) -> Error {
        Error::NotImplemented(feature)
    }
}

/// Builds the storage backend selected by `settings.s3`.
///
/// Mirrors PocketBase's `NewFilesystem`: S3 when enabled (validating the S3
/// configuration eagerly, exactly like `s3blob.New`), local otherwise.
fn build_storage(config: &Config, settings: &Settings) -> Result<Storage> {
    if !settings.s3.enabled {
        return Ok(Storage::local(&config.data_dir)?);
    }
    let store = S3ObjectStore::new(files_s3_config(&settings.s3))?;
    Ok(Storage::with_object_store(Arc::new(store)))
}

/// Maps the PocketBase settings shape onto the files-crate S3 configuration.
///
/// The connection fields are trimmed the same way `settings_test` does before
/// building an S3 client; the secret is kept verbatim.
fn files_s3_config(config: &S3Config) -> ferrobase_files::S3Config {
    ferrobase_files::S3Config {
        bucket: config.bucket.trim().to_owned(),
        region: config.region.trim().to_owned(),
        endpoint: config.endpoint.trim().to_owned(),
        access_key: config.access_key.trim().to_owned(),
        secret_key: config.secret.clone(),
        force_path_style: config.force_path_style,
    }
}

// ---------------------------------------------------------------------------
// App-aware migrations (PocketBase's `core.AppMigrations`)
// ---------------------------------------------------------------------------

/// The future an [`AppMigration`] step returns.
///
/// The step owns the transaction-bound app it received, so the boxed future is
/// `'static` and a migration can be written as a plain `fn`:
///
/// ```ignore
/// fn up(app: Arc<App>) -> AppMigrationFuture {
///     Box::pin(async move { /* collection/record/aux work */ })
/// }
/// ```
pub type AppMigrationFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// One direction of an [`AppMigration`].
pub type AppMigrationFn = fn(Arc<App>) -> AppMigrationFuture;

/// A migration whose body runs against the transaction-bound app.
///
/// PocketBase's `core.Migration` (`m.Register(func(app core.App) error, ...)`
/// in `plugins/migratecmd`): the body receives an app whose database calls join
/// the migration's transaction, so it can use the collection/record API and the
/// auxiliary database instead of raw SQL. Ferrobase's compile-time SQL form
/// ([`ferrobase_db::Migration`]) stays; this is the app-aware form, registered
/// through [`AppMigrations`].
///
/// The `file` name is recorded verbatim in `_migrations` and is the identity
/// used for skipping, exactly like the SQL form.
#[derive(Clone, Copy)]
pub struct AppMigration {
    /// File name recorded in `_migrations` (e.g. `1796034486_add_widgets.go`).
    pub file: &'static str,
    /// Forward migration.
    pub up: AppMigrationFn,
    /// Reverse migration.
    pub down: AppMigrationFn,
}

impl std::fmt::Debug for AppMigration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppMigration")
            .field("file", &self.file)
            .finish()
    }
}

/// Current Unix time in microseconds, the unit `_migrations.applied` stores.
///
/// PocketBase uses `time.Now().UnixMicro()`, so a Ferrobase-applied migration
/// keeps the same ordering semantics and stays byte-compatible.
fn now_unix_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Registry of [`AppMigration`]s, PocketBase's `core.AppMigrations`.
///
/// Applies migrations in registration order and records each one in the same
/// `_migrations` table the SQL runner uses, so the two forms share one history.
///
/// # Transaction semantics
///
/// Ferrobase keeps its "one transaction per migration" rule; PocketBase wraps
/// the whole run. Each migration body runs inside
/// [`App::aux_transaction_scoped`] (PocketBase's `AuxRunInTransaction`) wrapping
/// [`App::transaction_scoped`] (PocketBase's `RunInTransaction`), so a step can
/// write to `data.db` and to `auxiliary.db` and both commits follow the step's
/// result. The routing table is keyed by database (see
/// [`ferrobase_db::TransactionScope::run`]), which is what keeps an
/// `app.aux_db()` write off the data connection while both transactions are
/// open.
#[derive(Default)]
pub struct AppMigrations {
    migrations: Vec<AppMigration>,
}

impl AppMigrations {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a migration. Duplicate file names are ignored.
    pub fn register(&mut self, migration: AppMigration) {
        if self
            .migrations
            .iter()
            .any(|existing| existing.file == migration.file)
        {
            return;
        }
        self.migrations.push(migration);
    }

    /// Registered migrations, in order.
    #[must_use]
    pub fn migrations(&self) -> &[AppMigration] {
        &self.migrations
    }

    /// Returns `true` when nothing is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.migrations.is_empty()
    }

    /// Returns the applied migration file names.
    pub async fn applied(&self, app: &App) -> Result<Vec<String>> {
        app.db()
            .with_conn(|conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT file FROM {} ORDER BY applied, file",
                    ferrobase_db::MIGRATIONS_TABLE
                ))?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                rows.collect()
            })
            .await
            .map_err(Error::Db)
    }

    /// Applies every pending migration and returns the names applied by this
    /// call.
    ///
    /// A failing migration rolls back its data and auxiliary transactions and
    /// its `_migrations` row; migrations committed by earlier iterations stay
    /// applied.
    pub async fn up(&self, app: &Arc<App>) -> Result<Vec<String>> {
        let mut applied_names = Vec::new();
        for migration in &self.migrations {
            let aux_scope = app.aux_db().begin_transaction_scope().await?;
            let outcome = aux_scope.run(Self::apply_one(app, *migration)).await;
            match outcome {
                Ok(true) => {
                    aux_scope.commit()?;
                    applied_names.push(migration.file.to_owned());
                }
                Ok(false) => {
                    // Already applied: nothing was written, release the
                    // transaction without touching either database.
                    aux_scope.rollback()?;
                }
                Err(error) => {
                    let _ = aux_scope.rollback();
                    return Err(error);
                }
            }
        }
        Ok(applied_names)
    }

    /// Runs one migration's `up` inside a data transaction and records it.
    ///
    /// Returns `false` when the migration was already applied (the history
    /// lookup happens inside the transaction so two concurrent runners apply it
    /// exactly once).
    async fn apply_one(app: &Arc<App>, migration: AppMigration) -> Result<bool> {
        let file = migration.file;
        app.transaction_scoped(
            |tx_app| async move {
                let exists: Option<i64> = tx_app
                    .db()
                    .with_conn(|conn| {
                        conn.query_row(
                            &format!(
                                "SELECT applied FROM {} WHERE file = ?1",
                                ferrobase_db::MIGRATIONS_TABLE
                            ),
                            [file],
                            |row| row.get(0),
                        )
                        .optional()
                    })
                    .await?;
                if exists.is_some() {
                    return Ok(false);
                }

                (migration.up)(Arc::clone(&tx_app)).await?;
                let now = now_unix_micros();
                tx_app
                    .db()
                    .with_write(|conn| {
                        conn.execute(
                            &format!(
                                "INSERT INTO {} (file, applied) VALUES (?1, ?2)",
                                ferrobase_db::MIGRATIONS_TABLE
                            ),
                            rusqlite::params![file, now],
                        )
                    })
                    .await?;
                Ok(true)
            },
            Error::Db,
        )
        .await
    }

    /// Reverts the last `steps` applied migrations (reverse registration order).
    pub async fn down(&self, app: &Arc<App>, steps: usize) -> Result<Vec<String>> {
        if steps == 0 {
            return Ok(Vec::new());
        }

        let applied = self.applied(app).await?;
        let mut reverted = Vec::new();

        for migration in self.migrations.iter().rev() {
            if reverted.len() >= steps {
                break;
            }
            if !applied.iter().any(|file| file == migration.file) {
                continue;
            }

            let aux_scope = app.aux_db().begin_transaction_scope().await?;
            let outcome = aux_scope.run(Self::revert_one(app, *migration)).await;
            match outcome {
                Ok(()) => {
                    aux_scope.commit()?;
                    reverted.push(migration.file.to_owned());
                }
                Err(error) => {
                    let _ = aux_scope.rollback();
                    return Err(error);
                }
            }
        }

        Ok(reverted)
    }

    /// Runs one migration's `down` inside a data transaction and clears its
    /// history row.
    async fn revert_one(app: &Arc<App>, migration: AppMigration) -> Result<()> {
        let file = migration.file;
        app.transaction_scoped(
            |tx_app| async move {
                (migration.down)(Arc::clone(&tx_app)).await?;
                tx_app
                    .db()
                    .with_write(|conn| {
                        conn.execute(
                            &format!(
                                "DELETE FROM {} WHERE file = ?1",
                                ferrobase_db::MIGRATIONS_TABLE
                            ),
                            [file],
                        )
                    })
                    .await?;
                Ok(())
            },
            Error::Db,
        )
        .await
    }

    /// Returns the registered but unapplied file names.
    pub async fn pending(&self, app: &App) -> Result<Vec<String>> {
        let applied: std::collections::HashSet<String> =
            self.applied(app).await?.into_iter().collect();
        Ok(self
            .migrations
            .iter()
            .filter(|migration| !applied.contains(migration.file))
            .map(|migration| migration.file.to_owned())
            .collect())
    }
}

impl App {
    /// Runs `f` with an app view bound to one **auxiliary** database
    /// transaction.
    ///
    /// PocketBase's `AuxRunInTransaction` (`core/db_tx.go`): the transaction is
    /// opened on `auxiliary.db`, `f` receives the transaction-bound view, and
    /// the unit of work commits when `f` succeeds or rolls back when it returns
    /// `Err`. A write through `app.aux_db()` joins the transaction; a write
    /// through `app.db()` stays on `data.db`, which is what allows
    /// [`AppMigrations`] to nest a data transaction inside it.
    ///
    /// `map_db_error` converts a failed `BEGIN`/`COMMIT` into the caller's error
    /// type, like [`App::transaction_scoped`].
    pub async fn aux_transaction_scoped<T, E, F, Fut, M>(
        &self,
        f: F,
        map_db_error: M,
    ) -> std::result::Result<T, E>
    where
        F: FnOnce(Arc<App>) -> Fut,
        Fut: Future<Output = std::result::Result<T, E>>,
        M: Fn(ferrobase_db::Error) -> E,
    {
        // Already inside an auxiliary transaction (or a task-local scope the
        // app does not own): run `f` inside it and let the owner decide
        // commit/rollback. The routing is per database, so a data transaction
        // opened in between does not count here.
        if self.aux_db().in_transaction_scope() {
            return f(self.scoped_with(Arc::new(AppTransaction::ambient()))).await;
        }

        let scope = {
            let mut attempt = 0;
            loop {
                match self.aux_db().begin_transaction_scope().await {
                    Ok(scope) => break Arc::new(scope),
                    Err(error) => {
                        if error.is_lock_error() && attempt < ferrobase_db::LOCK_RETRY_MAX_ATTEMPTS
                        {
                            attempt += 1;
                            tokio::time::sleep(ferrobase_db::lock_retry_delay(attempt)).await;
                            continue;
                        }
                        return Err(map_db_error(error));
                    }
                }
            }
        };

        let tx = Arc::new(AppTransaction::owned(Arc::clone(&scope)));
        let scoped = self.scoped_with(Arc::clone(&tx));
        let result = scope.run(f(Arc::clone(&scoped))).await;
        match result {
            Ok(value) => match scope.commit() {
                Ok(()) => {
                    tx.finish();
                    tx.run_completions(TransactionOutcome::Committed).await;
                    Ok(value)
                }
                Err(error) => {
                    tx.finish();
                    tx.run_completions(TransactionOutcome::RolledBack).await;
                    Err(map_db_error(error))
                }
            },
            Err(error) => {
                let _ = scope.rollback();
                tx.finish();
                tx.run_completions(TransactionOutcome::RolledBack).await;
                Err(error)
            }
        }
    }

    /// Reports whether `name` is a table or view in `auxiliary.db`.
    ///
    /// PocketBase's `AuxHasTable` (`core/db.go`): migrations use it to decide
    /// whether an auxiliary table has to be created
    /// (`core/alerts/migrations.go`).
    pub async fn aux_table_exists(&self, name: &str) -> Result<bool> {
        self.aux_db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT 1 FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?1",
                    [name],
                    |_| Ok(()),
                )
                .optional()
                .map(|row| row.is_some())
            })
            .await
            .map_err(Error::Db)
    }

    /// Runs PocketBase's `OnBackupCreate` pre-create phase and returns the
    /// resulting `e.Exclude` list.
    ///
    /// The event starts with PocketBase's default excludes
    /// ([`BackupEvent::default_create_excludes`]); every bound
    /// [`AppHooks::on_backup_create`] handler can append its own entries (the
    /// PITR extension adds its directories this way) and the returned list is
    /// what an archive creation must pass to
    /// [`ferrobase_jobs::backup::BackupManager::with_excludes`].
    ///
    /// PocketBase fires the hook once, *before* zipping, with the archive
    /// creation as the chain's default handler. Ferrobase's archive creation
    /// lives in the API/`crate::App::create_backup` layer, so this method
    /// exposes the pre-create half; `create_backup` calls it itself and
    /// [`App::trigger_backup_create`] still fires the post-store half.
    pub async fn backup_create_excludes(&self, name: &str) -> Vec<String> {
        let mut event = BackupEvent::new(name, BackupAction::Create);
        event.app = self.handle();
        if let Err(error) = self.hooks.on_backup_create.trigger(&mut event).await {
            tracing::warn!(backup = %name, %error, "backup create hook failed");
        }
        event.exclude
    }

    /// Creates a backup archive with PocketBase's `CreateBackup` semantics.
    ///
    /// Ports the parts the API endpoint owns in Go: the event (and its
    /// `e.Exclude` list) is resolved **before** the archive is written, both
    /// databases are snapshotted with `VACUUM INTO` on the pooled connections,
    /// and the archive is stored in the configured backups filesystem. A
    /// handler that appends to `e.Exclude` therefore changes the archive
    /// content.
    pub async fn create_backup(
        &self,
        name: Option<&str>,
    ) -> Result<ferrobase_jobs::backup::BackupFileInfo> {
        let excludes = self.backup_create_excludes(name.unwrap_or_default()).await;
        let settings = self.settings();
        let manager = crate::backup::backups_manager(&self.config.data_dir, &settings)?
            .with_excludes(excludes)
            .with_activity(self.backups.activity().clone());
        let aux = self.aux_db().acquire_conn().await?;
        let name = name.map(str::to_owned);
        // `create_with_snapshot` runs `VACUUM INTO` on both connections, so it
        // has to run inside the unbounded pooled read (no per-query deadline,
        // exactly like the API create endpoint).
        let outcome = self
            .db()
            .with_conn_unbounded(move |conn| {
                Ok(manager.create_with_snapshot(name.as_deref(), conn, Some(&aux)))
            })
            .await?;
        outcome.map_err(Error::Jobs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::async_hooks::ChainEvent;
    use crate::config::Config;
    use ferrobase_jobs::mailer::{MailAddress, MemoryMailer};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingPlugin {
        calls: Arc<AtomicUsize>,
    }

    impl Plugin for CountingPlugin {
        fn name(&self) -> &'static str {
            "counting"
        }

        fn register(&self, _app: &mut App) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn bootstrap_creates_data_dir_and_runs_plugins_once() {
        let dir = std::env::temp_dir().join(format!("ferrobase-core-test-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);

        let calls = Arc::new(AtomicUsize::new(0));
        let mut app = App::new(config);
        app.use_plugin(CountingPlugin {
            calls: Arc::clone(&calls),
        });

        app.bootstrap().await.expect("bootstrap");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(dir.join("data.db").exists());
        // PocketBase's notify watcher creates this on every bootstrap; the
        // directory is part of the observable fresh data dir and `serve` then
        // starts watching it.
        assert!(
            dir.join(ferrobase_jobs::backup::NOTIFY_DIR_NAME).is_dir(),
            "bootstrap must create the .notify directory"
        );
        let db = app.try_db().expect("bootstrapped database");
        assert_eq!(db.busy_timeout(), ferrobase_db::DEFAULT_BUSY_TIMEOUT);
        assert_eq!(db.query_timeout(), Some(app.config().query_timeout));
        assert_eq!(app.aux_db().read_pool_size(), 20);
        assert_eq!(
            app.aux_db().busy_timeout(),
            ferrobase_db::DEFAULT_BUSY_TIMEOUT
        );
        assert!(dir.join("auxiliary.db").exists());
        assert_eq!(app.settings().meta.app_name, "Acme");
        assert_eq!(app.collections().len(), 6);
        assert!(app.collection("_superusers").is_some());

        // Mail transport follows settings (sendmail is Go's disabled fallback)
        // and can be overridden for tests.
        assert_eq!(app.mailer().name(), "sendmail");
        app.set_mailer_override(Arc::new(MemoryMailer::new()));
        assert_eq!(app.mailer().name(), "memory");
        app.clear_mailer_override();

        let mut settings = app.settings().as_ref().clone();
        settings.smtp.enabled = true;
        app.save_settings(settings).await.expect("save settings");
        assert_eq!(app.mailer().name(), "smtp");

        app.shutdown();
        assert!(app.try_db().is_none());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn files_s3_config_maps_the_settings_shape() {
        let settings = crate::settings::S3Config {
            enabled: true,
            bucket: " bucket ".to_owned(),
            region: " us-east-1 ".to_owned(),
            endpoint: " http://127.0.0.1:9000 ".to_owned(),
            access_key: " key ".to_owned(),
            secret: " secret ".to_owned(),
            force_path_style: true,
        };

        let config = files_s3_config(&settings);
        assert_eq!(config.bucket, "bucket");
        assert_eq!(config.region, "us-east-1");
        assert_eq!(config.endpoint, "http://127.0.0.1:9000");
        assert_eq!(config.access_key, "key");
        assert_eq!(config.secret_key, " secret ", "the secret is not trimmed");
        assert!(config.force_path_style);
    }

    #[tokio::test]
    async fn storage_follows_settings_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-core-storage-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");

        // Local storage is the default and is reused within one snapshot.
        let first = app.storage().expect("local storage");
        let second = app.storage().expect("cached local storage");
        assert!(Arc::ptr_eq(&first, &second));
        let stored = first
            .save(
                "c1",
                "r1",
                ferrobase_files::Upload::new(b"hello".to_vec(), "a.txt"),
                &ferrobase_files::SaveOptions::default(),
            )
            .expect("save through local storage");
        assert!(
            dir.join("storage")
                .join("c1")
                .join("r1")
                .join(&stored.name)
                .is_file(),
            "local storage must write below <data_dir>/storage"
        );

        // Every save publishes a new settings snapshot and replaces the cache.
        app.save_settings(app.settings().as_ref().clone())
            .await
            .expect("save settings");
        let after_save = app.storage().expect("storage after save");
        assert!(!Arc::ptr_eq(&second, &after_save));

        // Enabling S3 swaps the backend without any network round trip.
        let mut settings = app.settings().as_ref().clone();
        settings.s3 = crate::settings::S3Config {
            enabled: true,
            bucket: "bucket".to_owned(),
            region: "us-east-1".to_owned(),
            endpoint: "http://127.0.0.1:1".to_owned(),
            access_key: "key".to_owned(),
            secret: "secret".to_owned(),
            force_path_style: true,
        };
        app.save_settings(settings).await.expect("enable s3");
        let s3_storage = app.storage().expect("s3 storage");
        assert!(!Arc::ptr_eq(&after_save, &s3_storage));

        // Disabling S3 falls back to local storage through the async facade.
        let mut settings = app.settings().as_ref().clone();
        settings.s3.enabled = false;
        app.save_settings(settings).await.expect("disable s3");
        let async_storage = app.async_storage().expect("async local storage");
        let stored = async_storage
            .save(
                "c2".to_owned(),
                "r2".to_owned(),
                ferrobase_files::Upload::new(b"world".to_vec(), "b.txt"),
                ferrobase_files::SaveOptions::default(),
            )
            .await
            .expect("save through async storage");
        assert!(
            dir.join("storage")
                .join("c2")
                .join("r2")
                .join(&stored.name)
                .is_file(),
            "disabling S3 must go back to local storage"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    // ---------------------------------------------------------------
    // Log retention is applied when settings change (Go's
    // `__pbAppLoggerOnSettingsReload__` hook).
    // ---------------------------------------------------------------

    async fn retention_app(label: &str) -> (App, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-core-retention-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            label
        ));
        let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();
        (app, dir)
    }

    fn seed_log(
        app: &App,
        level: ferrobase_jobs::logs::LogLevel,
        message: &str,
        created: DateTime<Utc>,
    ) {
        let path = app.config().data_dir.join("auxiliary.db");
        let connection = rusqlite::Connection::open(path).unwrap();
        let store = LogStore::new(&connection);
        store.ensure_schema().unwrap();
        let entry = ferrobase_jobs::logs::LogEntry::new(level, message).with_created(created);
        store.insert(&entry).unwrap();
    }

    fn log_messages(app: &App) -> Vec<String> {
        let path = app.config().data_dir.join("auxiliary.db");
        let connection = rusqlite::Connection::open(path).unwrap();
        let store = LogStore::new(&connection);
        store
            .list(&ferrobase_jobs::logs::LogQuery::default())
            .unwrap()
            .into_iter()
            .map(|entry| entry.message)
            .collect()
    }

    #[tokio::test]
    async fn saving_settings_purges_logs_outside_the_new_retention() {
        use ferrobase_jobs::logs::LogLevel;

        let (app, dir) = retention_app("purge").await;
        let now = Utc::now();
        seed_log(
            &app,
            LogLevel::Info,
            "old info",
            now - chrono::Duration::days(10),
        );
        seed_log(
            &app,
            LogLevel::Error,
            "old error",
            now - chrono::Duration::days(10),
        );
        seed_log(&app, LogLevel::Info, "recent info", now);
        seed_log(&app, LogLevel::Warn, "recent warn", now);
        assert_eq!(log_messages(&app).len(), 4);

        let mut settings = app.settings().as_ref().clone();
        settings.logs.max_days = 5;
        settings.logs.min_level = i64::from(LogLevel::Warn.as_i32());
        app.save_settings(settings).await.unwrap();

        // `created <= now-5d OR level < 4` leaves only the recent warning.
        assert_eq!(log_messages(&app), vec!["recent warn"]);

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn max_days_zero_purges_every_log_and_vacuums() {
        use ferrobase_jobs::logs::LogLevel;

        let (app, dir) = retention_app("vacuum").await;
        let now = Utc::now();
        for index in 0..25 {
            seed_log(&app, LogLevel::Error, &format!("row {index}"), now);
        }

        let mut settings = app.settings().as_ref().clone();
        settings.logs.max_days = 0;
        app.save_settings(settings).await.unwrap();

        assert!(log_messages(&app).is_empty());
        let path = app.config().data_dir.join("auxiliary.db");
        let connection = rusqlite::Connection::open(path).unwrap();
        let freelist: i64 = connection
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .unwrap();
        assert_eq!(freelist, 0, "VACUUM should release the deleted pages");

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn failed_settings_save_does_not_purge_logs() {
        use ferrobase_jobs::logs::LogLevel;

        let (app, dir) = retention_app("no-purge").await;
        let now = Utc::now();
        seed_log(
            &app,
            LogLevel::Info,
            "old info",
            now - chrono::Duration::days(30),
        );

        let mut settings = app.settings().as_ref().clone();
        settings.logs.max_days = -1; // invalid: Min(0)
        assert!(app.save_settings(settings).await.is_err());
        assert_eq!(log_messages(&app), vec!["old info"]);

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    // ---------------------------------------------------------------
    // Lifecycle: terminate / clear_bootstrap hook order and idempotency.
    // ---------------------------------------------------------------

    fn lifecycle_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-core-lifecycle-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            label
        ))
    }

    fn count_terminate_hook(app: &mut App) -> Arc<AtomicUsize> {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        app.hooks_mut().on_terminate.bind(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        calls
    }

    fn count_clear_hook(app: &mut App) -> Arc<AtomicUsize> {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        app.hooks_mut().on_bootstrap_clear.bind(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        calls
    }

    #[tokio::test]
    async fn terminate_fires_terminate_then_bootstrap_clear_exactly_once() {
        let dir = lifecycle_dir("terminate");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        let terminate_calls = count_terminate_hook(&mut app);
        let clear_calls = count_clear_hook(&mut app);

        app.bootstrap().await.expect("bootstrap");
        assert!(app.is_bootstrapped());
        assert_eq!(
            clear_calls.load(Ordering::SeqCst),
            0,
            "the initial bootstrap must not fire bootstrap_clear"
        );

        // An extra Arc is exactly what made the old `Arc::try_unwrap` gate skip
        // `App::shutdown`; `terminate(&self)` must not care.
        let app = Arc::new(app);
        let extra_holder = Arc::clone(&app);
        app.terminate().await;
        app.clear_bootstrap().await; // serve calls it explicitly; idempotent
        app.terminate().await; // repeated terminate is a no-op

        assert_eq!(terminate_calls.load(Ordering::SeqCst), 1);
        assert_eq!(clear_calls.load(Ordering::SeqCst), 1);
        assert!(!app.is_bootstrapped());
        assert!(
            app.try_db()
                .expect("handle is kept until drop")
                .is_closed()
                .await,
            "terminate must quiesce the data.db handle"
        );
        assert!(
            app.aux_db().is_closed().await,
            "terminate must quiesce the auxiliary.db handle"
        );

        drop(extra_holder);
        drop(app);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn clear_bootstrap_fires_bootstrap_clear_and_is_idempotent() {
        let dir = lifecycle_dir("clear");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        let terminate_calls = count_terminate_hook(&mut app);
        let clear_calls = count_clear_hook(&mut app);
        app.bootstrap().await.expect("bootstrap");

        app.clear_bootstrap().await;
        app.clear_bootstrap().await;

        assert_eq!(clear_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            terminate_calls.load(Ordering::SeqCst),
            0,
            "clear_bootstrap must never fire on_terminate"
        );
        assert!(!app.is_bootstrapped());

        app.shutdown();
        assert_eq!(
            clear_calls.load(Ordering::SeqCst),
            1,
            "shutdown after an async clear must not fire the clear hook again"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn re_bootstrap_fires_bootstrap_clear_not_terminate() {
        let dir = lifecycle_dir("rebootstrap");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        let terminate_calls = count_terminate_hook(&mut app);
        let clear_calls = count_clear_hook(&mut app);

        app.bootstrap().await.expect("first bootstrap");
        app.bootstrap().await.expect("second bootstrap");

        assert_eq!(
            terminate_calls.load(Ordering::SeqCst),
            0,
            "re-bootstrap must not run the terminate sequence"
        );
        assert_eq!(
            clear_calls.load(Ordering::SeqCst),
            1,
            "re-bootstrap must clear the previous bootstrap state"
        );
        assert!(app.is_bootstrapped());
        assert!(!app.try_db().expect("re-bootstrapped db").is_closed().await);

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn settings_reload_hook_sees_the_published_snapshot_once_per_trigger() {
        use std::sync::Mutex;

        let dir = lifecycle_dir("settings-hook");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));

        type Seen = Arc<Mutex<Vec<(SettingsReloadSource, String, String)>>>;
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        app.hooks_mut().on_settings_reload.bind(move |event| {
            let recorded = Arc::clone(&recorded);
            let source = event.source;
            let old_name = event.old.meta.app_name.clone();
            let new_name = event.new.meta.app_name.clone();
            Box::pin(async move {
                recorded.lock().unwrap().push((source, old_name, new_name));
                Ok(())
            })
        });

        // PocketBase's bootstrap calls `ReloadSettings`, so the initial load
        // fires `OnSettingsReload` exactly once.
        app.bootstrap().await.expect("bootstrap");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "bootstrap must fire one settings reload");
            assert_eq!(seen[0].0, SettingsReloadSource::Bootstrap);
            assert_eq!(seen[0].2, app.settings().meta.app_name);
        }

        let mut settings = app.settings().as_ref().clone();
        settings.meta.app_name = "HookApp".to_owned();
        app.save_settings(settings).await.expect("save settings");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2, "save must fire exactly one reload");
            assert_eq!(seen[1].0, SettingsReloadSource::Save);
            assert_eq!(seen[1].1, "Acme", "old snapshot is the pre-save one");
            assert_eq!(
                seen[1].2, "HookApp",
                "the hook must observe the newly published settings"
            );
            assert_eq!(seen[1].2, app.settings().meta.app_name);
        }

        app.reload_settings().await.expect("reload settings");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 3, "reload must fire exactly one reload");
            assert_eq!(seen[2].0, SettingsReloadSource::Reload);
            assert_eq!(seen[2].2, "HookApp");
        }

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn collection_hooks_fire_for_create_update_and_delete() {
        let dir = lifecycle_dir("collection-hooks");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));

        type Seen = Arc<Mutex<Vec<&'static str>>>;
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));

        // Every recorder continues the chain (`event.next()`), so the model
        // slots let the save body run; the collection lifecycle slots are
        // observe-only, where `next()` is a no-op.
        macro_rules! record_hook {
            ($hook:ident, $phase:expr) => {{
                let seen = Arc::clone(&seen);
                app.hooks_mut().$hook.bind(move |event| {
                    let seen = Arc::clone(&seen);
                    Box::pin(async move {
                        seen.lock().unwrap().push($phase);
                        event.next().await
                    })
                });
            }};
        }

        record_hook!(on_collection_validate, "collection-validate");
        record_hook!(on_model_validate, "model-validate");
        record_hook!(on_collection_create, "collection-create");
        record_hook!(on_model_create, "model-create");
        record_hook!(on_model_create_execute, "model-create-execute");
        record_hook!(on_collection_create_execute, "collection-create-execute");
        record_hook!(
            on_collection_after_create_success,
            "collection-create-success"
        );
        record_hook!(on_model_after_create_success, "model-create-success");
        record_hook!(on_collection_update, "collection-update");
        record_hook!(on_model_update, "model-update");
        record_hook!(on_model_update_execute, "model-update-execute");
        record_hook!(on_collection_update_execute, "collection-update-execute");
        record_hook!(
            on_collection_after_update_success,
            "collection-update-success"
        );
        record_hook!(on_model_after_update_success, "model-update-success");
        record_hook!(on_collection_delete, "collection-delete");
        record_hook!(on_model_delete, "model-delete");
        record_hook!(on_model_delete_execute, "model-delete-execute");
        record_hook!(on_collection_delete_execute, "collection-delete-execute");
        record_hook!(
            on_collection_after_delete_success,
            "collection-delete-success"
        );
        record_hook!(on_model_after_delete_success, "model-delete-success");

        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("hook_posts");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("create collection");
        assert!(!collection.id.is_empty());
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "collection-create",
                "model-create",
                "collection-validate",
                "model-validate",
                "model-create-execute",
                "collection-create-execute",
                "collection-create-success",
                "model-create-success",
            ],
            "create must follow PocketBase's before -> validate -> execute order"
        );

        seen.lock().unwrap().clear();
        let old = collection.clone();
        collection.add_field(Field::text("body"));
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("update collection");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "collection-update",
                "model-update",
                "collection-validate",
                "model-validate",
                "model-update-execute",
                "collection-update-execute",
                "collection-update-success",
                "model-update-success",
            ]
        );

        seen.lock().unwrap().clear();
        app.delete_collection(&collection)
            .await
            .expect("delete collection");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "collection-delete",
                "model-delete",
                "model-delete-execute",
                "collection-delete-execute",
                "collection-delete-success",
                "model-delete-success",
            ]
        );
        assert!(app.collection("hook_posts").is_none());

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn collection_hooks_match_id_and_name_tags() {
        let dir = lifecycle_dir("collection-tags");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("tagged_posts");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("create collection");
        let id = collection.id.clone();

        type Seen = Arc<Mutex<Vec<&'static str>>>;
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        for (tag, label) in [
            (id.clone(), "id"),
            ("tagged_posts".to_owned(), "name"),
            ("other".to_owned(), "other"),
        ] {
            let seen = Arc::clone(&seen);
            app.hooks_mut()
                .on_collection_update
                .bind_tagged(tag, 0, move |_event| {
                    let seen = Arc::clone(&seen);
                    Box::pin(async move {
                        seen.lock().unwrap().push(label);
                        Ok(())
                    })
                });
        }

        let old = collection.clone();
        collection.add_field(Field::text("body"));
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("update collection");
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["id", "name"],
            "a collection hook must match both its id and its name tag"
        );

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn collection_validate_hook_error_aborts_the_save() {
        let dir = lifecycle_dir("collection-validate-abort");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        app.hooks_mut()
            .on_collection_validate
            .bind(|_event| Box::pin(async { Err(Error::Hook("blocked by validate".to_owned())) }));
        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("blocked_posts");
        collection.add_field(Field::text("title"));
        let error = app
            .save_collection(&mut collection, None)
            .await
            .expect_err("validate hook must abort");
        assert!(
            matches!(error, Error::Hook(ref message) if message == "blocked by validate"),
            "unexpected error: {error:?}"
        );
        assert!(app.collection("blocked_posts").is_none());

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn collection_validate_hook_mutation_reaches_the_write() {
        let dir = lifecycle_dir("collection-validate-mutation");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        app.hooks_mut().on_collection_validate.bind(|event| {
            event
                .collection
                .add_field(Field::text("injected_by_validate"));
            Box::pin(async { Ok(()) })
        });
        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("mutated_posts");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("create collection");

        let stored = app.collection("mutated_posts").expect("stored collection");
        assert!(
            stored
                .fields
                .iter()
                .any(|field| field.name == "injected_by_validate"),
            "the validate hook mutation must be what gets persisted"
        );

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn collection_create_execute_hook_error_aborts_before_the_write() {
        let dir = lifecycle_dir("collection-execute-abort");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        app.hooks_mut()
            .on_collection_create_execute
            .bind(|_event| Box::pin(async { Err(Error::Hook("blocked by execute".to_owned())) }));
        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("blocked_posts");
        collection.add_field(Field::text("title"));
        let error = app
            .save_collection(&mut collection, None)
            .await
            .expect_err("execute hook must abort");
        assert!(
            matches!(error, Error::Hook(ref message) if message == "blocked by execute"),
            "unexpected error: {error:?}"
        );
        assert!(app.collection("blocked_posts").is_none());

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn collection_after_success_hook_error_is_returned_after_the_commit() {
        let dir = lifecycle_dir("collection-after-success-error");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        app.hooks_mut()
            .on_collection_after_create_success
            .bind(|_event| Box::pin(async { Err(Error::Hook("after commit failure".to_owned())) }));
        let model_successes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&model_successes);
        app.hooks_mut()
            .on_model_after_create_success
            .bind(move |_event| {
                let counted = Arc::clone(&counted);
                Box::pin(async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            });
        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("committed_posts");
        collection.add_field(Field::text("title"));
        let error = app
            .save_collection(&mut collection, None)
            .await
            .expect_err("after-success hook error must propagate");
        assert!(
            matches!(error, Error::Hook(ref message) if message == "after commit failure"),
            "unexpected error: {error:?}"
        );
        assert!(
            app.collection("committed_posts").is_some(),
            "the write committed before the after-success hook failed"
        );
        assert_eq!(
            model_successes.load(Ordering::SeqCst),
            0,
            "the after-success error must stop the model success chain, like Go"
        );

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A collection save nested in a surrounding transaction defers its
    /// after-success slots to the **outermost** commit (PocketBase's
    /// `txInfo.OnComplete`), and a rollback reports the error slots instead.
    #[tokio::test]
    async fn nested_collection_save_defers_success_to_the_outer_transaction() {
        let dir = lifecycle_dir("collection-nested-commit");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        let collection_successes = Arc::new(AtomicUsize::new(0));
        let model_successes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&collection_successes);
        app.hooks_mut()
            .on_collection_after_create_success
            .bind(move |_event| {
                let counted = Arc::clone(&counted);
                Box::pin(async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            });
        let counted = Arc::clone(&model_successes);
        app.hooks_mut()
            .on_model_after_create_success
            .bind(move |_event| {
                let counted = Arc::clone(&counted);
                Box::pin(async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            });
        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("nested_commit_posts");
        collection.add_field(Field::text("title"));
        let commit_successes = Arc::clone(&collection_successes);
        let commit_models = Arc::clone(&model_successes);
        app.transaction_scoped(
            move |tx_app| async move {
                let mut collection = collection;
                tx_app
                    .save_collection(&mut collection, None)
                    .await
                    .expect("nested collection save");
                assert_eq!(
                    commit_successes.load(Ordering::SeqCst),
                    0,
                    "the collection success slot must wait for the outer commit"
                );
                assert_eq!(
                    commit_models.load(Ordering::SeqCst),
                    0,
                    "the model success slot must wait for the outer commit"
                );
                Ok::<_, Error>(())
            },
            Error::Db,
        )
        .await
        .expect("outer transaction commits");

        assert_eq!(
            collection_successes.load(Ordering::SeqCst),
            1,
            "the collection success slot fires once after the outer commit"
        );
        assert_eq!(
            model_successes.load(Ordering::SeqCst),
            1,
            "the model success slot fires once after the outer commit"
        );
        assert!(
            app.collection("nested_commit_posts").is_some(),
            "the committed collection is visible"
        );

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A nested collection save whose surrounding transaction rolls back fires
    /// the collection/model after-error slots instead of the success ones.
    #[tokio::test]
    async fn nested_collection_save_rollback_fires_the_error_slots() {
        let dir = lifecycle_dir("collection-nested-rollback");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        let collection_successes = Arc::new(AtomicUsize::new(0));
        let collection_errors = Arc::new(AtomicUsize::new(0));
        let model_errors = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&collection_successes);
        app.hooks_mut()
            .on_collection_after_create_success
            .bind(move |_event| {
                let counted = Arc::clone(&counted);
                Box::pin(async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            });
        let counted = Arc::clone(&collection_errors);
        app.hooks_mut()
            .on_collection_after_create_error
            .bind(move |_event| {
                let counted = Arc::clone(&counted);
                Box::pin(async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            });
        let counted = Arc::clone(&model_errors);
        app.hooks_mut()
            .on_model_after_create_error
            .bind(move |_event| {
                let counted = Arc::clone(&counted);
                Box::pin(async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            });
        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("nested_rollback_posts");
        collection.add_field(Field::text("title"));
        let result = app
            .transaction_scoped(
                move |tx_app| async move {
                    let mut collection = collection;
                    tx_app
                        .save_collection(&mut collection, None)
                        .await
                        .expect("nested collection save");
                    Err::<(), Error>(Error::Hook("forced rollback".to_owned()))
                },
                Error::Db,
            )
            .await;
        assert!(result.is_err(), "the outer transaction rolls back");

        assert_eq!(
            collection_successes.load(Ordering::SeqCst),
            0,
            "a rolled-back collection save fires no success slot"
        );
        assert_eq!(
            collection_errors.load(Ordering::SeqCst),
            1,
            "the collection error slot reports the rollback once"
        );
        assert_eq!(
            model_errors.load(Ordering::SeqCst),
            1,
            "the model error slot reports the rollback once"
        );
        let table_exists: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'nested_rollback_posts'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("sqlite_master probe");
        assert_eq!(table_exists, 0, "the rolled-back table must be gone");

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn collection_delete_after_success_hook_error_is_returned_after_the_commit() {
        let dir = lifecycle_dir("collection-delete-after-success-error");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("deleted_posts");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("create collection");

        app.hooks_mut()
            .on_collection_after_delete_success
            .bind(|_event| Box::pin(async { Err(Error::Hook("after delete failure".to_owned())) }));
        let error = app
            .delete_collection(&collection)
            .await
            .expect_err("after-success hook error must propagate");
        assert!(
            matches!(error, Error::Hook(ref message) if message == "after delete failure"),
            "unexpected error: {error:?}"
        );
        assert!(
            app.collection("deleted_posts").is_none(),
            "the delete committed before the after-success hook failed"
        );

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn collection_after_error_hook_preserves_the_original_failure() {
        let dir = lifecycle_dir("collection-after-error");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));

        type Messages = Arc<Mutex<Vec<String>>>;
        let messages: Messages = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&messages);
        app.hooks_mut()
            .on_collection_after_create_error
            .bind(move |event| {
                let recorded = Arc::clone(&recorded);
                let message = event.message.clone();
                Box::pin(async move {
                    recorded.lock().unwrap().push(message);
                    // PocketBase joins this error with the original one; the
                    // original must never be replaced by it.
                    Err(Error::Hook("error hook exploded".to_owned()))
                })
            });
        app.hooks_mut()
            .on_collection_create_execute
            .bind(|_event| Box::pin(async { Err(Error::Hook("execute exploded".to_owned())) }));
        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("blocked_posts");
        collection.add_field(Field::text("title"));
        let error = app
            .save_collection(&mut collection, None)
            .await
            .expect_err("execute hook must abort");
        assert!(
            matches!(error, Error::Hook(ref message) if message == "execute exploded"),
            "the original hook error must survive the error hook: {error:?}"
        );
        let observed = messages.lock().unwrap().clone();
        assert_eq!(
            observed.len(),
            1,
            "the after-error hook must fire exactly once"
        );
        assert!(
            observed[0].contains("execute exploded"),
            "unexpected after-error message: {observed:?}"
        );
        assert!(app.collection("blocked_posts").is_none());

        // Persistence failures fire the same slot with the database message.
        messages.lock().unwrap().clear();
        let mut broken = Collection::new_base("broken_posts");
        broken.add_field(Field::text("title"));
        broken
            .indexes
            .push("CREATE UNIQUE INDEX idx_broken ON broken_posts (missing_column)".to_owned());
        let error = app
            .save_collection(&mut broken, None)
            .await
            .expect_err("the invalid index must fail the write");
        let message = error.to_string();
        assert!(
            !matches!(error, Error::Hook(ref message) if message == "error hook exploded"),
            "the error hook must not mask the persistence failure: {error:?}"
        );
        assert_eq!(
            *messages.lock().unwrap(),
            vec![message],
            "the after-error event must carry the original persistence message"
        );
        assert!(app.collection("broken_posts").is_none());

        app.shutdown();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    fn mail_test_app() -> App {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-core-mail-hook-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true))
    }

    fn sample_mail() -> Message {
        Message::new()
            .with_from(("Support", "support@example.com"))
            .with_to("user@example.com")
            .with_subject("Original subject")
            .with_html("<p>Hello</p>")
    }

    #[tokio::test]
    async fn send_mail_fires_the_hook_once_and_sends_the_final_message() {
        let mut app = mail_test_app();
        let mailer = Arc::new(MemoryMailer::new());
        app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);

        type Seen = Arc<Mutex<Vec<(String, Vec<String>)>>>;
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));

        let seen_hook = Arc::clone(&seen);
        let calls_hook = Arc::clone(&calls);
        app.hooks_mut().on_mailer_send.bind(move |event| {
            let seen = Arc::clone(&seen_hook);
            let calls = Arc::clone(&calls_hook);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                seen.lock().unwrap().push((
                    event.message.subject.clone(),
                    event
                        .message
                        .to
                        .iter()
                        .map(|address| address.address.clone())
                        .collect(),
                ));
                // PocketBase lets the handler replace the message.
                event.message = event.message.clone().with_subject("Hooked subject");
                // The transport send is the chain's terminal default.
                event.next().await
            })
        });

        app.send_mail(sample_mail()).await.expect("send mail");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(
                "Original subject".to_owned(),
                vec!["user@example.com".to_owned()]
            )]
        );
        assert_eq!(mailer.count(), 1);
        let sent = mailer.last().expect("sent message");
        assert_eq!(sent.subject, "Hooked subject");
        assert_eq!(sent.to[0].address, "user@example.com");
    }

    #[tokio::test]
    async fn send_mail_hook_error_aborts_before_the_transport_send() {
        let mut app = mail_test_app();
        let mailer = Arc::new(MemoryMailer::new());
        app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);
        app.hooks_mut()
            .on_mailer_send
            .bind(|_| Box::pin(async { Err(crate::hooks::hook_error("blocked by plugin")) }));

        let error = app.send_mail(sample_mail()).await.unwrap_err();
        assert!(
            matches!(error, Error::Hook(ref message) if message == "blocked by plugin"),
            "unexpected error: {error:?}"
        );
        assert_eq!(mailer.count(), 0, "the transport must not run");
    }

    #[tokio::test]
    async fn send_mail_hook_skip_send_leaves_the_transport_untouched() {
        let mut app = mail_test_app();
        let mailer = Arc::new(MemoryMailer::new());
        app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        app.hooks_mut().on_mailer_send.bind(move |event| {
            calls_hook.fetch_add(1, Ordering::SeqCst);
            // `e.Next()` approximation: this handler performed the send itself.
            event.skip_send = true;
            Box::pin(async move { event.next().await })
        });

        app.send_mail(sample_mail())
            .await
            .expect("skip_send still reports success");

        assert_eq!(calls.load(Ordering::SeqCst), 1, "the hook chain still runs");
        assert_eq!(mailer.count(), 0, "skip_send must not reach the transport");
    }

    #[tokio::test]
    async fn send_mail_without_a_hook_keeps_the_plain_fast_path() {
        let app = mail_test_app();
        let mailer = Arc::new(MemoryMailer::new());
        app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);

        assert!(app.hooks().on_mailer_send.is_empty());
        app.send_mail(sample_mail()).await.expect("send mail");
        assert_eq!(mailer.count(), 1);
        assert_eq!(
            mailer.last().expect("sent message").subject,
            "Original subject"
        );
    }

    #[tokio::test]
    async fn send_mail_returning_reports_the_final_message_object() {
        let mut app = mail_test_app();
        let mailer = Arc::new(MemoryMailer::new());
        app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);

        app.hooks_mut().on_mailer_send.bind(|event| {
            Box::pin(async move {
                // The generic hook may redirect the mail (PocketBase's
                // `OnMailerSend` middleware).
                event.message.to = vec![MailAddress::new("forwarded@example.com")];
                event.next().await?;
                // Too late for the transport, but PocketBase's `e.Message` is
                // the same pointer `mails/record.go` reads afterwards, so the
                // final object is the reported one.
                event.message.to = vec![MailAddress::new("late@example.com")];
                Ok(())
            })
        });

        let reported = app
            .send_mail_returning(sample_mail())
            .await
            .expect("send mail")
            .expect("the chain keeps its message");
        assert_eq!(
            reported.to[0].address, "late@example.com",
            "the reported value is the chain's final message object"
        );
        assert_eq!(
            mailer.last().expect("sent message").to[0].address,
            "forwarded@example.com",
            "the transport received the message at next() time"
        );
        assert_eq!(mailer.count(), 1);
    }

    #[tokio::test]
    async fn send_mail_returning_reports_the_message_even_when_a_hook_takes_over() {
        let mut app = mail_test_app();
        let mailer = Arc::new(MemoryMailer::new());
        app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);

        app.hooks_mut()
            .on_mailer_send
            .bind(|_| Box::pin(async { Ok(()) }));

        let reported = app
            .send_mail_returning(sample_mail())
            .await
            .expect("a handled mail is still success")
            .expect("the surviving message is still reported");
        assert_eq!(
            reported.to[0].address, "user@example.com",
            "take-over does not clear the message (PB still reads To[0] after Send)"
        );
        assert_eq!(mailer.count(), 0, "the default send never ran");
    }

    #[tokio::test]
    async fn send_mail_returning_reports_the_message_even_when_skip_send() {
        let mut app = mail_test_app();
        let mailer = Arc::new(MemoryMailer::new());
        app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);

        app.hooks_mut().on_mailer_send.bind(|event| {
            event.skip_send = true;
            Box::pin(async move { event.next().await })
        });

        let reported = app
            .send_mail_returning(sample_mail())
            .await
            .expect("skip_send still reports success")
            .expect("the surviving message is still reported");
        assert_eq!(
            reported.to[0].address, "user@example.com",
            "skip_send does not clear the message (PB still reads To[0] after Send)"
        );
        assert_eq!(mailer.count(), 0, "skip_send never reaches the transport");
    }

    /// `is_bound` maps every [`HookKind`] to its `AppHooks` slot: all 88 kinds
    /// start unbound, binding one flips exactly that kind, and `bound_kinds`
    /// reports the bound set in `HookKind::ALL` order.
    #[test]
    fn is_bound_tracks_every_hook_kind_and_bound_kinds_lists_them() {
        let mut hooks = AppHooks::default();

        for kind in HookKind::ALL {
            assert!(!hooks.is_bound(*kind), "{kind:?} must start unbound");
        }
        assert!(hooks.bound_kinds().is_empty());

        // `Serve` is a host slot (`ServerBuilder::on_serve`), never an AppHooks
        // slot: it stays false even after everything else is bound below.
        assert!(!hooks.is_bound(HookKind::Serve));

        hooks
            .on_record_create_execute
            .bind(|_| Box::pin(async { Ok(()) }));
        hooks
            .on_collection_validate
            .bind(|_| Box::pin(async { Ok(()) }));
        hooks
            .on_settings_list_request
            .bind(|_| Box::pin(async { Ok(()) }));

        assert!(hooks.is_bound(HookKind::RecordCreateExecute));
        assert!(!hooks.is_bound(HookKind::RecordCreate));
        assert!(hooks.is_bound(HookKind::CollectionValidate));
        assert!(!hooks.is_bound(HookKind::CollectionCreateExecute));
        assert!(hooks.is_bound(HookKind::SettingsListRequest));
        assert!(!hooks.is_bound(HookKind::SettingsUpdateRequest));
        assert!(!hooks.is_bound(HookKind::Serve));

        assert_eq!(
            hooks.bound_kinds(),
            vec![
                HookKind::SettingsListRequest,
                HookKind::CollectionValidate,
                HookKind::RecordCreateExecute,
            ]
        );

        // Every other kind stays unbound, so the 87-slot match cannot silently
        // alias two kinds onto one field.
        for kind in HookKind::ALL {
            let expected = matches!(
                kind,
                HookKind::SettingsListRequest
                    | HookKind::CollectionValidate
                    | HookKind::RecordCreateExecute
            );
            assert_eq!(hooks.is_bound(*kind), expected, "{kind:?}");
        }
    }

    /// `start_backup_hook_bridge` forwards every archive key the automatic
    /// backup runtime sends to `on_backup_create` exactly once (FIFO), and the
    /// task exits on its own when the app is dropped instead of keeping it
    /// alive.
    #[tokio::test]
    async fn backup_hook_bridge_forwards_keys_and_stops_with_the_app() {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-core-backup-bridge-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;

        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        app.hooks_mut().on_backup_create.bind(move |event| {
            let recorded = Arc::clone(&recorded);
            let name = event.name.clone();
            Box::pin(async move {
                recorded.lock().unwrap().push(name);
                Ok(())
            })
        });
        app.bootstrap().await.expect("bootstrap");

        let app = Arc::new(app);
        let weak = Arc::downgrade(&app);
        let sender = app
            .backup_hook_tx
            .read()
            .unwrap()
            .clone()
            .expect("bootstrap must create the hook channel");
        app.start_backup_hook_bridge();
        // Idempotent: a second call must not steal the running bridge.
        app.start_backup_hook_bridge();

        sender.send("first-key.zip".to_owned()).expect("send key");
        sender.send("second-key.zip".to_owned()).expect("send key");

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while seen.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the bridge must drain every sent key");
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["first-key.zip".to_owned(), "second-key.zip".to_owned()]
        );

        // Take the handle before dropping the app: the task must observe the
        // closed channel / failed `Weak::upgrade`, not depend on an abort.
        let task = app
            .backup_hook_task
            .write()
            .unwrap()
            .take()
            .expect("bridge task");
        drop(sender);
        drop(app);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the bridge must stop after the app is dropped")
            .expect("the bridge task must not panic");
        assert!(
            weak.upgrade().is_none(),
            "the bridge must not keep the app alive"
        );
        assert_eq!(seen.lock().unwrap().len(), 2);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}

/// Wiring proof: every [`HookKind`] maps to exactly one `AppHooks` slot.
///
/// Each invocation binds one slot on a fresh [`AppHooks`] and checks that
/// [`AppHooks::is_bound`] and [`AppHooks::bound_kinds`] report exactly that
/// kind, so a missing slot, a slot shared by two kinds or a slot wired to the
/// wrong kind fails the suite.
#[cfg(test)]
mod hook_kind_wiring {
    use super::*;

    macro_rules! async_slot_maps_to_kind {
        ($field:ident, $kind:ident) => {{
            let mut hooks = AppHooks::default();
            hooks.$field.bind(|_| Box::pin(async { Ok(()) }));
            assert!(
                hooks.is_bound(HookKind::$kind),
                "{} must flip HookKind::{}",
                stringify!($field),
                stringify!($kind)
            );
            assert_eq!(
                hooks.bound_kinds(),
                vec![HookKind::$kind],
                "{} must surface exactly HookKind::{}",
                stringify!($field),
                stringify!($kind)
            );
        }};
    }

    macro_rules! sync_slot_maps_to_kind {
        ($field:ident, $kind:ident) => {{
            let mut hooks = AppHooks::default();
            hooks.$field.bind(|_| Ok(()));
            assert!(
                hooks.is_bound(HookKind::$kind),
                "{} must flip HookKind::{}",
                stringify!($field),
                stringify!($kind)
            );
            assert_eq!(
                hooks.bound_kinds(),
                vec![HookKind::$kind],
                "{} must surface exactly HookKind::{}",
                stringify!($field),
                stringify!($kind)
            );
        }};
    }

    #[test]
    fn every_hook_kind_maps_to_its_own_slot() {
        // 88 `AppHooks` slots plus the host-only `Serve`, which has no slot.
        assert_eq!(HookKind::ALL.len(), 89);
        assert!(!AppHooks::default().is_bound(HookKind::Serve));
        sync_slot_maps_to_kind!(on_bootstrap, Bootstrap);
        sync_slot_maps_to_kind!(on_bootstrap_clear, BootstrapClear);
        sync_slot_maps_to_kind!(on_terminate, Terminate);
        async_slot_maps_to_kind!(on_filesystem_create, FilesystemCreate);
        async_slot_maps_to_kind!(on_settings_reload, SettingsReload);
        async_slot_maps_to_kind!(on_settings_list_request, SettingsListRequest);
        async_slot_maps_to_kind!(on_settings_update_request, SettingsUpdateRequest);
        async_slot_maps_to_kind!(on_backup_create, BackupCreate);
        async_slot_maps_to_kind!(on_backup_restore, BackupRestore);
        async_slot_maps_to_kind!(on_collection_create, CollectionCreate);
        async_slot_maps_to_kind!(on_collection_update, CollectionUpdate);
        async_slot_maps_to_kind!(on_collection_delete, CollectionDelete);
        async_slot_maps_to_kind!(on_collection_validate, CollectionValidate);
        async_slot_maps_to_kind!(on_collection_create_execute, CollectionCreateExecute);
        async_slot_maps_to_kind!(on_collection_update_execute, CollectionUpdateExecute);
        async_slot_maps_to_kind!(on_collection_delete_execute, CollectionDeleteExecute);
        async_slot_maps_to_kind!(on_collection_create_request, CollectionCreateRequest);
        async_slot_maps_to_kind!(on_collection_update_request, CollectionUpdateRequest);
        async_slot_maps_to_kind!(on_collection_delete_request, CollectionDeleteRequest);
        async_slot_maps_to_kind!(on_collection_view_request, CollectionViewRequest);
        async_slot_maps_to_kind!(on_collections_list_request, CollectionsListRequest);
        async_slot_maps_to_kind!(on_collections_import_request, CollectionsImportRequest);
        async_slot_maps_to_kind!(
            on_collection_after_create_success,
            CollectionAfterCreateSuccess
        );
        async_slot_maps_to_kind!(on_collection_after_create_error, CollectionAfterCreateError);
        async_slot_maps_to_kind!(
            on_collection_after_update_success,
            CollectionAfterUpdateSuccess
        );
        async_slot_maps_to_kind!(on_collection_after_update_error, CollectionAfterUpdateError);
        async_slot_maps_to_kind!(
            on_collection_after_delete_success,
            CollectionAfterDeleteSuccess
        );
        async_slot_maps_to_kind!(on_collection_after_delete_error, CollectionAfterDeleteError);
        async_slot_maps_to_kind!(on_model_validate, ModelValidate);
        async_slot_maps_to_kind!(on_model_create, ModelCreate);
        async_slot_maps_to_kind!(on_model_create_execute, ModelCreateExecute);
        async_slot_maps_to_kind!(on_model_after_create_success, ModelAfterCreateSuccess);
        async_slot_maps_to_kind!(on_model_after_create_error, ModelAfterCreateError);
        async_slot_maps_to_kind!(on_model_update, ModelUpdate);
        async_slot_maps_to_kind!(on_model_update_execute, ModelUpdateExecute);
        async_slot_maps_to_kind!(on_model_after_update_success, ModelAfterUpdateSuccess);
        async_slot_maps_to_kind!(on_model_after_update_error, ModelAfterUpdateError);
        async_slot_maps_to_kind!(on_model_delete, ModelDelete);
        async_slot_maps_to_kind!(on_model_delete_execute, ModelDeleteExecute);
        async_slot_maps_to_kind!(on_model_after_delete_success, ModelAfterDeleteSuccess);
        async_slot_maps_to_kind!(on_model_after_delete_error, ModelAfterDeleteError);
        async_slot_maps_to_kind!(on_record_create, RecordCreate);
        async_slot_maps_to_kind!(on_record_create_success, RecordCreateSuccess);
        async_slot_maps_to_kind!(on_record_create_error, RecordCreateError);
        async_slot_maps_to_kind!(on_record_update, RecordUpdate);
        async_slot_maps_to_kind!(on_record_update_success, RecordUpdateSuccess);
        async_slot_maps_to_kind!(on_record_update_error, RecordUpdateError);
        async_slot_maps_to_kind!(on_record_delete, RecordDelete);
        async_slot_maps_to_kind!(on_record_delete_success, RecordDeleteSuccess);
        async_slot_maps_to_kind!(on_record_delete_error, RecordDeleteError);
        async_slot_maps_to_kind!(on_record_validate, RecordValidate);
        async_slot_maps_to_kind!(on_record_create_execute, RecordCreateExecute);
        async_slot_maps_to_kind!(on_record_update_execute, RecordUpdateExecute);
        async_slot_maps_to_kind!(on_record_delete_execute, RecordDeleteExecute);
        async_slot_maps_to_kind!(on_record_enrich, RecordEnrich);
        async_slot_maps_to_kind!(on_records_list_query, RecordsListQuery);
        async_slot_maps_to_kind!(on_record_view_query, RecordViewQuery);
        async_slot_maps_to_kind!(on_record_update_query, RecordUpdateQuery);
        async_slot_maps_to_kind!(on_record_delete_query, RecordDeleteQuery);
        async_slot_maps_to_kind!(on_record_create_request, RecordCreateRequest);
        async_slot_maps_to_kind!(on_record_update_request, RecordUpdateRequest);
        async_slot_maps_to_kind!(on_record_delete_request, RecordDeleteRequest);
        async_slot_maps_to_kind!(on_records_list_request, RecordsListRequest);
        async_slot_maps_to_kind!(on_record_view_request, RecordViewRequest);
        async_slot_maps_to_kind!(on_record_auth_request, RecordAuthRequest);
        async_slot_maps_to_kind!(
            on_record_auth_with_password_request,
            RecordAuthWithPasswordRequest
        );
        async_slot_maps_to_kind!(on_record_auth_with_otp_request, RecordAuthWithOtpRequest);
        async_slot_maps_to_kind!(on_record_auth_refresh_request, RecordAuthRefreshRequest);
        async_slot_maps_to_kind!(
            on_record_auth_with_oauth2_request,
            RecordAuthWithOauth2Request
        );
        async_slot_maps_to_kind!(on_record_request_otp_request, RecordRequestOtpRequest);
        async_slot_maps_to_kind!(on_mailer_send, MailerSend);
        async_slot_maps_to_kind!(
            on_mailer_record_password_reset_send,
            MailerRecordPasswordResetSend
        );
        async_slot_maps_to_kind!(
            on_mailer_record_verification_send,
            MailerRecordVerificationSend
        );
        async_slot_maps_to_kind!(
            on_mailer_record_email_change_send,
            MailerRecordEmailChangeSend
        );
        async_slot_maps_to_kind!(on_mailer_record_otp_send, MailerRecordOtpSend);
        async_slot_maps_to_kind!(on_mailer_record_auth_alert_send, MailerRecordAuthAlertSend);
        async_slot_maps_to_kind!(on_batch_request, BatchRequest);
        async_slot_maps_to_kind!(on_file_download, FileDownload);
        async_slot_maps_to_kind!(on_file_token, FileToken);
        async_slot_maps_to_kind!(on_realtime_connect, RealtimeConnect);
        async_slot_maps_to_kind!(on_realtime_subscribe, RealtimeSubscribe);
        async_slot_maps_to_kind!(on_realtime_message, RealtimeMessageSend);
        async_slot_maps_to_kind!(
            on_record_request_password_reset_request,
            RecordRequestPasswordResetRequest
        );
        async_slot_maps_to_kind!(
            on_record_request_verification_request,
            RecordRequestVerificationRequest
        );
        async_slot_maps_to_kind!(
            on_record_request_email_change_request,
            RecordRequestEmailChangeRequest
        );
        async_slot_maps_to_kind!(
            on_record_confirm_password_reset_request,
            RecordConfirmPasswordResetRequest
        );
        async_slot_maps_to_kind!(
            on_record_confirm_verification_request,
            RecordConfirmVerificationRequest
        );
        async_slot_maps_to_kind!(
            on_record_confirm_email_change_request,
            RecordConfirmEmailChangeRequest
        );
    }
}

/// [`App::transaction`] semantics: independent commit/rollback, plus the
/// `SAVEPOINT` nesting when a transaction scope is already live.
#[cfg(test)]
mod transaction_tests {
    use super::*;

    async fn transaction_test_app(label: &str) -> (App, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-core-w11-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            label
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        (app, dir)
    }

    #[tokio::test]
    async fn transaction_commits_when_the_closure_succeeds() {
        let (app, dir) = transaction_test_app("commit").await;

        app.transaction(|conn| {
            conn.execute_batch("CREATE TABLE w11_commit (value TEXT NOT NULL)")?;
            conn.execute("INSERT INTO w11_commit (value) VALUES ('kept')", [])?;
            Ok(())
        })
        .await
        .expect("transaction commits");

        let value: String = app
            .db()
            .with_conn(|conn| conn.query_row("SELECT value FROM w11_commit", [], |row| row.get(0)))
            .await
            .expect("read the committed row");
        assert_eq!(value, "kept");

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn transaction_rolls_back_when_the_closure_returns_err() {
        let (app, dir) = transaction_test_app("rollback").await;

        let result = app
            .transaction(|conn| {
                conn.execute_batch("CREATE TABLE w11_rollback (value TEXT NOT NULL)")?;
                conn.execute("INSERT INTO w11_rollback (value) VALUES ('discarded')", [])?;
                Err::<(), _>(ferrobase_db::Error::Transaction("abort".to_owned()))
            })
            .await;

        // The db error must reach the caller through `crate::Error::Db`,
        // proving the `?` conversion in `App::transaction`.
        assert!(
            matches!(
                result,
                Err(Error::Db(ferrobase_db::Error::Transaction(ref message))) if message == "abort"
            ),
            "unexpected result: {result:?}"
        );

        // Both the row and the table created inside the aborted unit vanish.
        let tables: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master \
                     WHERE type = 'table' AND name = 'w11_rollback'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("count the rolled-back table");
        assert_eq!(
            tables, 0,
            "a rolled-back transaction must leave no schema behind"
        );

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    /// The outer unit of work is `begin_transaction_scope` + `run`, not
    /// `Database::transaction`: the latter's closure is synchronous (`FnMut`),
    /// so it cannot await an `App::transaction`, and `TransactionScope` is the
    /// db crate's documented async nesting path that `Database::transaction`
    /// itself consults through its task-local routing.
    #[tokio::test]
    async fn nested_transaction_rolls_back_only_its_savepoint() {
        let (app, dir) = transaction_test_app("nested").await;
        let scope = app
            .db()
            .begin_transaction_scope()
            .await
            .expect("outer transaction scope");

        scope
            .run(async {
                app.db()
                    .with_write(|conn| {
                        conn.execute_batch("CREATE TABLE w11_nested (value TEXT NOT NULL)")?;
                        conn.execute("INSERT INTO w11_nested (value) VALUES ('outer-before')", [])?;
                        Ok(())
                    })
                    .await
                    .expect("outer write before the savepoint");

                let inner = app
                    .transaction(|conn| {
                        // Sharing the scope connection is what makes this a
                        // savepoint: the outer uncommitted row is visible.
                        let visible: i64 = conn.query_row(
                            "SELECT COUNT(*) FROM w11_nested WHERE value = 'outer-before'",
                            [],
                            |row| row.get(0),
                        )?;
                        assert_eq!(
                            visible, 1,
                            "nested transaction must see the outer uncommitted write"
                        );

                        conn.execute("INSERT INTO w11_nested (value) VALUES ('inner')", [])?;
                        Err::<(), _>(ferrobase_db::Error::Transaction(
                            "inner rolled back".to_owned(),
                        ))
                    })
                    .await;
                assert!(inner.is_err(), "the inner unit must report its error");

                // The outer scope survived the inner rollback and can write.
                app.db()
                    .with_write(|conn| {
                        conn.execute("INSERT INTO w11_nested (value) VALUES ('outer-after')", [])?;
                        Ok(())
                    })
                    .await
                    .expect("outer write after the savepoint rollback");
            })
            .await;

        scope.commit().expect("outer transaction commits");

        let values: Vec<String> = app
            .db()
            .with_conn(|conn| {
                let mut statement = conn.prepare("SELECT value FROM w11_nested ORDER BY rowid")?;
                let rows = statement.query_map([], |row| row.get(0))?;
                rows.collect::<rusqlite::Result<Vec<String>>>()
            })
            .await
            .expect("read committed rows");
        assert_eq!(
            values,
            vec!["outer-before".to_owned(), "outer-after".to_owned()],
            "only the inner savepoint may be rolled back"
        );

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    /// `transaction_scoped` hands the closure a shallow-cloned app view bound
    /// to the transaction (PocketBase's `e.App = txApp`): the view reports
    /// `IsTransactional()`, its `db()` writes commit with the unit of work, and
    /// the pooled app is untouched.
    #[tokio::test]
    async fn transaction_scoped_view_writes_commit_with_the_transaction() {
        let (app, dir) = transaction_test_app("scoped-commit").await;
        app.db()
            .with_write(|conn| {
                conn.execute_batch("CREATE TABLE w05_scoped_commit (value TEXT NOT NULL)")
            })
            .await
            .expect("create probe table");

        let mut bound: Option<Arc<App>> = None;
        app.transaction_scoped(
            |scoped| {
                bound = Some(Arc::clone(&scoped));
                async move {
                    assert!(
                        scoped.is_transactional(),
                        "the view handed to the transaction closure must report IsTransactional()"
                    );
                    assert!(
                        scoped.handle().is_some(),
                        "the scoped view must install its own hook-facing handle"
                    );
                    // A hook-style write through the view's `db()` must join the
                    // transaction, not open an independent unit of work.
                    scoped
                        .db()
                        .with_write(|conn| {
                            conn.execute(
                                "INSERT INTO w05_scoped_commit (value) VALUES ('hook')",
                                [],
                            )
                        })
                        .await?;
                    Ok::<(), Error>(())
                }
            },
            Error::from,
        )
        .await
        .expect("scoped transaction commits");

        assert!(
            !app.is_transactional(),
            "the pooled app is never transactional"
        );
        let values: Vec<String> = app
            .db()
            .with_conn(|conn| {
                let mut statement =
                    conn.prepare("SELECT value FROM w05_scoped_commit ORDER BY rowid")?;
                let rows = statement.query_map([], |row| row.get(0))?;
                rows.collect::<rusqlite::Result<Vec<String>>>()
            })
            .await
            .expect("read committed rows");
        assert_eq!(values, vec!["hook".to_owned()]);

        let bound = bound.expect("the closure ran");
        assert!(
            !bound.is_transactional(),
            "a view must stop reporting a transaction once it finished"
        );

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    /// A failing `transaction_scoped` closure rolls back every write made
    /// through the view, including the ones a hook performed before returning
    /// the error.
    #[tokio::test]
    async fn transaction_scoped_view_writes_roll_back_on_error() {
        let (app, dir) = transaction_test_app("scoped-rollback").await;
        app.db()
            .with_write(|conn| {
                conn.execute_batch("CREATE TABLE w05_scoped_rollback (value TEXT NOT NULL)")
            })
            .await
            .expect("create probe table");

        let result = app
            .transaction_scoped(
                |scoped| async move {
                    scoped
                        .db()
                        .with_write(|conn| {
                            conn.execute(
                                "INSERT INTO w05_scoped_rollback (value) VALUES ('hook')",
                                [],
                            )
                        })
                        .await?;
                    Err::<(), Error>(Error::Hook("boom".to_owned()))
                },
                Error::from,
            )
            .await;
        assert!(
            matches!(result, Err(Error::Hook(ref message)) if message == "boom"),
            "the handler error must reach the caller unchanged: {result:?}"
        );

        let count: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM w05_scoped_rollback", [], |row| {
                    row.get(0)
                })
            })
            .await
            .expect("count rolled-back rows");
        assert_eq!(
            count, 0,
            "the hook write must roll back with the transaction"
        );

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    /// A nested `transaction_scoped` on a view that is already transactional
    /// reuses the surrounding transaction (PocketBase's `case *dbx.Tx:
    /// return fn(app)`) instead of opening a second one, and the outer owner's
    /// rollback takes the inner writes with it.
    #[tokio::test]
    async fn nested_transaction_scoped_reuses_the_outer_transaction() {
        let (app, dir) = transaction_test_app("scoped-nested").await;
        app.db()
            .with_write(|conn| {
                conn.execute_batch("CREATE TABLE w05_scoped_nested (value TEXT NOT NULL)")
            })
            .await
            .expect("create probe table");

        let outer = app
            .transaction_scoped(
                |outer_view| async move {
                    outer_view
                        .db()
                        .with_write(|conn| {
                            conn.execute(
                                "INSERT INTO w05_scoped_nested (value) VALUES ('outer')",
                                [],
                            )
                        })
                        .await?;
                    outer_view
                        .transaction_scoped(
                            |inner_view| async move {
                                assert!(
                                    inner_view.is_transactional(),
                                    "the nested view must stay transaction-bound"
                                );
                                inner_view
                                    .db()
                                    .with_write(|conn| {
                                        conn.execute(
                                            "INSERT INTO w05_scoped_nested (value) VALUES ('inner')",
                                            [],
                                        )
                                    })
                                    .await?;
                                // The nested unit shares the outer connection:
                                // both uncommitted rows are visible to it.
                                let visible: i64 = inner_view
                                    .db()
                                    .with_conn(|conn| {
                                        conn.query_row(
                                            "SELECT COUNT(*) FROM w05_scoped_nested",
                                            [],
                                            |row| row.get(0),
                                        )
                                    })
                                    .await?;
                                assert_eq!(visible, 2, "nested unit must see the outer write");
                                Ok::<(), Error>(())
                            },
                            Error::from,
                        )
                        .await?;
                    Err::<(), Error>(Error::Hook("outer rollback".to_owned()))
                },
                Error::from,
            )
            .await;
        assert!(outer.is_err(), "the outer unit reports its own error");

        let count: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM w05_scoped_nested", [], |row| {
                    row.get(0)
                })
            })
            .await
            .expect("count rolled-back rows");
        assert_eq!(
            count, 0,
            "the inner writes live in the outer transaction and roll back with it"
        );

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    // ---------------------------------------------------------------
    // App-aware migrations (PocketBase's `core.AppMigrations`)
    // ---------------------------------------------------------------

    async fn migration_app(label: &str) -> (App, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-core-appmigrations-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            label
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        (app, dir)
    }

    fn into_arc(app: App) -> Arc<App> {
        let app = Arc::new(app);
        app.install_self_handle(&app);
        app
    }

    fn aux_create_up(app: Arc<App>) -> AppMigrationFuture {
        Box::pin(async move {
            assert!(app.is_transactional(), "the body runs in a transaction");
            app.aux_db()
                .with_write(|conn| {
                    conn.execute_batch("CREATE TABLE IF NOT EXISTS aux_pitr (id TEXT PRIMARY KEY)")
                })
                .await?;
            Ok(())
        })
    }

    fn aux_create_down(app: Arc<App>) -> AppMigrationFuture {
        Box::pin(async move {
            app.aux_db()
                .with_write(|conn| conn.execute_batch("DROP TABLE IF EXISTS aux_pitr"))
                .await?;
            Ok(())
        })
    }

    fn data_create_up(app: Arc<App>) -> AppMigrationFuture {
        Box::pin(async move {
            app.db()
                .with_write(|conn| {
                    conn.execute_batch("CREATE TABLE IF NOT EXISTS app_migration_marker (id TEXT)")
                })
                .await?;
            Ok(())
        })
    }

    fn data_create_down(app: Arc<App>) -> AppMigrationFuture {
        Box::pin(async move {
            app.db()
                .with_write(|conn| conn.execute_batch("DROP TABLE IF EXISTS app_migration_marker"))
                .await?;
            Ok(())
        })
    }

    /// One app-aware migration writes to `data.db` and `auxiliary.db` inside
    /// the same step, is recorded once, and its `down` reverts both.
    #[tokio::test]
    async fn app_migrations_touch_data_and_auxiliary_databases() {
        let (app, dir) = migration_app("both-dbs").await;
        let app = into_arc(app);

        let mut registry = AppMigrations::new();
        assert!(registry.is_empty());
        registry.register(AppMigration {
            file: "1796034486_app_aware.go",
            up: |app| {
                Box::pin(async move {
                    data_create_up(Arc::clone(&app)).await?;
                    aux_create_up(app).await
                })
            },
            down: |app| {
                Box::pin(async move {
                    data_create_down(Arc::clone(&app)).await?;
                    aux_create_down(app).await
                })
            },
        });

        assert_eq!(
            registry.pending(&app).await.expect("pending"),
            ["1796034486_app_aware.go"]
        );
        assert_eq!(
            registry.up(&app).await.expect("apply"),
            ["1796034486_app_aware.go"]
        );

        // Both databases really changed, and the history row was written in the
        // data database (PocketBase keeps `_migrations` in `data.db` even when
        // the step wraps an auxiliary transaction).
        assert!(app.aux_table_exists("aux_pitr").await.expect("aux has"));
        assert!(
            app.db()
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM sqlite_master \
                         WHERE type = 'table' AND name = 'app_migration_marker'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                })
                .await
                .expect("marker table")
                == 1
        );
        // `applied` lists every `_migrations` row, including the PocketBase
        // system migrations bootstrap seeded; the new file is among them.
        assert!(
            registry
                .applied(&app)
                .await
                .expect("applied")
                .iter()
                .any(|file| file == "1796034486_app_aware.go")
        );
        assert!(registry.pending(&app).await.expect("pending").is_empty());

        // A second run is a no-op (the history row is checked inside the
        // transaction).
        assert!(registry.up(&app).await.expect("re-apply").is_empty());
        assert!(app.aux_table_exists("aux_pitr").await.expect("aux kept"));

        // `down` reverts both databases and clears the history row.
        assert_eq!(
            registry.down(&app, 1).await.expect("revert"),
            ["1796034486_app_aware.go"]
        );
        assert!(!app.aux_table_exists("aux_pitr").await.expect("aux gone"));
        assert!(
            !registry
                .applied(&app)
                .await
                .expect("applied")
                .iter()
                .any(|file| file == "1796034486_app_aware.go")
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A failing app-aware migration rolls back the auxiliary write it already
    /// performed and is not recorded in `_migrations`.
    #[tokio::test]
    async fn app_migration_failure_rolls_back_both_transactions() {
        let (app, dir) = migration_app("rollback").await;
        let app = into_arc(app);

        let mut registry = AppMigrations::new();
        registry.register(AppMigration {
            file: "1796034487_app_failing.go",
            up: |app| {
                Box::pin(async move {
                    aux_create_up(Arc::clone(&app)).await?;
                    data_create_up(app).await?;
                    Err(Error::Hook("migration failed".to_owned()))
                })
            },
            down: |_app| Box::pin(async { Ok(()) }),
        });

        let error = registry.up(&app).await.expect_err("migration must fail");
        assert!(error.to_string().contains("migration failed"), "{error}");
        assert!(
            !app.aux_table_exists("aux_pitr").await.expect("aux state"),
            "the auxiliary table must roll back with the failing step"
        );
        assert!(
            !registry
                .applied(&app)
                .await
                .expect("applied")
                .iter()
                .any(|file| file == "1796034487_app_failing.go")
        );
        assert_eq!(
            registry.pending(&app).await.expect("pending"),
            ["1796034487_app_failing.go"]
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `on_backup_create` handlers can extend `e.Exclude`, and the extended list
    /// really removes the directory from the archive
    /// (PocketBase's `OnBackupCreate` + `createZip`).
    #[tokio::test]
    async fn backup_create_excludes_shape_the_archive() {
        let (mut app, dir) = migration_app("backup-excludes").await;

        let pitr = dir.join("pitr");
        tokio::fs::create_dir_all(&pitr).await.expect("pitr dir");
        tokio::fs::write(pitr.join("wal.log"), b"pitr")
            .await
            .expect("pitr file");

        app.hooks_mut().on_backup_create.bind(|event| {
            Box::pin(async move {
                event.exclude_entry("pitr");
                Ok(())
            })
        });
        let app = into_arc(app);

        // The event starts from PocketBase's defaults and carries the handler
        // entry, in that order.
        let excludes = app.backup_create_excludes("nightly.zip").await;
        assert!(excludes.iter().any(|name| name == "pitr"), "{excludes:?}");
        for default in BackupEvent::default_create_excludes() {
            assert!(excludes.contains(&default), "missing {default}");
        }

        let info = app
            .create_backup(Some("nightly.zip"))
            .await
            .expect("create backup");
        assert_eq!(info.key, "nightly.zip");

        // The archive contains `data.db` but not the excluded root directory
        // (zip entry names are stored verbatim in the local file headers).
        let archive = dir.join("backups").join("nightly.zip");
        let bytes = tokio::fs::read(&archive).await.expect("read archive");
        let names = String::from_utf8_lossy(&bytes);
        assert!(names.contains("data.db"), "archive must contain data.db");
        assert!(
            !names.contains("pitr/"),
            "the excluded directory must not be archived"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `query_scalar`/`execute` are the closure-free spelling of the same
    /// `with_conn` read/write the scenarios hand-write.
    #[tokio::test]
    async fn query_scalar_and_execute_wrap_with_conn() {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-core-query-facade-{}",
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let config = Config::new(&dir, "127.0.0.1:0".parse().expect("addr"), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");

        app.execute(
            "CREATE TABLE t (id TEXT PRIMARY KEY, n INTEGER)",
            rusqlite::params![],
        )
        .await
        .expect("create table");
        assert_eq!(
            app.execute("INSERT INTO t VALUES (?1, ?2)", rusqlite::params!["a", 1])
                .await
                .expect("insert"),
            1
        );
        assert_eq!(
            app.query_scalar::<i64, _>("SELECT n FROM t WHERE id = ?1", ["a"])
                .await
                .expect("scalar"),
            Some(1)
        );
        assert_eq!(
            app.query_scalar::<i64, _>("SELECT n FROM t WHERE id = ?1", ["missing"])
                .await
                .expect("missing row is Ok(None)"),
            None
        );
        assert_eq!(
            app.execute("UPDATE t SET n = 2 WHERE id = ?1", ["a"])
                .await
                .expect("update"),
            1
        );
        assert_eq!(
            app.execute("UPDATE t SET n = 3 WHERE id = ?1", ["missing"])
                .await
                .expect("no match is zero rows"),
            0
        );
        assert!(
            app.query_scalar::<String, _>("SELECT n FROM t WHERE id = ?1", ["a"])
                .await
                .is_err(),
            "an INTEGER column must not convert to String"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `query_scalar`/`execute` inherit the transaction scope from
    /// `with_conn`/`with_write`, so a transaction app sees its own writes.
    #[tokio::test]
    async fn query_facade_sees_the_transaction_scope() {
        let dir =
            std::env::temp_dir().join(format!("ferrobase-core-query-scope-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let config = Config::new(&dir, "127.0.0.1:0".parse().expect("addr"), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        app.execute(
            "CREATE TABLE t (id TEXT PRIMARY KEY, n INTEGER)",
            rusqlite::params![],
        )
        .await
        .expect("create table");

        let seen = app
            .transaction_scoped(
                |tx| async move {
                    tx.execute("INSERT INTO t VALUES ('b', 7)", rusqlite::params![])
                        .await?;
                    tx.query_scalar::<i64, _>("SELECT n FROM t WHERE id = 'b'", rusqlite::params![])
                        .await
                },
                crate::Error::from,
            )
            .await
            .expect("transaction");

        assert_eq!(
            seen,
            Some(7),
            "the transaction app must read its own uncommitted write"
        );
        assert_eq!(
            app.query_scalar::<i64, _>("SELECT n FROM t WHERE id = 'b'", rusqlite::params![])
                .await
                .expect("committed read"),
            Some(7),
            "the write must be committed after the scope"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
