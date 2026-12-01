//! Plain-data lifecycle events for the async hook layer.
//!
//! The events deliberately contain only owned, serializable-in-principle data:
//! no `&App`, no database handle and no API type. That keeps the payload
//! independent from `ferrobase-api` (which depends on this crate, never the
//! other way around) while still carrying the model the handler needs.
//!
//! Trigger points are documented on the matching [`crate::AppHooks`] fields.
//! The `at` timestamp is taken when the event is constructed, right before the
//! hook chain runs.

use chrono::{DateTime, Utc};
use ferrobase_jobs::mailer::Message;
use ferrobase_record::{Actor, Record, RequestContext};
use ferrobase_schema::Collection;

use crate::settings::SharedSettings;

/// What caused a settings reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsReloadSource {
    /// The initial settings load inside [`crate::App::bootstrap`].
    ///
    /// PocketBase's bootstrap calls `ReloadSettings`, which triggers
    /// `OnSettingsReload`, so Ferrobase fires the hook here too.
    Bootstrap,
    /// [`crate::App::reload_settings`] (for example after another process
    /// changed the `.notify` marker).
    Reload,
    /// [`crate::App::save_settings`] (a `PATCH /api/settings` request or a
    /// plugin save).
    Save,
}

/// Event fired after a new settings snapshot is published.
///
/// `old` is the snapshot that was active before the call; for bootstrap it is
/// the process default. `new` is the snapshot now returned by
/// [`crate::App::settings`].
#[derive(Debug, Clone)]
pub struct SettingsEvent {
    /// Snapshot in use before this reload.
    pub old: SharedSettings,
    /// Snapshot published by this reload.
    pub new: SharedSettings,
    /// What triggered the reload.
    pub source: SettingsReloadSource,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl SettingsEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(old: SharedSettings, new: SharedSettings, source: SettingsReloadSource) -> Self {
        Self {
            old,
            new,
            source,
            at: Utc::now(),
        }
    }
}

/// The backup operation an event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackupAction {
    /// A backup archive was created.
    Create,
    /// A backup archive was restored.
    Restore,
}

/// Event fired after a backup archive was created or restored.
///
/// `name` is the archive key (the file name stored by the backups filesystem),
/// which is the same value PocketBase exposes as `BackupEvent.Name`.
#[derive(Debug, Clone)]
pub struct BackupEvent {
    /// Archive key, for example `pb_backup_acme_20260101000000.zip`.
    pub name: String,
    /// Whether the archive was created or restored.
    pub action: BackupAction,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl BackupEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(name: impl Into<String>, action: BackupAction) -> Self {
        Self {
            name: name.into(),
            action,
            at: Utc::now(),
        }
    }
}

/// The collection lifecycle action an event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CollectionAction {
    /// A new collection was persisted.
    Create,
    /// An existing collection was persisted.
    Update,
    /// A collection (and its table) was deleted.
    Delete,
}

/// Event fired after a collection write or delete completed.
#[derive(Debug, Clone)]
pub struct CollectionEvent {
    /// The collection after the operation. For a delete this is the removed
    /// collection (the value is no longer in the cache).
    pub collection: Collection,
    /// The completed action.
    pub action: CollectionAction,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl CollectionEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(collection: Collection, action: CollectionAction) -> Self {
        Self {
            collection,
            action,
            at: Utc::now(),
        }
    }
}

/// The record lifecycle action an event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordAction {
    /// A record was created.
    Create,
    /// An existing record was updated.
    Update,
    /// A record was deleted.
    Delete,
}

/// Event fired around a record create/update/delete through the shared record
/// pipeline (HTTP record endpoints, internal writes and
/// [`ferrobase_api::record_service::RecordService`]).
///
/// The same payload is used for the before hook and the after-success hook;
/// the slot that ran identifies the phase. `record` is the submitted record for
/// the before hook and the hydrated stored record (including `expand`) for the
/// success hook.
#[derive(Debug, Clone)]
pub struct RecordEvent {
    /// The record the operation is about.
    pub record: Record,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata. For HTTP requests it is built from the request method,
    /// context, headers and submitted body; the service path has no HTTP
    /// request, so it uses the default context (PocketBase's
    /// `@request.context = default`).
    pub context: RequestContext,
    /// The lifecycle action.
    pub action: RecordAction,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RecordEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        record: Record,
        actor: Option<Actor>,
        context: RequestContext,
        action: RecordAction,
    ) -> Self {
        Self {
            record,
            actor,
            context,
            action,
            at: Utc::now(),
        }
    }
}

/// Event fired around an API record request, before the handler runs its
/// body parsing / query / row load.
///
/// This is PocketBase's API-layer request hook family
/// (`OnRecordCreateRequest`, `OnRecordUpdateRequest`, `OnRecordDeleteRequest`,
/// `OnRecordsListRequest`, `OnRecordViewRequest`), distinct from the model
/// lifecycle events ([`RecordEvent`] / [`RecordErrorEvent`]) that fire inside
/// the shared record pipeline. The slot that fired identifies the operation.
///
/// `record` is `None` for a list request and for a create request (no row
/// exists yet); for update/delete/view it carries the target id when the path
/// was already parsed. `collection` is the resolved collection the request
/// addressed and `context` is built from the HTTP request metadata. A handler
/// error aborts the request before any body is parsed, query executed or row
/// loaded; the API maps it to PocketBase's generic `500` envelope.
#[derive(Debug, Clone)]
pub struct RecordRequestEvent {
    /// The resolved collection the request addressed.
    pub collection: Collection,
    /// Known target record, or `None` when no row is identified yet.
    pub record: Option<Record>,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (method, context, headers, submitted body).
    pub context: RequestContext,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RecordRequestEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        collection: Collection,
        record: Option<Record>,
        actor: Option<Actor>,
        context: RequestContext,
    ) -> Self {
        Self {
            collection,
            record,
            actor,
            context,
            at: Utc::now(),
        }
    }
}

/// The model lifecycle action a model event refers to.
///
/// PocketBase's `ModelEvent` has no action field (the hook slot identifies the
/// phase); Ferrobase keeps the action explicit so the shared
/// [`crate::AppHooks::on_model_validate`] slot can distinguish a create from an
/// update or delete without inspecting the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelAction {
    /// A model was created.
    Create,
    /// An existing model was updated.
    Update,
    /// A model was deleted.
    Delete,
}

impl From<RecordAction> for ModelAction {
    fn from(action: RecordAction) -> Self {
        match action {
            RecordAction::Create => Self::Create,
            RecordAction::Update => Self::Update,
            RecordAction::Delete => Self::Delete,
        }
    }
}

/// The model a model lifecycle hook observes.
///
/// Ferrobase has no reflection-based `core.Model`, so this public enum names the
/// concrete model values that can flow through a save pipeline. Records and
/// collections are wired through their save/delete pipelines; request activity
/// logs use [`ModelValue::Other`] (table `_logs`); other arbitrary tables are
/// addressed by physical name and can opt into the same lifecycle through
/// [`crate::App::write_other_model`].
///
/// The `Collection` variant is large, but boxing it would make the public
/// payload surprising for a short-lived event value; the enum is moved into one
/// hook call at a time.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum ModelValue {
    /// A record from the shared record pipeline.
    Record(Record),
    /// A collection model.
    Collection(Collection),
    /// Any other table row, addressed by physical table name.
    Other {
        /// Physical table name.
        table: String,
        /// Row values as stored/submitted JSON.
        value: serde_json::Value,
    },
}

impl ModelValue {
    /// Returns the physical table name of the model.
    ///
    /// This is also the tag used by [`crate::AsyncHook::trigger_tagged`], so
    /// `bind_tagged("posts", ..)` observes the `posts` record/collection.
    #[must_use]
    pub fn table_name(&self) -> &str {
        match self {
            Self::Record(record) => record.collection().table_name(),
            Self::Collection(collection) => collection.table_name(),
            Self::Other { table, .. } => table,
        }
    }

    /// Returns the model primary key when the model exposes one.
    #[must_use]
    pub fn model_id(&self) -> &str {
        match self {
            Self::Record(record) => record.id(),
            Self::Collection(collection) => &collection.id,
            Self::Other { value, .. } => value
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        }
    }

    /// Returns the record value when this is a [`ModelValue::Record`].
    #[must_use]
    pub fn as_record(&self) -> Option<&Record> {
        match self {
            Self::Record(record) => Some(record),
            _ => None,
        }
    }

    /// Returns the collection value when this is a [`ModelValue::Collection`].
    #[must_use]
    pub fn as_collection(&self) -> Option<&Collection> {
        match self {
            Self::Collection(collection) => Some(collection),
            _ => None,
        }
    }
}

/// Event fired around a model create/update/delete.
///
/// This is Ferrobase's counterpart of PocketBase's `core.ModelEvent`
/// (`AppHooks::OnModelValidate`/`OnModelCreate`/`OnModelCreateExecute`/...).
/// The slot that fired identifies the stage; [`ModelEvent::action`] identifies
/// the operation.
///
/// The payload is the model view only (no actor or request context): model
/// hooks live below the API record hooks, exactly like PocketBase's
/// `core.Model` layer, and the [`ModelEvent::model`] value carries the data a
/// handler needs. Before/validate/execute events carry the submitted model;
/// the after-success event carries the stored model.
#[derive(Debug, Clone)]
pub struct ModelEvent {
    /// The model the operation is about.
    pub model: ModelValue,
    /// The lifecycle action.
    pub action: ModelAction,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl ModelEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(model: ModelValue, action: ModelAction) -> Self {
        Self {
            model,
            action,
            at: Utc::now(),
        }
    }

    /// Returns the model's physical table name (the hook tag).
    #[must_use]
    pub fn table_name(&self) -> &str {
        self.model.table_name()
    }
}

/// Event fired after a model save/delete failed.
///
/// This is Ferrobase's counterpart of PocketBase's `core.ModelErrorEvent`
/// (`OnModelAfterCreateError`/`OnModelAfterUpdateError`/
/// `OnModelAfterDeleteError`). `error` is the already-prepared API error
/// message; the model is the value the pipeline attempted to write (for an
/// update this includes the submitted patch, not the stored row).
#[derive(Debug, Clone)]
pub struct ModelErrorEvent {
    /// The model that could not be written/deleted.
    pub model: ModelValue,
    /// The lifecycle action that failed.
    pub action: ModelAction,
    /// Human readable error message, matching the API envelope message.
    pub error: String,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl ModelErrorEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(model: ModelValue, action: ModelAction, error: impl Into<String>) -> Self {
        Self {
            model,
            action,
            error: error.into(),
            at: Utc::now(),
        }
    }

    /// Returns the model's physical table name (the hook tag).
    #[must_use]
    pub fn table_name(&self) -> &str {
        self.model.table_name()
    }
}

/// Event fired after a record save/delete failed.
///
/// `error` is the already-prepared API error message. The record is the value
/// the pipeline attempted to write (for an update this includes the submitted
/// patch, not the stored row).
#[derive(Debug, Clone)]
pub struct RecordErrorEvent {
    /// The record that could not be written.
    pub record: Record,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RequestContext,
    /// The lifecycle action that failed.
    pub action: RecordAction,
    /// Human readable error message, matching the API envelope message.
    pub error: String,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RecordErrorEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        record: Record,
        actor: Option<Actor>,
        context: RequestContext,
        action: RecordAction,
        error: impl Into<String>,
    ) -> Self {
        Self {
            record,
            actor,
            context,
            action,
            error: error.into(),
            at: Utc::now(),
        }
    }
}

/// Event fired right before an outgoing mail message is handed to the
/// configured transport.
///
/// Mirrors PocketBase's `OnMailerSend` (`core/base.go:NewMailClient`): the
/// handler sees the fully rendered message and may replace it. The value left
/// in [`MailerEvent::message`] is the one the transport sends. Returning an
/// error aborts the send, and the error is returned to the caller (an auth
/// mail then follows its normal failure path; the settings test endpoint maps
/// it to PocketBase's `Failed to send the test email. Raw error: ...`
/// envelope).
#[derive(Debug, Clone)]
pub struct MailerEvent {
    /// Message about to be sent. Handlers may replace it.
    pub message: Message,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl MailerEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(message: Message) -> Self {
        Self {
            message,
            at: Utc::now(),
        }
    }
}

/// Reference to a stored record file.
///
/// The fields are the values PocketBase exposes through
/// `FileDownloadRequestEvent.Record`/`FileField`: the collection and record the
/// request addressed (for a view collection that is the view record, not the
/// underlying base record) and the file field/filename being served. A file
/// token event has no file field or filename, so those stay empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileRef {
    /// Collection id the request addressed.
    pub collection_id: String,
    /// Collection name the request addressed.
    pub collection_name: String,
    /// Record id the request addressed.
    pub record_id: String,
    /// File field name (`""` for a file token event).
    pub field: String,
    /// Requested filename (`""` for a file token event).
    pub filename: String,
    /// Name of the representation actually served (`<thumb>_<filename>` when a
    /// thumbnail was selected, the requested filename otherwise or `""` for a
    /// file token event). PocketBase's `FileDownloadRequestEvent.ServedName`.
    pub served_name: String,
}

impl FileRef {
    /// Creates a reference for a record, without a file field/filename.
    #[must_use]
    pub fn for_record(
        collection_id: impl Into<String>,
        collection_name: impl Into<String>,
        record_id: impl Into<String>,
    ) -> Self {
        Self {
            collection_id: collection_id.into(),
            collection_name: collection_name.into(),
            record_id: record_id.into(),
            field: String::new(),
            filename: String::new(),
            served_name: String::new(),
        }
    }

    /// Adds the file field and requested filename.
    #[must_use]
    pub fn with_file(mut self, field: impl Into<String>, filename: impl Into<String>) -> Self {
        self.field = field.into();
        self.filename = filename.into();
        self
    }

    /// Sets the name of the representation actually served.
    #[must_use]
    pub fn with_served_name(mut self, served_name: impl Into<String>) -> Self {
        self.served_name = served_name.into();
        self
    }
}

/// Event fired around a file download or file-token request.
///
/// PocketBase uses two dedicated events (`OnFileDownloadRequest` and
/// `OnFileTokenRequest`) that share the originating record; Ferrobase keeps one
/// plain-data payload and distinguishes the operation through the slot that
/// fired (`on_file_download` vs `on_file_token`) and the optional `token`
/// value:
///
/// * download: fired after the collection/record/field and protected-file
///   authorization checks, after thumbnail resolution, and before any bytes are
///   read or streamed. [`FileEvent::token`] carries the `?token=` query value
///   when present.
/// * token: fired after the short-lived JWT was signed and before the
///   `{"token": ...}` response. [`FileEvent::token`] is the signed value and a
///   handler may replace it (PocketBase's `event.Token`).
///
/// A handler error aborts the operation before streaming/responding.
#[derive(Debug, Clone)]
pub struct FileEvent {
    /// Collection/record/file the request addressed.
    pub file: FileRef,
    /// Hydrated addressed record, when it could be built.
    pub record: Option<Record>,
    /// Addressed collection snapshot.
    pub collection: Option<Collection>,
    /// Signed token for a token request, or the `?token=` query value for a
    /// protected download.
    pub token: Option<String>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl FileEvent {
    /// Builds a download event, taking the timestamp now.
    #[must_use]
    pub fn download(file: FileRef, collection: Collection, record: Option<Record>) -> Self {
        Self {
            file,
            record,
            collection: Some(collection),
            token: None,
            at: Utc::now(),
        }
    }

    /// Builds a file-token event, taking the timestamp now.
    #[must_use]
    pub fn token(
        file: FileRef,
        collection: Collection,
        record: Option<Record>,
        token: impl Into<String>,
    ) -> Self {
        Self {
            file,
            record,
            collection: Some(collection),
            token: Some(token.into()),
            at: Utc::now(),
        }
    }

    /// Adds the `?token=` query value (used by protected downloads).
    #[must_use]
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }
}

/// Event fired when a realtime SSE client is about to be registered.
///
/// Mirrors PocketBase's `OnRealtimeConnectRequest` (`RealtimeConnectRequestEvent`):
/// the client exists, its IP metadata is populated and the SSE headers are
/// about to be returned, but the broker does not know the client yet. A handler
/// error aborts the connect before registration, so no dangling client is
/// left behind (PocketBase returns the generic `400` envelope for a raw hook
/// error).
///
/// `subscriptions` is empty for a fresh connection; a handler may add entries
/// and they are applied before the stream starts, matching PocketBase's
/// mutable client.
#[derive(Debug, Clone)]
pub struct RealtimeConnectEvent {
    /// Id of the client that is about to connect.
    pub client_id: String,
    /// Subscriptions the client starts with (empty by default).
    pub subscriptions: Vec<String>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RealtimeConnectEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(client_id: impl Into<String>, subscriptions: Vec<String>) -> Self {
        Self {
            client_id: client_id.into(),
            subscriptions,
            at: Utc::now(),
        }
    }
}

/// Event fired when a realtime client updates its subscriptions.
///
/// Mirrors PocketBase's `OnRealtimeSubscribeRequest`
/// (`RealtimeSubscribeRequestEvent`): the form was validated, the client was
/// resolved and the auth transition was checked, but the new list has not been
/// applied. A handler may replace [`RealtimeSubscribeEvent::subscriptions`];
/// the resulting list is what the broker stores (and replaces **all** previous
/// subscriptions, like `POST /api/realtime`). A handler error aborts the update
/// and leaves the client's current subscriptions untouched.
#[derive(Debug, Clone)]
pub struct RealtimeSubscribeEvent {
    /// Id of the client whose subscriptions are changing.
    pub client_id: String,
    /// Submitted subscriptions; handlers may replace the list.
    pub subscriptions: Vec<String>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RealtimeSubscribeEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(client_id: impl Into<String>, subscriptions: Vec<String>) -> Self {
        Self {
            client_id: client_id.into(),
            subscriptions,
            at: Utc::now(),
        }
    }
}

/// Event fired before a realtime SSE frame is written to a client.
///
/// Mirrors PocketBase's `OnRealtimeMessageSend` (`RealtimeMessageEvent`). It
/// fires for every outgoing frame, including the initial `PB_CONNECT` message
/// and every subscription broadcast. [`RealtimeMessageEvent::name`] is the SSE
/// `event:` value (the raw subscription string for record broadcasts) and
/// [`RealtimeMessageEvent::message`] is the `data:` JSON payload; a handler may
/// replace either one. A handler error closes the connection without writing
/// the frame (PocketBase's message-send abort path).
#[derive(Debug, Clone)]
pub struct RealtimeMessageEvent {
    /// Id of the client the frame is for.
    pub client_id: String,
    /// Subscriptions the client had when the frame was queued, sorted by name.
    pub subscriptions: Vec<String>,
    /// SSE event name (PocketBase's `Message.Name`); handlers may replace it.
    pub name: String,
    /// SSE data payload (PocketBase's `Message.Data`, UTF-8 JSON); handlers may
    /// replace it.
    pub message: String,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RealtimeMessageEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        client_id: impl Into<String>,
        subscriptions: Vec<String>,
        name: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            subscriptions,
            name: name.into(),
            message: message.into(),
            at: Utc::now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ferrobase_schema::{Collection, Field};

    use super::*;

    #[test]
    fn collection_event_carries_the_saved_model() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let event = CollectionEvent::new(collection.clone(), CollectionAction::Update);

        assert_eq!(event.collection, collection);
        assert_eq!(event.action, CollectionAction::Update);
    }

    #[test]
    fn model_event_exposes_the_model_view_and_table_name() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let mut record = Record::new(Arc::new(collection.clone()));
        record.set_id("post1");
        record.set("title", "Hello");

        let event = ModelEvent::new(ModelValue::Record(record.clone()), ModelAction::Create);
        assert_eq!(event.action, ModelAction::Create);
        assert_eq!(event.table_name(), "posts");
        assert_eq!(event.model.model_id(), "post1");
        assert_eq!(
            event.model.as_record().map(|value| value.get_str("title")),
            Some("Hello".to_owned())
        );
        assert!(event.model.as_collection().is_none());

        let collection_event = ModelEvent::new(
            ModelValue::Collection(collection.clone()),
            ModelAction::Update,
        );
        assert_eq!(collection_event.table_name(), "posts");
        assert_eq!(collection_event.model.model_id(), collection.id);
        assert_eq!(
            collection_event
                .model
                .as_collection()
                .map(|value| value.name.as_str()),
            Some("posts")
        );
    }

    #[test]
    fn model_value_other_addresses_an_arbitrary_table_row() {
        let value = ModelValue::Other {
            table: "custom_rows".to_owned(),
            value: serde_json::json!({"id": "row1"}),
        };
        assert_eq!(value.table_name(), "custom_rows");
        assert_eq!(value.model_id(), "row1");
        assert!(value.as_record().is_none());

        let missing = ModelValue::Other {
            table: "custom_rows".to_owned(),
            value: serde_json::Value::Null,
        };
        assert_eq!(missing.model_id(), "");
    }

    #[test]
    fn model_error_event_carries_the_failed_model_and_message() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let mut record = Record::new(Arc::new(collection));
        record.set_id("post1");

        let event = ModelErrorEvent::new(
            ModelValue::Record(record),
            ModelAction::Delete,
            "Failed to delete record.",
        );
        assert_eq!(event.action, ModelAction::Delete);
        assert_eq!(event.error, "Failed to delete record.");
        assert_eq!(event.table_name(), "posts");
        assert_eq!(event.model.model_id(), "post1");
    }

    #[test]
    fn record_event_carries_actor_context_and_action() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let record = Record::new(Arc::new(collection));
        let context = RequestContext::default();
        let event = RecordEvent::new(
            record,
            Some(Actor::superuser()),
            context.clone(),
            RecordAction::Create,
        );

        assert_eq!(event.action, RecordAction::Create);
        assert_eq!(event.actor, Some(Actor::superuser()));
        assert_eq!(event.context, context);
    }

    #[test]
    fn record_request_event_carries_collection_actor_and_context() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let mut record = Record::new(Arc::new(collection.clone()));
        record.set_id("post1");
        let context = RequestContext::new("PATCH", "/api/collections/posts/records/post1");
        let event = RecordRequestEvent::new(
            collection.clone(),
            Some(record),
            Some(Actor::superuser()),
            context.clone(),
        );

        assert_eq!(event.collection.name, "posts");
        assert_eq!(
            event.record.as_ref().map(|record| record.id()),
            Some("post1")
        );
        assert_eq!(event.actor, Some(Actor::superuser()));
        assert_eq!(event.context.method, "PATCH");
        assert_eq!(event.context.path, "/api/collections/posts/records/post1");
    }

    #[test]
    fn settings_event_exposes_old_and_new_snapshots() {
        let old = Arc::new(crate::settings::Settings::default());
        let mut new_settings = (*old).clone();
        new_settings.meta.app_name = "Changed".to_owned();
        let new = Arc::new(new_settings);

        let event = SettingsEvent::new(
            Arc::clone(&old),
            Arc::clone(&new),
            SettingsReloadSource::Save,
        );
        assert_eq!(event.old.meta.app_name, old.meta.app_name);
        assert_eq!(event.new.meta.app_name, "Changed");
        assert_eq!(event.source, SettingsReloadSource::Save);
    }

    #[test]
    fn mailer_event_owns_a_plain_message_clone() {
        let message = Message::new()
            .with_from("support@example.com")
            .with_to("user@example.com")
            .with_subject("Hello");
        let event = MailerEvent::new(message.clone());

        assert_eq!(event.message.to[0].address, "user@example.com");
        assert_eq!(event.message.subject, "Hello");

        // The event payload is independent from the original value.
        let changed = message.with_subject("Changed");
        assert_eq!(changed.subject, "Changed");
        assert_eq!(event.message.subject, "Hello");
    }

    #[test]
    fn file_event_carries_the_addressed_file_and_token() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::file("doc", 0));
        let file = FileRef::for_record(&collection.id, &collection.name, "post1")
            .with_file("doc", "notes.txt")
            .with_served_name("100x100_notes.txt");
        let event = FileEvent::download(file.clone(), collection.clone(), None)
            .with_token(Some("download-token".to_owned()));

        assert_eq!(event.file, file);
        assert_eq!(event.file.field, "doc");
        assert_eq!(event.file.filename, "notes.txt");
        assert_eq!(event.file.served_name, "100x100_notes.txt");
        assert_eq!(event.collection.expect("collection").name, "posts");
        assert_eq!(event.token.as_deref(), Some("download-token"));

        let token_event = FileEvent::token(file, collection, None, "signed-token".to_owned());
        assert_eq!(token_event.token.as_deref(), Some("signed-token"));
    }

    #[test]
    fn realtime_connect_event_is_plain_and_mutable() {
        let mut event = RealtimeConnectEvent::new("client-1", Vec::new());
        assert_eq!(event.client_id, "client-1");
        assert!(event.subscriptions.is_empty());

        event.subscriptions.push("users/*".to_owned());
        assert_eq!(event.subscriptions, vec!["users/*".to_owned()]);
    }

    #[test]
    fn realtime_subscribe_event_exposes_the_mutable_replacement_list() {
        let mut event = RealtimeSubscribeEvent::new(
            "client-1",
            vec!["posts/1".to_owned(), "@oauth2".to_owned()],
        );
        assert_eq!(event.client_id, "client-1");
        assert_eq!(event.subscriptions.len(), 2);

        event.subscriptions = vec!["users/*".to_owned()];
        assert_eq!(event.subscriptions, vec!["users/*".to_owned()]);
    }

    #[test]
    fn realtime_message_event_can_replace_name_and_payload() {
        let mut event = RealtimeMessageEvent::new(
            "client-1",
            vec!["posts/*".to_owned()],
            "posts/*",
            r#"{"record":{"id":"1"},"action":"create"}"#,
        );
        assert_eq!(event.client_id, "client-1");
        assert_eq!(event.subscriptions, vec!["posts/*".to_owned()]);
        assert_eq!(event.name, "posts/*");
        assert!(event.message.contains("\"action\":\"create\""));

        event.name = "custom".to_owned();
        event.message = "{\"hooked\":true}".to_owned();
        assert_eq!(event.name, "custom");
        assert_eq!(event.message, "{\"hooked\":true}");
    }
}
