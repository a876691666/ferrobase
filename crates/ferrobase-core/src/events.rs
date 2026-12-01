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
}
