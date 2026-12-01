//! Shared `on_record_*` hook trigger points.
//!
//! The record lifecycle hooks live on [`ferrobase_core::AppHooks`] and are
//! triggered from the **shared** record pipeline instead of one caller:
//!
//! - HTTP `POST /api/collections/{collection}/records` (the handler's inline
//!   create pipeline) and the internal create helper,
//! - [`crate::records::update_record_with_rules`] (HTTP `PATCH`/`PUT` and
//!   [`crate::record_service::RecordService::save`]),
//! - [`crate::records::delete_record_with_rules`] (HTTP `DELETE` and
//!   [`crate::record_service::RecordService::delete`]).
//!
//! Keeping the trigger in the pipeline is what makes the hooks fire exactly
//! once per operation for both the HTTP and the Rust service path; callers only
//! translate the returned [`ApiError`].
//!
//! # Stages
//!
//! The stages mirror PocketBase's model lifecycle:
//!
//! | Slot | Stage |
//! |---|---|
//! | `on_record_create` | after the submitted data was prepared and an id assigned, before the create rule and validation |
//! | `on_record_create_success` | after the row was written, hydrated, expanded and broadcast |
//! | `on_record_create_error` | on any failure after the before slot (rule, validation, write) |
//! | `on_record_update` | after the `nil`-rule gate and the submitted patch is known, before the update rule and validation |
//! | `on_record_update_success` | after the row was written, hydrated, expanded and broadcast |
//! | `on_record_update_error` | on any failure after the before slot |
//! | `on_record_delete` | after the `nil`-rule gate, before the delete rule and the row load |
//! | `on_record_delete_success` | after the cascade committed and the realtime effects were dispatched |
//! | `on_record_delete_error` | on any failure after the before slot |
//!
//! A before-hook error aborts the operation and fires the matching error hook,
//! exactly like a PocketBase before hook returning an error. The caller turns
//! that into the generic `500 Something went wrong while processing your
//! request.` envelope. Success/error hook errors are logged only: the row is
//! already committed (success) or the original error must not be masked
//! (error).
//!
//! # Event payload
//!
//! Events carry a [`ferrobase_record::Record`] hydrated from the row map (the
//! submitted values for before/error, the stored row including `expand` for
//! success), the [`Actor`] derived from the request's [`AuthContext`] and a
//! [`RequestContext`] built from [`RequestInfo`]. `collectionId`/`collectionName`
//! are API-only helper keys and are stripped before hydration.

use std::sync::Arc;

use ferrobase_core::{
    App, AsyncHook, RecordAction, RecordErrorEvent, RecordEvent, RecordRequestEvent,
};
use ferrobase_record::{Actor, Record, RequestContext};
use ferrobase_schema::Collection;
use serde_json::{Map, Value};

use crate::auth::AuthContext;
use crate::error::ApiError;
use crate::records::RequestInfo;

/// The generic 500 message PocketBase returns when a before hook fails.
pub(crate) const GENERIC_INTERNAL_ERROR: &str =
    "Something went wrong while processing your request.";

/// Maps the API auth context onto the record crate's plain actor.
///
/// `ferrobase-record` must not depend on `ferrobase-api` (or `ferrobase-auth`),
/// so the event carries the neutral [`Actor`] shape.
pub(crate) fn actor_from_auth(auth: Option<&AuthContext>) -> Option<Actor> {
    auth.map(|context| Actor {
        id: context.record.id.clone(),
        collection: context.record.collection_name.clone(),
        is_superuser: context.record.is_superuser(),
    })
}

/// Builds the event request metadata from an HTTP [`RequestInfo`].
///
/// The service path has no request, so [`RequestContext::default`] is used
/// there (PocketBase's `@request.context = default`). `path` is not retained by
/// [`RequestInfo`] and therefore stays the default `/`.
pub(crate) fn request_context(
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> RequestContext {
    let actor = actor_from_auth(auth);
    let mut context = match request {
        Some(info) => RequestContext {
            method: info.method.clone().unwrap_or_else(|| "GET".to_owned()),
            context: info.context.clone(),
            body: info.body.clone().map(Value::Object),
            headers: info.headers.clone(),
            ..RequestContext::default()
        },
        None => RequestContext::default(),
    };
    context.actor = actor;
    context
}

/// Builds a [`Record`] from submitted values for a before/error event.
///
/// The record is *not* marked as persisted (its original snapshot stays empty),
/// matching PocketBase's submitted model at the before stage. Returns `None`
/// when the map cannot be hydrated (for example a malformed `expand` value);
/// the caller logs and skips the hook rather than failing the write.
pub(crate) fn submitted_record(
    collection: &Collection,
    values: &Map<String, Value>,
) -> Option<Record> {
    let mut data = values.clone();
    data.remove("collectionId");
    data.remove("collectionName");
    let mut record = Record::new(Arc::new(collection.clone()));
    match record.load(data) {
        Ok(()) => Some(record),
        Err(error) => {
            tracing::warn!(%error, collection = %collection.name, "record hook hydration failed");
            None
        }
    }
}

/// Builds a [`Record`] from a stored row for a success hook.
///
/// Unlike [`submitted_record`] this marks the data as the original snapshot,
/// like any other record loaded from the database.
pub(crate) fn stored_record(
    collection: &Collection,
    values: &Map<String, Value>,
) -> Option<Record> {
    let mut data = values.clone();
    data.remove("collectionId");
    data.remove("collectionName");
    match Record::from_data(Arc::new(collection.clone()), data) {
        Ok(record) => Some(record),
        Err(error) => {
            tracing::warn!(%error, collection = %collection.name, "record hook hydration failed");
            None
        }
    }
}

fn before_hook(app: &App, action: RecordAction) -> &AsyncHook<RecordEvent> {
    let hooks = app.hooks();
    match action {
        RecordAction::Create => &hooks.on_record_create,
        RecordAction::Update => &hooks.on_record_update,
        RecordAction::Delete => &hooks.on_record_delete,
    }
}

fn success_hook(app: &App, action: RecordAction) -> &AsyncHook<RecordEvent> {
    let hooks = app.hooks();
    match action {
        RecordAction::Create => &hooks.on_record_create_success,
        RecordAction::Update => &hooks.on_record_update_success,
        RecordAction::Delete => &hooks.on_record_delete_success,
    }
}

fn error_hook(app: &App, action: RecordAction) -> &AsyncHook<RecordErrorEvent> {
    let hooks = app.hooks();
    match action {
        RecordAction::Create => &hooks.on_record_create_error,
        RecordAction::Update => &hooks.on_record_update_error,
        RecordAction::Delete => &hooks.on_record_delete_error,
    }
}

/// Triggers the before slot for `action`.
///
/// A handler error aborts the operation: the matching error hook is fired with
/// the (possibly handler-mutated) event record and the caller receives the
/// generic `500`.
pub(crate) async fn trigger_before(
    app: &App,
    action: RecordAction,
    collection: &str,
    record: Record,
    actor: Option<Actor>,
    context: RequestContext,
) -> Result<(), ApiError> {
    let hook = before_hook(app, action);
    if hook.is_empty() {
        return Ok(());
    }
    let mut event = RecordEvent::new(record, actor, context, action);
    match hook.trigger_tagged(collection, &mut event).await {
        Ok(()) => Ok(()),
        Err(hook_error) => {
            tracing::warn!(%hook_error, ?action, collection, "record before hook failed");
            trigger_error(
                app,
                action,
                collection,
                event.record,
                event.actor,
                event.context,
                GENERIC_INTERNAL_ERROR,
            )
            .await;
            Err(ApiError::internal(GENERIC_INTERNAL_ERROR))
        }
    }
}

/// Triggers the after-success slot.
///
/// The row is already committed, so a handler error is logged and the write
/// still reports success.
pub(crate) async fn trigger_success(
    app: &App,
    action: RecordAction,
    collection: &str,
    record: Record,
    actor: Option<Actor>,
    context: RequestContext,
) {
    let hook = success_hook(app, action);
    if hook.is_empty() {
        return;
    }
    let mut event = RecordEvent::new(record, actor, context, action);
    if let Err(error) = hook.trigger_tagged(collection, &mut event).await {
        tracing::warn!(%error, ?action, collection, "record success hook failed");
    }
}

/// Triggers the after-error slot with the already-prepared API error message.
///
/// A handler error is logged and never masks the original failure.
pub(crate) async fn trigger_error(
    app: &App,
    action: RecordAction,
    collection: &str,
    record: Record,
    actor: Option<Actor>,
    context: RequestContext,
    message: impl Into<String>,
) {
    let hook = error_hook(app, action);
    if hook.is_empty() {
        return;
    }
    let mut event = RecordErrorEvent::new(record, actor, context, action, message);
    if let Err(error) = hook.trigger_tagged(collection, &mut event).await {
        tracing::warn!(%error, ?action, collection, "record error hook failed");
    }
}

/// The API-layer record request hooks.
///
/// These are PocketBase's `OnRecord*Request` / `OnRecordsListRequest` events.
/// They fire at the start of the HTTP record handlers, before body parsing,
/// query parsing or row loading, and are independent from the model lifecycle
/// [`RecordAction`] hooks above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestAction {
    /// `POST /api/collections/{collection}/records`.
    Create,
    /// `PATCH /api/collections/{collection}/records/{id}`.
    Update,
    /// `DELETE /api/collections/{collection}/records/{id}`.
    Delete,
    /// `GET /api/collections/{collection}/records`.
    List,
    /// `GET /api/collections/{collection}/records/{id}`.
    View,
}

pub(crate) fn request_hook(app: &App, action: RequestAction) -> &AsyncHook<RecordRequestEvent> {
    let hooks = app.hooks();
    match action {
        RequestAction::Create => &hooks.on_record_create_request,
        RequestAction::Update => &hooks.on_record_update_request,
        RequestAction::Delete => &hooks.on_record_delete_request,
        RequestAction::List => &hooks.on_records_list_request,
        RequestAction::View => &hooks.on_record_view_request,
    }
}

/// Triggers an API request hook before the handler parses or loads anything.
///
/// The record payload is built lazily, so the no-handler path keeps its exact
/// pre-hook cost. A handler error aborts the request: the caller turns it into
/// PocketBase's generic `500` envelope without parsing the body, running the
/// query or loading the row.
pub(crate) async fn trigger_request(
    app: &App,
    action: RequestAction,
    collection: &Collection,
    record: impl FnOnce() -> Option<Record>,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<(), ApiError> {
    let hook = request_hook(app, action);
    if hook.is_empty() {
        return Ok(());
    }
    let mut event = RecordRequestEvent::new(
        collection.clone(),
        record(),
        actor_from_auth(auth),
        request_context(auth, request),
    );
    match hook.trigger_tagged(&collection.name, &mut event).await {
        Ok(()) => Ok(()),
        Err(hook_error) => {
            tracing::warn!(%hook_error, ?action, collection = %collection.name, "record request hook failed");
            Err(ApiError::internal(GENERIC_INTERNAL_ERROR))
        }
    }
}
