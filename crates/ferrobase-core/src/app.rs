//! Application lifecycle: bootstrap order and the plugin entry point.
//!
//! Bootstrap mirrors PocketBase's sequence that matters for compatibility:
//! ensure data directory → open SQLite → apply PRAGMAs/bootstrap schema →
//! register plugins → fire the bootstrap hook. Later milestones append
//! collection cache reload, settings load and system migrations in the same
//! order as `core/base.go`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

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
use ferrobase_realtime::Broker;
use ferrobase_schema::{Collection, Field};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::async_hooks::AsyncHook;
use crate::config::Config;
use crate::cron::{self, CronRuntime};
use crate::error::{Error, Result};
use crate::events::{
    BackupAction, BackupEvent, CollectionAction, CollectionEvent, FileEvent, MailerEvent,
    ModelAction, ModelErrorEvent, ModelEvent, ModelValue, RealtimeConnectEvent,
    RealtimeMessageEvent, RealtimeSubscribeEvent, RecordErrorEvent, RecordEvent,
    RecordRequestEvent, SettingsEvent, SettingsReloadSource,
};
use crate::hooks::Hook;
use crate::notify_watcher::{COLLECTIONS_MARKER_PREFIX, NotifyWatcher, SETTINGS_MARKER_PREFIX};
use crate::restore::{self, RestartHandler, RestoreOutcome};
use crate::settings::{S3Config, Settings, SharedSettings};
use crate::store::ExpiringStore;
use crate::system::CollectionsCache;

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
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

/// Event fired while the process shuts down.
#[derive(Debug, Clone)]
pub struct TerminateEvent {
    /// Timestamp of shutdown.
    pub at: DateTime<Utc>,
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
///         -> SQL -> on_model_after_create_success -> on_record_create_success
/// update: on_record_update -> on_model_update -> ... rule/load/prepare ...
///         -> on_model_validate -> validation -> on_model_update_execute
///         -> SQL -> on_model_after_update_success -> on_record_update_success
/// delete: on_record_delete -> on_model_delete -> rule/load
///         -> on_model_delete_execute -> cascade/realtime
///         -> on_model_after_delete_success -> on_record_delete_success
/// ```
///
/// On failure the matching model after-error slot fires **before** the record
/// error slot (`on_model_after_create_error` → `on_record_create_error`, and
/// likewise for update/delete). Model hooks fire once per operation because
/// both the HTTP handlers and the Rust `RecordService` share the same pipeline.
///
/// Collection writes use the same model slots with [`ModelValue::Collection`]:
/// `on_model_validate` → `on_model_create`/`on_model_update` →
/// `on_model_create_execute`/`on_model_update_execute` → the write →
/// `on_model_after_*_success`, and collection deletes use
/// `on_model_delete`/`_execute`/`_after_delete_success`. A pre-write hook error
/// aborts the save as [`Error::Hook`]; the API maps it to the generic `500`.
///
/// Each async slot documents its exact trigger point. Some slots fire *after* a
/// completed operation (the observable "success" point); handler errors there
/// are logged and cannot roll the operation back.
#[derive(Default)]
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
    /// Runs after a new collection was persisted and published to the cache.
    ///
    /// Triggered at the end of [`App::save_collection`] (`old` was `None`), so
    /// the event carries the stored collection including its generated id.
    /// Handler errors are logged: the write already committed.
    pub on_collection_create: AsyncHook<CollectionEvent>,
    /// Runs after an existing collection was persisted and published.
    ///
    /// Triggered at the end of [`App::save_collection`] when `old` was `Some`.
    /// A validation/database failure never fires it. Handler errors are logged.
    pub on_collection_update: AsyncHook<CollectionEvent>,
    /// Runs after a collection and its table were deleted and the cache reloaded.
    ///
    /// Triggered at the end of [`App::delete_collection`], after the reference
    /// integrity check and the write transaction succeeded. Handler errors are
    /// logged; like PocketBase's `OnCollectionAfterDeleteSuccess`, the delete
    /// cannot be rolled back at this point.
    pub on_collection_delete: AsyncHook<CollectionEvent>,
    /// Runs immediately before the schema validation pass of a model save.
    ///
    /// PocketBase's `OnModelValidate`. Ferrobase has no generic reflected
    /// `Model`, so this slot fires for records through the shared record
    /// pipeline ([`crate::events::ModelValue::Record`]), for collection writes
    /// ([`crate::events::ModelValue::Collection`]) and for request activity
    /// logs written outside either pipeline ([`crate::events::ModelValue::Other`]
    /// with table `_logs`). The event carries the model as prepared so far
    /// (`action` distinguishes a create from an update). A handler error aborts
    /// the save with the generic `500` envelope and fires the matching
    /// `on_model_after_*_error` slot.
    pub on_model_validate: AsyncHook<ModelEvent>,
    /// Runs at the start of a record create, before the create rule, uploads
    /// and validation.
    ///
    /// PocketBase's `OnModelCreate`; the record-level
    /// [`AppHooks::on_record_create`] fires first because it is the outer
    /// Ferrobase layer. A handler error aborts the create with the generic `500`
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
    /// `500` envelope and fires the error slots before anything is written.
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
    /// target id. A handler error aborts with the generic `500` envelope and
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
    /// `500` envelope and fires `on_record_create_error`.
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
    /// Runs at the start of an HTTP `POST /api/collections/{collection}/records`
    /// request, before the request body is parsed.
    ///
    /// This is PocketBase's `OnRecordCreateRequest` API-layer hook, distinct
    /// from the model-stage [`AppHooks::on_record_create`]. The collection is
    /// resolved and the event carries it with the actor and request context; no
    /// record exists yet. A handler error aborts the request with the generic
    /// `500` envelope before any body parsing or write happens.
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
    /// the request with the generic `500` envelope.
    pub on_records_list_request: AsyncHook<RecordRequestEvent>,
    /// Runs at the start of an HTTP record view request, after collection/auth
    /// resolution and before the row is loaded.
    ///
    /// PocketBase's `OnRecordViewRequest`. The event carries the resolved
    /// collection, the target id and the request metadata. A handler error
    /// aborts the request with the generic `500` envelope.
    pub on_record_view_request: AsyncHook<RecordRequestEvent>,
    /// Runs before an outgoing mail message is handed to the transport.
    ///
    /// Fired exactly once per [`App::send_mail`] call (PocketBase registers
    /// this on the mailer's `SendInterceptor`, so every transport send passes
    /// through it). The handler may replace [`MailerEvent::message`]; the
    /// resulting message is what the transport sends. A handler error aborts
    /// the send and is returned to the caller.
    pub on_mailer_send: AsyncHook<MailerEvent>,
    /// Runs after a file download resolved and authorized the record/file and
    /// before any bytes are read or streamed.
    ///
    /// Fired once per `GET`/`HEAD /api/files/{collection}/{record}/{filename}`
    /// after the collection, record, file field, protected-file authorization
    /// and thumbnail fallback are resolved. A handler error aborts the
    /// download; the API maps it to PocketBase's generic `500` error envelope.
    pub on_file_download: AsyncHook<FileEvent>,
    /// Runs after a short-lived file token was signed and before the
    /// `{"token": ...}` response.
    ///
    /// Fired once per `POST /api/files/token`. The handler sees the addressed
    /// record and may replace [`FileEvent::token`] (PocketBase's
    /// `FileTokenRequestEvent.Token`). A handler error aborts the response;
    /// the API maps it to PocketBase's generic `500` error envelope.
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

/// The Ferrobase application.
pub struct App {
    config: Config,
    db: Option<Database>,
    /// Pooled auxiliary database (`auxiliary.db`, 20 readers like PocketBase).
    aux_db: Option<Database>,
    plugins: Vec<Arc<dyn Plugin>>,
    hooks: AppHooks,
    settings: Arc<ArcSwap<Settings>>,
    collections: Arc<CollectionsCache>,
    cron: Scheduler,
    backups: BackupManager,
    restart_handler: RwLock<Option<RestartHandler>>,
    realtime_broker: Arc<Broker>,
    store: ExpiringStore,
    mailer_override: RwLock<Option<Arc<dyn Mailer>>>,
    storage_cache: RwLock<Option<CachedStorage>>,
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
            hooks: AppHooks::default(),
            settings: Arc::new(ArcSwap::from_pointee(Settings::default())),
            collections: Arc::new(CollectionsCache::new()),
            cron: Scheduler::new(),
            backups,
            restart_handler: RwLock::new(None),
            realtime_broker: Arc::new(Broker::new()),
            store: ExpiringStore::new(),
            mailer_override: RwLock::new(None),
            storage_cache: RwLock::new(None),
            notify_instance_id: crate::notify_watcher::new_instance_id(),
            notify_watcher: RwLock::new(None),
            backup_hook_tx: RwLock::new(None),
            backup_hook_rx: RwLock::new(None),
            backup_hook_task: RwLock::new(None),
            bootstrapped: AtomicBool::new(false),
            terminated: AtomicBool::new(false),
            started_at: Utc::now(),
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
        self.hooks
            .on_settings_reload
            .trigger(&mut settings_event)
            .await?;

        let mut event = BootstrapEvent { at: Utc::now() };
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
        let mut event = TerminateEvent { at: Utc::now() };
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

        let mut event = BootstrapEvent { at: Utc::now() };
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
        let mut event = TerminateEvent { at: Utc::now() };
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
    #[must_use]
    pub fn db(&self) -> &Database {
        self.db
            .as_ref()
            .expect("app accessed before bootstrap completed")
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

    /// Runs one collection-backed model hook (`OnModel*`).
    ///
    /// Collections have no generic reflected model layer, so the collection
    /// itself is wrapped in [`ModelValue::Collection`]. The collection name is
    /// the tag, matching the record/model hook convention. A pre-write hook
    /// error aborts the save as [`Error::Hook`]; the API maps it to
    /// PocketBase's generic `500`.
    async fn trigger_collection_model_hook(
        &self,
        hook: &AsyncHook<ModelEvent>,
        action: ModelAction,
        collection: &Collection,
        stage: &'static str,
    ) -> Result<()> {
        if hook.is_empty() {
            return Ok(());
        }
        let mut event = ModelEvent::new(ModelValue::Collection(collection.clone()), action);
        let tag = collection.name.clone();
        if let Err(error) = hook.trigger_tagged(&tag, &mut event).await {
            tracing::warn!(collection = %tag, ?action, stage, %error, "collection model hook failed");
            return Err(match error {
                Error::Hook(message) => Error::Hook(message),
                other => Error::Hook(other.to_string()),
            });
        }
        Ok(())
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
        if let Err(error) = hook.trigger_tagged(&tag, &mut event).await {
            tracing::warn!(collection = %tag, ?action, %error, "collection model error hook failed");
        }
    }

    /// Fires the collection model after-success slot after a committed write.
    async fn trigger_collection_model_success(&self, action: ModelAction, collection: &Collection) {
        let hook = match action {
            ModelAction::Create => &self.hooks.on_model_after_create_success,
            ModelAction::Update => &self.hooks.on_model_after_update_success,
            ModelAction::Delete => &self.hooks.on_model_after_delete_success,
        };
        if hook.is_empty() {
            return;
        }
        let tag = collection.name.clone();
        let mut event = ModelEvent::new(ModelValue::Collection(collection.clone()), action);
        if let Err(error) = hook.trigger_tagged(&tag, &mut event).await {
            tracing::warn!(collection = %tag, ?action, %error, "collection model success hook failed");
        }
    }

    /// Persists a collection and synchronizes its physical table.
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
        let model_action = if old.is_none() {
            ModelAction::Create
        } else {
            ModelAction::Update
        };
        // Collection-backed model hooks. The schema/rule validation already
        // ran in the API handler, so `OnModelValidate` here is the last
        // pre-write model moment rather than a second schema validator.
        for (hook, stage) in [
            (&self.hooks.on_model_validate, "validate"),
            (
                if model_action == ModelAction::Create {
                    &self.hooks.on_model_create
                } else {
                    &self.hooks.on_model_update
                },
                "before",
            ),
            (
                if model_action == ModelAction::Create {
                    &self.hooks.on_model_create_execute
                } else {
                    &self.hooks.on_model_update_execute
                },
                "execute",
            ),
        ] {
            if let Err(error) = self
                .trigger_collection_model_hook(hook, model_action, collection, stage)
                .await
            {
                self.trigger_collection_model_error(model_action, collection, error.to_string())
                    .await;
                return Err(error);
            }
        }

        if let Err(error) = self.save_collection_without_cache(collection, old).await {
            self.trigger_collection_model_error(model_action, collection, error.to_string())
                .await;
            return Err(error);
        }
        self.reload_collections().await?;
        // Go's `OnModelSaveExecute` re-derives the fields of every view whose
        // source collection schema changed. Errors are only logged there (a
        // broken dependent view must not fail the base collection save).
        if let Err(error) = self
            .resync_view_fields(std::slice::from_ref(&collection.id))
            .await
        {
            tracing::warn!(%error, "failed to resync dependent view collection fields");
        }
        self.notify_other_processes(COLLECTIONS_MARKER_PREFIX).await;
        // Observable after-write point: the row and the table are committed and
        // the cache already exposes the new schema. Handler errors are logged
        // because the write cannot be rolled back anymore.
        let (hook, action) = if old.is_none() {
            (&self.hooks.on_collection_create, CollectionAction::Create)
        } else {
            (&self.hooks.on_collection_update, CollectionAction::Update)
        };
        let tag = collection.name.clone();
        let mut event = CollectionEvent::new(collection.clone(), action);
        if let Err(error) = hook.trigger_tagged(&tag, &mut event).await {
            tracing::warn!(collection = %tag, %error, "collection save hook failed");
        }
        self.trigger_collection_model_success(model_action, collection)
            .await;
        Ok(())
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
    /// Like [`App::save_collection`], the cache is reloaded immediately; use
    /// [`App::delete_collection_without_cache`] inside a transaction scope
    /// (e.g. the collections import, which bypasses the integrity checks just
    /// like Go's `IntegrityChecks(false)`).
    pub async fn delete_collection(&self, collection: &Collection) -> Result<()> {
        if !collection.system {
            let references =
                self.find_collection_references(collection, std::slice::from_ref(&collection.id));
            if !references.is_empty() {
                return Err(Error::CollectionReferences {
                    collection: collection.name.clone(),
                    references: references
                        .into_iter()
                        .map(|(referencing, _)| referencing.name)
                        .collect(),
                });
            }
        }

        // Collection-backed model hooks before the row/table is dropped.
        for (hook, stage) in [
            (&self.hooks.on_model_delete, "before"),
            (&self.hooks.on_model_delete_execute, "execute"),
        ] {
            if let Err(error) = self
                .trigger_collection_model_hook(hook, ModelAction::Delete, collection, stage)
                .await
            {
                self.trigger_collection_model_error(
                    ModelAction::Delete,
                    collection,
                    error.to_string(),
                )
                .await;
                return Err(error);
            }
        }

        if let Err(error) = self.delete_collection_without_cache(collection).await {
            self.trigger_collection_model_error(ModelAction::Delete, collection, error.to_string())
                .await;
            return Err(error);
        }
        self.reload_collections().await?;
        self.notify_other_processes(COLLECTIONS_MARKER_PREFIX).await;
        // Observable after-delete point (PocketBase's
        // `OnCollectionAfterDeleteSuccess`): the table and the `_collections`
        // row are gone and the cache no longer contains the collection.
        let tag = collection.name.clone();
        let mut event = CollectionEvent::new(collection.clone(), CollectionAction::Delete);
        if let Err(error) = self
            .hooks
            .on_collection_delete
            .trigger_tagged(&tag, &mut event)
            .await
        {
            tracing::warn!(collection = %tag, %error, "collection delete hook failed");
        }
        self.trigger_collection_model_success(ModelAction::Delete, collection)
            .await;
        Ok(())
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
        self.hooks.on_settings_reload.trigger(&mut event).await?;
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
        self.hooks.on_settings_reload.trigger(&mut event).await?;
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
    /// the S3 connection pool is reused between requests.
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
        let mut cache = self
            .storage_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = Some(CachedStorage {
            settings: Arc::clone(&settings),
            storage: Arc::clone(&storage),
        });
        Ok(storage)
    }

    /// Returns an [`AsyncStorage`] facade over [`App::storage`].
    ///
    /// Every call is moved to `tokio::task::spawn_blocking`, keeping axum
    /// workers free while a (possibly slow) S3 request is in flight.
    pub fn async_storage(&self) -> Result<AsyncStorage> {
        Ok(AsyncStorage::from_shared(self.storage()?))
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
    /// before any transport I/O happens. The no-hook fast path is one empty
    /// check inside [`AsyncHook::trigger`], so existing callers keep the same
    /// SMTP/MIME behavior.
    ///
    /// # Errors
    ///
    /// Returns the handler error unchanged when the hook aborts, or the
    /// transport error wrapped in [`Error::Jobs`].
    pub async fn send_mail(&self, message: Message) -> Result<()> {
        let mut event = MailerEvent::new(message);
        if let Err(error) = self.hooks.on_mailer_send.trigger(&mut event).await {
            tracing::warn!(%error, "mailer send hook failed");
            return Err(error);
        }
        self.mailer().send(&event.message).await?;
        Ok(())
    }

    /// Fires [`AppHooks::on_file_download`] before streaming a file download.
    ///
    /// The API download handler calls this after it resolved and authorized
    /// the record/file (and after the thumbnail fallback) but before reading
    /// any bytes. A handler error aborts the download; the caller maps it to
    /// PocketBase's generic `500` envelope. The event is mutable so a handler
    /// can observe the full payload, but this implementation serves the
    /// already-resolved representation (the storage abstraction has no
    /// filesystem path to replace, unlike Go's `ServedPath`).
    pub async fn trigger_file_download(&self, event: &mut FileEvent) -> Result<()> {
        if let Err(error) = self.hooks.on_file_download.trigger(event).await {
            tracing::warn!(%error, "file download hook failed");
            return Err(error);
        }
        Ok(())
    }

    /// Fires [`AppHooks::on_file_token`] after signing a file token.
    ///
    /// A handler may replace [`FileEvent::token`]; the API responds with the
    /// value left in the event. A handler error aborts the response and is
    /// mapped by the caller to PocketBase's generic `500` envelope.
    pub async fn trigger_file_token(&self, event: &mut FileEvent) -> Result<()> {
        if let Err(error) = self.hooks.on_file_token.trigger(event).await {
            tracing::warn!(%error, "file token hook failed");
            return Err(error);
        }
        Ok(())
    }

    /// Fires [`AppHooks::on_realtime_connect`] before a client is registered.
    ///
    /// The API connect handler calls this after creating the fresh client (and
    /// storing its IP metadata) but before `RealtimeSse::connect` registers it
    /// and queues `PB_CONNECT`. A handler may add subscriptions to the event; a
    /// handler error aborts the connection before registration and is mapped by
    /// the caller to PocketBase's generic `400` envelope.
    pub async fn trigger_realtime_connect(&self, event: &mut RealtimeConnectEvent) -> Result<()> {
        if let Err(error) = self.hooks.on_realtime_connect.trigger(event).await {
            tracing::warn!(%error, "realtime connect hook failed");
            return Err(error);
        }
        Ok(())
    }

    /// Fires [`AppHooks::on_realtime_subscribe`] before applying subscriptions.
    ///
    /// The API subscribe handler calls this after validating the form,
    /// resolving the client and checking the auth transition, but before the
    /// broker replaces the subscription list. A handler may replace
    /// [`RealtimeSubscribeEvent::subscriptions`]; a handler error aborts the
    /// update without changing the client and is mapped by the caller to
    /// PocketBase's generic `400` envelope.
    pub async fn trigger_realtime_subscribe(
        &self,
        event: &mut RealtimeSubscribeEvent,
    ) -> Result<()> {
        if let Err(error) = self.hooks.on_realtime_subscribe.trigger(event).await {
            tracing::warn!(%error, "realtime subscribe hook failed");
            return Err(error);
        }
        Ok(())
    }

    /// Fires [`AppHooks::on_realtime_message`] before framing an SSE message.
    ///
    /// The API stream calls this for every outgoing message (including
    /// `PB_CONNECT`) only when the slot has a handler, so the no-hook path stays
    /// byte-for-byte identical. A handler may replace the event name/payload; a
    /// handler error closes the connection without writing the frame.
    pub async fn trigger_realtime_message(&self, event: &mut RealtimeMessageEvent) -> Result<()> {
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
    pub fn hooks_mut(&mut self) -> &mut AppHooks {
        &mut self.hooks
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
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let table = table.into();
        self.trigger_other_model_before(&table, &value, action)
            .await?;
        let result = write().await;
        match &result {
            Ok(()) => {
                self.trigger_other_model_success(&table, &value, action)
                    .await;
            }
            Err(error) => {
                self.trigger_other_model_error(&table, &value, action, error.to_string())
                    .await;
            }
        }
        result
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
        self.trigger_other_model_success(&table, &value, ModelAction::Create)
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
        self.trigger_other_model_error(&table, &value, ModelAction::Create, message)
            .await;
    }

    fn other_model_before_hooks(&self, action: ModelAction) -> [&AsyncHook<ModelEvent>; 3] {
        match action {
            ModelAction::Create => [
                &self.hooks.on_model_create,
                &self.hooks.on_model_validate,
                &self.hooks.on_model_create_execute,
            ],
            ModelAction::Update => [
                &self.hooks.on_model_update,
                &self.hooks.on_model_validate,
                &self.hooks.on_model_update_execute,
            ],
            ModelAction::Delete => [
                &self.hooks.on_model_delete,
                &self.hooks.on_model_validate,
                &self.hooks.on_model_delete_execute,
            ],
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

    async fn trigger_other_model_before(
        &self,
        table: &str,
        value: &serde_json::Value,
        action: ModelAction,
    ) -> Result<()> {
        let hooks = self.other_model_before_hooks(action);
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
            hook.trigger_tagged(table, &mut event).await?;
        }
        Ok(())
    }

    async fn trigger_other_model_success(
        &self,
        table: &str,
        value: &serde_json::Value,
        action: ModelAction,
    ) {
        let hook = self.other_model_success_hook(action);
        if hook.is_empty() {
            return;
        }
        let mut event = ModelEvent::new(
            ModelValue::Other {
                table: table.to_owned(),
                value: value.clone(),
            },
            action,
        );
        if let Err(error) = hook.trigger_tagged(table, &mut event).await {
            tracing::warn!(%error, table, "other model success hook failed");
        }
    }

    async fn trigger_other_model_error(
        &self,
        table: &str,
        value: &serde_json::Value,
        action: ModelAction,
        message: String,
    ) {
        let hook = self.other_model_error_hook(action);
        if hook.is_empty() {
            return;
        }
        let mut event = ModelErrorEvent::new(
            ModelValue::Other {
                table: table.to_owned(),
                value: value.clone(),
            },
            action,
            message,
        );
        if let Err(error) = hook.trigger_tagged(table, &mut event).await {
            tracing::warn!(%error, table, "other model error hook failed");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use ferrobase_jobs::mailer::MemoryMailer;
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
        use std::sync::Mutex;

        let dir = lifecycle_dir("collection-hooks");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));

        type Seen = Arc<Mutex<Vec<(CollectionAction, String)>>>;
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));

        let created = Arc::clone(&seen);
        app.hooks_mut().on_collection_create.bind(move |event| {
            let created = Arc::clone(&created);
            let name = event.collection.name.clone();
            Box::pin(async move {
                created
                    .lock()
                    .unwrap()
                    .push((CollectionAction::Create, name));
                Ok(())
            })
        });
        let updated = Arc::clone(&seen);
        app.hooks_mut().on_collection_update.bind(move |event| {
            let updated = Arc::clone(&updated);
            let name = event.collection.name.clone();
            Box::pin(async move {
                updated
                    .lock()
                    .unwrap()
                    .push((CollectionAction::Update, name));
                Ok(())
            })
        });
        let deleted = Arc::clone(&seen);
        app.hooks_mut().on_collection_delete.bind(move |event| {
            let deleted = Arc::clone(&deleted);
            let name = event.collection.name.clone();
            Box::pin(async move {
                deleted
                    .lock()
                    .unwrap()
                    .push((CollectionAction::Delete, name));
                Ok(())
            })
        });

        app.bootstrap().await.expect("bootstrap");

        let mut collection = Collection::new_base("hook_posts");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("create collection");
        assert!(!collection.id.is_empty());
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0], (CollectionAction::Create, "hook_posts".to_owned()));
            assert_eq!(seen[0].0, CollectionAction::Create);
        }

        let old = collection.clone();
        collection.add_field(Field::text("body"));
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("update collection");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[1], (CollectionAction::Update, "hook_posts".to_owned()));
        }

        app.delete_collection(&collection)
            .await
            .expect("delete collection");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 3);
            assert_eq!(seen[2], (CollectionAction::Delete, "hook_posts".to_owned()));
        }
        assert!(app.collection("hook_posts").is_none());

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
                Ok(())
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
