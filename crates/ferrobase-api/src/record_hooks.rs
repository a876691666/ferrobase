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
//! The stages mirror PocketBase's record lifecycle. The per-operation order is
//! **validate → before → model → execute → write → success/error → enrich**:
//!
//! | Slot | Stage |
//! |---|---|
//! | `on_record_create` | after the submitted data was prepared and an id assigned, before the create rule and validation |
//! | `on_record_update` | after the update query hook loaded the row and the submitted patch was loaded onto it (`form.Load(data)`), before validation; `event.record` is the merged record and its `original()` is the old row |
//! | `on_record_delete` | after the `nil`-rule gate, before the delete rule and the row load |
//! | `on_record_validate` | create/update only: immediately after `on_model_validate` and before the schema validation pass (the hook sees the bcrypt password hash; the schema pass sees the plain value) |
//! | `on_record_create_execute` | create only: after validation succeeded and immediately before the INSERT |
//! | `on_record_update_execute` | update only: after validation succeeded and immediately before the UPDATE |
//! | `on_record_delete_execute` | delete only: after the row was loaded, before the delete transaction and relation cascade |
//! | `on_record_create_success` | after the row was written, hydrated, expanded and broadcast |
//! | `on_record_update_success` | after the row was written, hydrated, expanded and broadcast |
//! | `on_record_delete_success` | after the cascade committed and the realtime effects were dispatched |
//! | `on_record_create_error` / `on_record_update_error` / `on_record_delete_error` | on any failure after the before slot (rule, validation, execute, write, or the query hooks below) |
//! | `on_record_enrich` | after the response record was hydrated, expanded, visibility-filtered and field-picked, immediately before serialization (list: once per record) |
//!
//! A handler may mutate `event.record` in the **before** and **execute** slots,
//! and the mutation is applied to the values the pipeline writes: PocketBase
//! hands every slot the same `*core.Record` the model save persists
//! (`core/record_model.go:75-90` syncs each `OnRecord*` event with its
//! `OnModel*` counterpart), so `e.Record.Set(...)` inside
//! `OnRecordCreate`/`OnRecordUpdate` is part of the stored row. The before slot
//! returns the event's (possibly mutated) record, which the caller writes back
//! into the prepared values **and** keeps for the later model slots and the
//! after-error event; the execute slot runs last, on a record hydrated from
//! those values, so an execute mutation wins over a before mutation of the same
//! field (PocketBase's order). A delete has no row to update, so its mutation
//! reaches the later delete events only (model delete execute, record delete
//! execute, success/error); the relation cascade keeps deleting the row it
//! loaded. An `enrich` handler may mutate `event.record` too, but that mutation
//! reaches the response JSON only and is never persisted.
//!
//! The model slots (`on_model_*`, PocketBase's `OnModel*`) fire **in addition**
//! at the matching stages below the record slots:
//!
//! | Model slot | Stage |
//! |---|---|
//! | `on_model_create` / `on_model_update` / `on_model_delete` | right after the matching `on_record_*` before slot, before validation |
//! | `on_model_validate` | immediately before the record validate slot and the schema validation pass (create and update) |
//! | `on_model_create_execute` / `on_model_update_execute` | after validation succeeded, **before** the matching record execute slot; a **chain** whose terminal default is the record execute slot plus the INSERT/UPDATE |
//! | `on_model_delete_execute` | after the row was loaded, **before** the record delete execute slot; a **chain** whose terminal default is the record delete execute chain plus the row delete/cascade (see "Delete execute chains") |
//! | `on_model_after_create_success` / `on_model_after_update_success` / `on_model_after_delete_success` | after the commit/broadcast, **after** the record success slot (PocketBase binds the record success proxy at `-99` on the model chain — `core/record_model.go:112`, `:184`, `:256` — and `tools/hook/hook.go:98-100` runs handlers in ascending priority) |
//! | `on_model_after_create_error` / `on_model_after_update_error` / `on_model_after_delete_error` | on any failure after the model before slot, **after** the record error slot (the same `-99` record proxy rule on the error chain, `core/record_model.go:130`, `:202`, `:274`) |
//!
//! Every model slot is tagged with the model's PocketBase tags; for the record
//! pipeline that is `[collection.name, collection.id]` (see [`model_event_tags`]).
//!
//! # Delete execute chains
//!
//! `on_model_delete_execute` and `on_record_delete_execute` are PocketBase
//! **chains**, not observe-only slots. PocketBase's `App.Delete` nests the
//! delete's remainder inside `OnModelDeleteExecute` (`core/db.go:117-129`), and
//! the record proxy nests `OnRecordDeleteExecute` inside it with the row delete
//! plus `cascadeRecordDelete` as its terminal default
//! (`core/record_model.go:436-448`, `:1490-1513`). The Ferrobase pipeline keeps
//! the same nesting through [`trigger_model_delete_execute`] and
//! [`trigger_delete_execute`]: the model chain's default runs the record chain,
//! whose default runs the row delete, the relation cascade and the realtime
//! dispatch.
//!
//! A handler that returns without `next()` stops its chain, so the default never
//! runs and the row **survives**. `App.Delete` still reports success in Go (the
//! handler stopped the chain, it did not fail), so the HTTP `DELETE` answers its
//! normal `204 No Content` and the success slots fire with the record the events
//! carried — a skip is a silent no-op, not an error. A handler error after
//! `next()` still aborts with the record-model `400` even though the row may
//! already be deleted, exactly like Go's propagated `e.Next()` error.
//!
//! All of these slots are PocketBase chains (`core/db.go:252-336`): the root
//! create/update/delete chain's terminal default is the rest of the save (rule,
//! validation, execute, SQL), `OnModelValidate`'s default is the field
//! validation pass (stopping it skips validation but the save continues), and
//! the execute slots' default owns the statement. A handler that returns
//! without `event.next()` writes nothing while the operation still reports
//! success (Go's `Save` returning the handler's `nil`). See
//! [`trigger_model_chain`].
//!
//! # Query hooks
//!
//! The four query hooks are PocketBase's `OnRecordsListQuery` /
//! `OnRecord{View,Update,Delete}Query`. They fire before the SQL runs and are
//! **chains** ([`trigger_list_query`] / [`trigger_query`]): the query execution
//! — both the page and the count for a list, the point read for a single record
//! — is the chain's terminal `default`, so a handler decides with
//! [`ferrobase_core::ChainEvent::next`] (`e.Next()`) whether the read runs. A
//! handler that returns without `next()` stops the chain: no statement is built
//! and no row is read, and the endpoint answers Go's un-written `200 OK` with an
//! empty body ([`default_skipped_response`]). The list hook receives the **real**
//! [`SelectQuery`] the endpoint is about to execute (plus the owned field
//! resolver) and may narrow, re-order, limit/offset it; a `next()` after the
//! mutation executes the read with it, so a narrowed filter narrows both the
//! page and its total. The single-record hooks receive the same kind of handle
//! for their point read: the collection rule and the `id` predicate are part of
//! the built query, so a handler may narrow/re-order it but cannot escape the
//! rule scope; the default read executes the handle a handler left at `next()`
//! time and a condition that matches no row follows the operation's normal
//! `404`. Every hook keeps the legacy condition/sort accessors working, with the
//! query handle winning when both are used, and a mutation after `next()` no
//! longer reaches the executed read (the default took the handle at `next()`
//! time, PocketBase's ordering).
//!
//! | Slot | Stage | Error |
//! |---|---|---|
//! | `on_records_list_query` | after the page/count query was built, before it runs (once per list request) | generic `400` |
//! | `on_record_view_query` | after the view rule was resolved, before the point-read SELECT | PocketBase `recordFetchError` → normal `404` |
//! | `on_record_update_query` | in [`crate::records::update_record_with_rules`] (HTTP `PATCH` **and** `RecordService::save`), before the row lookup | `404` |
//! | `on_record_delete_query` | in [`crate::records::delete_record_with_rules`] (HTTP `DELETE` **and** `RecordService::delete`), before the row lookup | `404` |
//!
//! The update/delete query triggers live in the shared pipelines on purpose: the
//! HTTP handler and the Rust service share one trigger point and never fire
//! twice. The service path has no HTTP request, so its event context is
//! [`RequestContext::default`] (PocketBase's `@request.context = default`).
//! Because the query happens before the save in those pipelines, a query-hook
//! error also flows through the operation's normal error branch (the record and
//! model error slots see the same fetch failure a missing row produces). A
//! handler that stops the chain before `next()` skips the read entirely: the HTTP
//! endpoints answer the un-written `200 OK` and nothing is read or written, while
//! the shared service entry ([`crate::record_service::RecordService::save`] /
//! `delete`) reports the normal `404` — a `Result`-returning pipeline has no way
//! to express an empty response, and "the chain never reached the row lookup" is
//! the closest existing envelope.
//!
//! A before/validate/execute-hook error — on a record slot **or** a model slot —
//! aborts the operation and fires the matching model error hook (and the record
//! error hook), exactly like a PocketBase before hook returning an error. Every
//! trigger point maps the handler error through the unified
//! [`crate::hook_errors::hook_error`]: a typed [`ferrobase_core::Error::Api`]
//! keeps its own status/message/`data` (Go's `e.ForbiddenError()`), any other
//! error becomes PocketBase's record-model envelope — `400` with `Failed to
//! create record.` / `Failed to update record.` / `Failed to delete record.
//! Make sure that the record is not part of a required relation reference.`
//! ([`crate::hook_errors::record_hook_error`]). Both **event** payloads
//! ([`ModelErrorEvent::error`] and [`RecordErrorEvent::error`]) are the raw hook
//! error (`boom`, or the typed message), not that envelope: PocketBase passes
//! the after-error handlers the original error (`event.Error = err` in
//! `core/record_model.go`). See [`error_event_message`]. An enrich-hook error
//! aborts the response with the `500` `Failed to enrich record(s).` unless it is
//! typed. A list-query error is the generic `400`; the single-record query hooks
//! map to the normal `404`. Success/error hook errors are logged only: the row is
//! already committed (success) or the original error must not be masked (error).
//!
//! # Event payload
//!
//! Events carry a [`ferrobase_record::Record`] hydrated from the row map (the
//! submitted values for before/error, the stored row including `expand` for
//! success/enrich), the [`Actor`] derived from the request's [`AuthContext`] and
//! a [`RequestContext`] built from [`RequestInfo`]. `collectionId`/`collectionName`
//! are API-only helper keys and are stripped before hydration.
//!
//! [`RecordErrorEvent::error`] and [`ModelErrorEvent::error`] carry the pipeline
//! failure text: the handler text for a before/validate/execute abort (record or
//! model slot), the operation envelope for every other failure (rule denial,
//! schema validation, missing row). A database failure additionally exposes the
//! original driver text on [`RecordErrorEvent::raw`] /
//! [`ModelErrorEvent::raw`] (`sqlite error: UNIQUE constraint failed: ...`), so
//! a handler can log why SQLite refused the write while the response keeps its
//! envelope. See [`error_event_raw`].
//!
//! Every record-domain trigger matches the two PocketBase record tags —
//! `[collection.name, collection.id]` (`core/record_model.go:599-602`) — so a
//! handler bound with either tag observes the same event exactly once:
//!
//! - the observe-only slots (`before`/`success`/`error`/`validate`, the
//!   create/update `execute` slots, `enrich`, the list and view request slots)
//!   call [`ferrobase_core::AsyncHook::trigger_tagged_any`] with both tags, the
//!   id being read off the event record's collection handle (PocketBase's
//!   `Record.HookTags()`; `TaggedHook.CanTriggerOn`, `tools/hook/tagged.go:40-67`);
//! - the chained slots (write request, query, record mailer, and the model +
//!   record delete execute pair) pass both tags to
//!   [`ferrobase_core::AsyncHook::trigger_chain_tagged_any`].
//!
//! A trigger that only receives the collection **name** (`before`/`success`/
//! `error`) resolves the id from the event's own record, and falls back to the
//! name tag when that record has no usable collection id.
//!
//! The model slots (`on_model_*`, including the internal/service path) match
//! the same two tags when their model is a record: PocketBase's
//! `baseModelEventData.Tags()` delegates to `Model.HookTags()` for a model that
//! implements `HookTagger` (`core/events.go:31-41`) and `Record.HookTags()` is
//! `[collection.Name, collection.Id]` (`core/record_model.go:599-602`), so a
//! handler bound with either the collection name or its id observes the event
//! exactly once (see [`model_event_tags`]). A non-record model — and a record
//! whose collection handle has no id — falls back to the physical table name,
//! PocketBase's non-`HookTagger` branch (`core/events.go:40`).
//!
//! # Request hook chains
//!
//! The three write request slots (`on_record_{create,update,delete}_request`)
//! are PocketBase **chains** (`apis/record_crud.go:374`/`:515`/`:622`): the
//! endpoint's own pipeline is appended as the terminal element through
//! [`trigger_request_chain`], and a handler decides with
//! [`ferrobase_core::ChainEvent::next`] (`e.Next()`) whether it runs. A handler
//! that returns without calling `next()` stops the chain, so no body is parsed,
//! no rule/validation runs and nothing is written; the request answers Go's
//! un-written `200 OK` with an empty body ([`default_skipped_response`]). The list
//! and view **request** slots keep the observe-only trigger, and the model
//! lifecycle stages are untouched by the request chain; the four query hooks are
//! chained separately (see "Query hooks" above), with the SQL read as their
//! terminal element.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::response::IntoResponse;
use ferrobase_core::{
    App, AsyncHook, BoxHookFuture, ChainEvent, HookOutcome, ModelAction, ModelErrorEvent,
    ModelEvent, ModelValue, RecordAction, RecordEnrichEvent, RecordErrorEvent, RecordEvent,
    RecordQueryEvent, RecordRequestEvent, RecordsListQueryEvent,
};
use ferrobase_dbx::{RawExpr, SelectQuery};
use ferrobase_record::{Actor, Record, RequestContext};
use ferrobase_schema::{Collection, OwnedRecordFilterResolver};
use serde_json::{Map, Value};

use crate::auth::AuthContext;
use crate::error::ApiError;
use crate::hook_errors::{
    HookStage, driver_error_text, hook_abort_text, hook_error as map_hook_error, response_override,
};
use crate::records::RequestInfo;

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

/// Builds a [`Record`] from submitted values for a **create** before event.
///
/// The record is *not* marked as persisted (its original snapshot stays empty),
/// matching PocketBase's `core.NewRecord` submitted model at the create before
/// stage. An update before event instead hands the handler the loaded row with
/// the patch applied ([`merged_update_record`]), whose `original()` is the old
/// row. Returns `None` when the map cannot be hydrated (for example a malformed
/// `expand` value); the caller logs and skips the hook rather than failing the
/// write.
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

/// Builds the update before-event record: the stored row with the submitted
/// patch loaded on top.
///
/// This mirrors PocketBase's update flow, which eager-loads the record with
/// `FindRecordById` and then calls `form.Load(data)`
/// (`apis/record_crud.go:453-490`, `forms/record_upsert.go:89`) before
/// `OnRecordUpdate` fires inside the save. The stored record is cloned, so its
/// original snapshot survives the patch load: `Record::original()` then returns
/// the old row exactly like Go's `e.Record.Original()` (and a field the patch
/// does not mention keeps its stored value instead of the empty placeholder a
/// patch-only record would show).
///
/// Returns `None` when the map cannot be hydrated (for example a malformed
/// `expand` value); the caller logs and skips the hook rather than failing the
/// write, matching [`submitted_record`].
pub(crate) fn merged_update_record(
    collection: &Collection,
    stored: &Record,
    patch: &Map<String, Value>,
) -> Option<Record> {
    let mut record = stored.clone();
    let mut data = patch.clone();
    data.remove("collectionId");
    data.remove("collectionName");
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

/// PocketBase's primary-key-change rejection for a record slot.
///
/// The primary key is never written back from a hook record (see
/// [`apply_hook_record`]): the create pipeline staged the uploads and the
/// post-write row lookup under the id it generated, and an update addresses the
/// loaded row. PocketBase's `TextField.ValidateValue` rejects a key change with
/// the `validation_pk_change` field error (`core/field_text.go:178-192`), which
/// the record endpoints wrap in the operation envelope
/// (`apis/record_crud.go:380`/`:521`). A handler that leaves a different id on
/// the event record therefore answers the same `400` instead of having the id
/// silently dropped.
fn primary_key_change_error(action: RecordAction) -> ApiError {
    let message = match action {
        RecordAction::Create => "Failed to create record.",
        RecordAction::Update => "Failed to update record.",
        RecordAction::Delete => "Failed to delete record.",
    };
    crate::records::validation_errors(
        vec![
            ferrobase_schema::ValidationError::new(
                "validation_pk_change",
                "The record primary key cannot be changed.",
            )
            .at("id"),
        ],
        message,
    )
}

/// Rejects `record` when a create/update slot changed its primary key.
///
/// `expected` is the id the slot received, i.e. the loaded row key on an update
/// and the submitted/generated key on a create. A delete is exempt: its record
/// names the row the cascade removes and no id is ever written back.
fn ensure_primary_key_unchanged(
    action: RecordAction,
    expected: &str,
    record: &Record,
) -> Result<(), ApiError> {
    if action == RecordAction::Delete || record.id() == expected {
        return Ok(());
    }
    Err(primary_key_change_error(action))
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

/// Triggers the before slot for `action` and returns the event's record.
///
/// PocketBase gives every record slot the very `*core.Record` the model save
/// persists, so a before handler's `e.Record.Set(...)` is part of the written
/// row (`core/record_model.go:75-90`). Ferrobase's event owns a cloned
/// [`Record`], so the trigger hands it back: the caller writes the handler's
/// fields into the values the write is built from ([`apply_hook_record`]) and
/// keeps using the record for the later model slots and the after-error event.
/// With no handler bound the input record comes back untouched, so the unbound
/// path keeps its exact cost.
///
/// A handler error aborts the operation: the matching error hook is fired with
/// the (possibly handler-mutated) event record and the caller receives the
/// abort envelope from the unified hook-error mapping ([`crate::hook_errors::hook_error`]):
/// a typed [`ferrobase_core::Error::Api`] keeps its own status/message/`data`,
/// any other error becomes PocketBase's record-model `400` naming the operation.
///
/// A handler that changes the primary key is rejected with PocketBase's
/// `validation_pk_change` `400` (see [`primary_key_change_error`]) instead of
/// the change being silently dropped; the error hook fires with the mutated
/// record, exactly like a handler abort.
///
/// The error event carries the **raw hook error** (`Error::Hook("boom")` →
/// `boom`), not the envelope: PocketBase hands the after-error handlers the
/// original `error` value (`core/record_model.go` sets `event.Error = err`), so
/// a handler can still see why the write was aborted while the HTTP response
/// keeps the operation envelope.
///
/// The slot is tagged with PocketBase's `[collection.name, collection.id]`
/// (`Record.HookTags()`): the id is read off `record`, so a handler bound to
/// either tag fires exactly once (see [`event_tags`]).
pub(crate) async fn trigger_before(
    app: &App,
    action: RecordAction,
    collection: &str,
    record: Record,
    actor: Option<Actor>,
    context: RequestContext,
) -> Result<Record, ApiError> {
    let hook = before_hook(app, action);
    if hook.is_empty() {
        return Ok(record);
    }
    // The id the handler starts from: the generated/submitted key on a create
    // and the loaded row key on an update (see [`ensure_primary_key_unchanged`]).
    let expected_id = record.id().to_owned();
    // The pipeline knows the collection name; the id PocketBase also tags the
    // event with (`Record.HookTags()`) comes from the record itself.
    let collection_id = record.collection().id.clone();
    let mut event = RecordEvent::new(record, actor, context, action);
    event.app = app.handle();
    match hook
        .trigger_tagged_any(&event_tags(collection, &collection_id), &mut event)
        .await
    {
        Ok(()) => match ensure_primary_key_unchanged(action, &expected_id, &event.record) {
            Ok(()) => Ok(event.record),
            Err(abort) => {
                tracing::warn!(
                    ?action,
                    collection,
                    "record before hook changed the primary key"
                );
                trigger_error(
                    app,
                    action,
                    collection,
                    event.record,
                    event.actor,
                    event.context,
                    &abort,
                )
                .await;
                Err(abort)
            }
        },
        Err(handler_error) => {
            tracing::warn!(%handler_error, ?action, collection, "record before hook failed");
            let abort = map_hook_error(HookStage::Record(action), &handler_error);
            trigger_error(
                app,
                action,
                collection,
                event.record,
                event.actor,
                event.context,
                &abort,
            )
            .await;
            Err(abort)
        }
    }
}

/// Triggers the after-success slot.
///
/// The row is already committed, so a handler error is logged and the write
/// still reports success. Like the before slot it matches the collection name
/// **and** id tags (see [`event_tags`]).
pub(crate) async fn trigger_success(
    app: &App,
    action: RecordAction,
    collection: &Collection,
    record: Record,
    original: Option<Map<String, Value>>,
    actor: Option<Actor>,
    context: RequestContext,
) {
    let hook = success_hook(app, action);
    if hook.is_empty() {
        return;
    }
    let collection_id = record.collection().id.clone();
    let mut event = RecordEvent::new(record, actor, context, action);
    // Only hydrate the pre-write row when a handler can observe it.
    if let Some(original) = original.and_then(|values| stored_record(collection, &values)) {
        event.set_original(original);
    }
    event.app = app.handle();
    if let Err(error) = hook
        .trigger_tagged_any(&event_tags(&collection.name, &collection_id), &mut event)
        .await
    {
        tracing::warn!(%error, ?action, collection = %collection.name, "record success hook failed");
    }
}

/// The `RecordErrorEvent.error` payload for a failed record operation.
///
/// PocketBase's after-error handlers receive the **raw** error
/// (`core/record_model.go` assigns `event.Error = err`), not the HTTP envelope
/// the CRUD handler wraps it with. A before/validate/execute hook abort carries
/// the handler text on a dedicated marker ([`hook_abort_text`]), so the event
/// payload is the same text Go would hand over. Every other failure (rule
/// denial, schema validation, database error, missing row) keeps the envelope
/// message the pipeline prepared, so the event text still names the operation.
pub(crate) fn error_event_message(_action: RecordAction, error: &ApiError) -> String {
    hook_abort_text(error).map_or_else(|| error.message.clone(), str::to_owned)
}

/// The `RecordErrorEvent.raw`/`ModelErrorEvent.raw` payload for a failed
/// operation.
///
/// PocketBase assigns the raw Go `error` to `event.Error`; Ferrobase keeps the
/// pipeline message in `error` (see [`error_event_message`]) and exposes the
/// original driver text here, so a handler can log why SQLite refused the write
/// (`UNIQUE constraint failed: ...`) while the response keeps its envelope.
/// `None` for a hook abort or for a failure without a driver layer.
pub(crate) fn error_event_raw(error: &ApiError) -> Option<String> {
    driver_error_text(error).map(str::to_owned)
}

/// Triggers the after-error slot with the prepared API error.
///
/// The event carries the pipeline message ([`error_event_message`]) plus the
/// driver text when the failure came from the database ([`error_event_raw`]).
/// A handler error is logged and never masks the original failure.
pub(crate) async fn trigger_error(
    app: &App,
    action: RecordAction,
    collection: &str,
    record: Record,
    actor: Option<Actor>,
    context: RequestContext,
    error: &ApiError,
) {
    let hook = error_hook(app, action);
    if hook.is_empty() {
        return;
    }
    let collection_id = record.collection().id.clone();
    let mut event = RecordErrorEvent::new(
        record,
        actor,
        context,
        action,
        error_event_message(action, error),
    );
    event.raw = error_event_raw(error);
    event.app = app.handle();
    if let Err(error) = hook
        .trigger_tagged_any(&event_tags(collection, &collection_id), &mut event)
        .await
    {
        tracing::warn!(%error, ?action, collection, "record error hook failed");
    }
}

fn model_before_hook(app: &App, action: ModelAction) -> &AsyncHook<ModelEvent> {
    let hooks = app.hooks();
    match action {
        ModelAction::Create => &hooks.on_model_create,
        ModelAction::Update => &hooks.on_model_update,
        ModelAction::Delete => &hooks.on_model_delete,
    }
}

fn model_execute_hook(app: &App, action: ModelAction) -> &AsyncHook<ModelEvent> {
    let hooks = app.hooks();
    match action {
        ModelAction::Create => &hooks.on_model_create_execute,
        ModelAction::Update => &hooks.on_model_update_execute,
        ModelAction::Delete => &hooks.on_model_delete_execute,
    }
}

fn model_success_hook(app: &App, action: ModelAction) -> &AsyncHook<ModelEvent> {
    let hooks = app.hooks();
    match action {
        ModelAction::Create => &hooks.on_model_after_create_success,
        ModelAction::Update => &hooks.on_model_after_update_success,
        ModelAction::Delete => &hooks.on_model_after_delete_success,
    }
}

fn model_error_hook(app: &App, action: ModelAction) -> &AsyncHook<ModelErrorEvent> {
    let hooks = app.hooks();
    match action {
        ModelAction::Create => &hooks.on_model_after_create_error,
        ModelAction::Update => &hooks.on_model_after_update_error,
        ModelAction::Delete => &hooks.on_model_after_delete_error,
    }
}

/// The PocketBase model-lifecycle slot one [`trigger_model_chain`] call runs.
///
/// The three slots are independent chains in PocketBase
/// (`core/db.go:252-336`): `OnModelCreate`/`OnModelUpdate`/`OnModelDelete` is the
/// root whose terminal default runs the save/delete; `OnModelValidate`'s default
/// is `PostValidate` (validation only, the save continues afterwards); and
/// `OnModel{Created,Updated,Deleted}Execute`'s default owns the SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelChainStage {
    /// `OnModelCreate` / `OnModelUpdate` / `OnModelDelete` (`Before` for short).
    Before,
    /// `OnModelValidate`.
    Validate,
    /// `OnModelCreateExecute` / `OnModelUpdateExecute` / `OnModelDeleteExecute`.
    Execute,
}

/// The outcome of one model-lifecycle chain.
pub(crate) struct ModelChainRun {
    /// The record the event carried when the chain returned (a handler
    /// mutation included). PocketBase hands every model slot the same
    /// `*core.Record`, so this is the value the later events and the write see.
    pub record: Record,
    /// Whether the terminal default ran. `false` means a handler returned
    /// without calling `event.next()`, so PocketBase's save body (or the
    /// SQL/cascade for the execute slot) was skipped.
    pub ran_default: bool,
}

/// The one-shot slot a chain's terminal default uses to report its own failure.
///
/// The default body fails with an [`ApiError`] (status, envelope and driver
/// text), while the chain itself only speaks [`ferrobase_core::Error`]. The
/// slot keeps the exact `ApiError` so the caller can answer the pipeline's
/// envelope instead of the generic hook 400.
pub(crate) type ModelChainFailure = Arc<Mutex<Option<ApiError>>>;

/// Creates an empty [`ModelChainFailure`] slot.
pub(crate) fn model_chain_failure() -> ModelChainFailure {
    Arc::new(Mutex::new(None))
}

/// Converts an [`ApiError`] into the typed [`ferrobase_core::Error::Api`] a
/// chain's terminal default returns to the handler's `event.next()`.
///
/// The error event's raw driver text is not part of the core variant; the
/// caller keeps the exact [`ApiError`] on [`ModelChainFailure`] and answers with
/// it, so only the handler's view of the `next()` error is lossy.
pub(crate) fn api_error_to_core(error: &ApiError) -> ferrobase_core::Error {
    ferrobase_core::Error::api(
        error.status.as_u16(),
        error.message.clone(),
        error.data.clone(),
    )
}

/// Triggers one record-path model slot as a PocketBase **chain**.
///
/// PocketBase nests the record pipeline inside the model chains: the HTTP
/// create/update/delete handlers call `App.Save`/`App.Delete`, whose
/// `OnModelCreate`/`OnModelUpdate`/`OnModelDelete` trigger appends the save body
/// as its terminal element (`core/db.go:252-336`, `:117-178`), and the body
/// triggers `OnModelValidate` (`core/db.go:309-323`) and
/// `OnModel{Created,Updated,Deleted}Execute` (`core/db.go:283-307`,
/// `core/record_model.go:94-110`) the same way. `default` is that terminal
/// element: it runs **inside** `event.next()`, so a handler's
/// `next().await?` returns the body's error and a handler that returns without
/// `next()` skips the body entirely — no validation, no execute slot, no SQL.
///
/// The slot matches the record's two PocketBase tags —
/// `[collection.name, collection.id]` — exactly like the record hooks
/// (`core/events.go:31-41` delegates to `Record.HookTags()`,
/// `core/record_model.go:599-602`), so a handler bound with either identifier
/// observes the same event exactly once (see [`model_event_tags`]).
///
/// `default` stores its own result on the caller's slot(s). A handler error is
/// returned through the unified hook-error mapping
/// ([`crate::hook_errors::hook_error`]): a typed
/// [`ferrobase_core::Error::Api`] keeps its own status/message/`data`, any other
/// error becomes PocketBase's record-model abort envelope (a `400`). When the
/// terminal default itself failed, the exact [`ApiError`] it stored on `failure`
/// wins, so a validation/write failure keeps its field data and driver text.
///
/// The execute slots reject a primary-key change ([`primary_key_change_error`])
/// before the default body runs: PocketBase hands that slot the very record the
/// SQL persists, and the pipeline addresses the loaded/generated id.
///
/// The caller turns the returned error into the matching model after-error
/// event once, so this helper must never fire the error slot itself (otherwise
/// a failure that flows through the operation's error branch would fire it
/// twice).
pub(crate) async fn trigger_model_chain<F>(
    app: &App,
    action: RecordAction,
    stage: ModelChainStage,
    record: Record,
    failure: ModelChainFailure,
    default: F,
) -> Result<ModelChainRun, ApiError>
where
    F: for<'a> Fn(&'a mut ModelEvent) -> BoxHookFuture<'a> + Send + Sync + 'static,
{
    let model_action = ModelAction::from(action);
    let hook = match stage {
        ModelChainStage::Before => model_before_hook(app, model_action),
        ModelChainStage::Validate => &app.hooks().on_model_validate,
        ModelChainStage::Execute => model_execute_hook(app, model_action),
    };
    let stage_name = match stage {
        ModelChainStage::Before => "before",
        ModelChainStage::Validate => "validate",
        ModelChainStage::Execute => "execute",
    };
    let expected_id = record.id().to_owned();
    // Only the execute slots reject a key change; the before/validate slots
    // never write the id back (see [`apply_hook_record`]).
    let enforce_primary_key = stage == ModelChainStage::Execute;
    let mut event = ModelEvent::new(ModelValue::Record(record), model_action);
    event.app = app.handle();
    let table = event.table_name().to_owned();
    let tags = model_event_tags(&event.model);
    let tag_refs = [tags[0].as_str(), tags[1].as_str()];
    let ran_default = Arc::new(AtomicBool::new(false));
    let default = Arc::new(default);
    let result = {
        let ran_default = Arc::clone(&ran_default);
        let inherited = Arc::clone(&failure);
        let wrapper_expected = expected_id.clone();
        let wrapper_default = Arc::clone(&default);
        hook.trigger_chain_tagged_any(&tag_refs, &mut event, move |event: &mut ModelEvent| {
            // Reject the key change *before* the default body runs: the save
            // addresses the id the pipeline loaded/generated, so a mutated key
            // must never reach the SQL (PocketBase's `validation_pk_change`,
            // `core/field_text.go:178-192`).
            if enforce_primary_key
                && action != RecordAction::Delete
                && event.model.model_id() != wrapper_expected
            {
                let abort = primary_key_change_error(action);
                let chained = api_error_to_core(&abort);
                let inherited = Arc::clone(&inherited);
                return Box::pin(async move {
                    *inherited
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(abort);
                    Err(chained)
                });
            }
            ran_default.store(true, Ordering::SeqCst);
            let default = Arc::clone(&wrapper_default);
            Box::pin(async move { default(event).await })
        })
        .await
    };
    let ModelValue::Record(final_record) = event.model else {
        tracing::warn!(table, "model chain received a non-record model");
        return Err(ApiError::internal(
            "Something went wrong while processing your request.",
        ));
    };
    match result {
        Ok(()) => {
            if enforce_primary_key
                && action != RecordAction::Delete
                && final_record.id() != expected_id
            {
                tracing::warn!(
                    ?action,
                    table,
                    stage = stage_name,
                    "model hook changed the primary key"
                );
                return Err(primary_key_change_error(action));
            }
            Ok(ModelChainRun {
                record: final_record,
                ran_default: ran_default.load(Ordering::SeqCst),
            })
        }
        Err(handler_error) => {
            // The terminal default's own failure keeps the pipeline envelope
            // (validation field data, driver text); a handler error is mapped.
            if let Some(abort) = failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                tracing::warn!(?action, table, stage = stage_name, %abort.message, "model default failed");
                return Err(abort);
            }
            tracing::warn!(%handler_error, ?action, table, stage = stage_name, "model hook failed");
            Err(map_hook_error(HookStage::Record(action), &handler_error))
        }
    }
}

/// Triggers PocketBase's `OnModelCreate`/`OnModelUpdate`/`OnModelDelete` as a
/// **chain** whose terminal default is the save (or delete) body.
///
/// Runs after the matching `on_record_*` before slot and before the rule/form
/// preparation. A handler that returns without `event.next()` skips the body
/// (the row is not written; the operation still reports success, Go's `Save`
/// returning the handler's `nil`), a handler error aborts the operation with
/// the record-model `400` envelope. The model after-error event (and the record
/// error slot) carries the raw hook error (see [`error_event_message`]).
pub(crate) async fn trigger_model_write_chain<F>(
    app: &App,
    action: RecordAction,
    record: Record,
    failure: ModelChainFailure,
    default: F,
) -> Result<ModelChainRun, ApiError>
where
    F: for<'a> Fn(&'a mut ModelEvent) -> BoxHookFuture<'a> + Send + Sync + 'static,
{
    trigger_model_chain(
        app,
        action,
        ModelChainStage::Before,
        record,
        failure,
        default,
    )
    .await
}

/// Triggers PocketBase's `OnModelValidate` as a **chain**.
///
/// Its terminal default is the model validation pass (for a record, the field
/// validation PocketBase binds as `OnRecordValidate`'s default,
/// `core/record_model.go:1414-1434`). A handler that returns without
/// `event.next()` skips that validation but the save **continues**: Go's
/// `ValidateWithContext` returns the handler's `nil` and `create`/`update`
/// proceeds to the execute slot (`core/db.go:309-323`).
pub(crate) async fn trigger_model_validate_chain<F>(
    app: &App,
    action: RecordAction,
    record: Record,
    failure: ModelChainFailure,
    default: F,
) -> Result<ModelChainRun, ApiError>
where
    F: for<'a> Fn(&'a mut ModelEvent) -> BoxHookFuture<'a> + Send + Sync + 'static,
{
    trigger_model_chain(
        app,
        action,
        ModelChainStage::Validate,
        record,
        failure,
        default,
    )
    .await
}

/// Triggers PocketBase's `OnModelCreateExecute`/`OnModelUpdateExecute` as a
/// **chain** whose terminal default is the SQL write.
///
/// A handler that returns without `event.next()` skips the statement (nothing is
/// written) while the save still reports success; a body error reaches the
/// handler's `next().await?`. The delete slot is a chain too and uses
/// [`trigger_model_delete_execute`] instead.
pub(crate) async fn trigger_model_execute_chain<F>(
    app: &App,
    action: RecordAction,
    record: Record,
    failure: ModelChainFailure,
    default: F,
) -> Result<ModelChainRun, ApiError>
where
    F: for<'a> Fn(&'a mut ModelEvent) -> BoxHookFuture<'a> + Send + Sync + 'static,
{
    trigger_model_chain(
        app,
        action,
        ModelChainStage::Execute,
        record,
        failure,
        default,
    )
    .await
}

/// Triggers PocketBase's `OnModelDeleteExecute` as a **chain**.
///
/// PocketBase nests the delete's remainder inside this chain
/// (`core/db.go:117-129`): `App.Delete` triggers `OnModelDelete` and its
/// terminal default triggers `OnModelDeleteExecute`, whose own terminal default
/// is the SQL `DELETE`. A handler that returns without `event.next()` stops the
/// chain before that default, so the row is **not** deleted while
/// `App.Delete` still reports success (the HTTP endpoint answers its normal
/// `204 No Content`, `apis/record_crud.go:640-642`).
///
/// For the record pipeline the terminal `default` is therefore the rest of the
/// delete: the `OnRecordDeleteExecute` chain (itself a chain, see
/// [`trigger_delete_execute`]) and the row delete + relation cascade + realtime
/// dispatch unit. A handler that skips `next()` leaves the row in place; a
/// handler beyond `next()` observes the committed cascade.
///
/// The returned record is the event's (possibly handler-mutated) model. The
/// other delete events see it exactly like PocketBase's shared `*core.Record`,
/// so a handler may rewrite the record the success slot reports (the cascade
/// keeps deleting the row it loaded).
///
/// A handler error aborts the operation with the record-model `400` envelope;
/// the model after-error event (and the record error slot) carries the raw hook
/// error (see [`error_event_message`]).
pub(crate) async fn trigger_model_delete_execute<F>(
    app: &App,
    record: Record,
    default: F,
) -> Result<Record, ApiError>
where
    F: for<'a> Fn(&'a mut ModelEvent) -> BoxHookFuture<'a> + Send + Sync + 'static,
{
    let action = RecordAction::Delete;
    let mut event = ModelEvent::new(ModelValue::Record(record), ModelAction::Delete);
    event.app = app.handle();
    let table = event.table_name().to_owned();
    let tags = model_event_tags(&event.model);
    let tag_refs = [tags[0].as_str(), tags[1].as_str()];
    let result = app
        .hooks()
        .on_model_delete_execute
        .trigger_chain_tagged_any(&tag_refs, &mut event, default)
        .await;
    let ModelValue::Record(record) = event.model else {
        tracing::warn!(
            table,
            "model delete execute chain received a non-record model"
        );
        return Err(ApiError::internal(
            "Something went wrong while processing your request.",
        ));
    };
    match result {
        Ok(()) => Ok(record),
        Err(handler_error) => {
            tracing::warn!(%handler_error, ?action, table, "model hook failed");
            Err(map_hook_error(HookStage::Record(action), &handler_error))
        }
    }
}

/// Triggers PocketBase's `OnRecordDeleteExecute` as a **chain**.
///
/// The last hook before the row `DELETE` and its relation cascade
/// (`core/record_model.go:436-448`). PocketBase's record delete execute chain is
/// nested in the model delete execute chain through the `-99` record proxy, and
/// its terminal default is the row delete plus `cascadeRecordDelete`
/// (`core/record_model.go:1490-1513`): a handler that returns without
/// `event.next()` skips the delete, and the surrounding model chain's
/// [`trigger_model_delete_execute`] terminal still returns success.
///
/// `default` is the row delete + cascade + realtime unit (see
/// [`trigger_model_delete_execute`]); a handler mutation of `event.record`
/// reaches the returned record — and therefore the delete success slot — but
/// never the cascade, which deletes the row it loaded.
///
/// A handler error aborts the operation with the record-model `400` envelope;
/// the model after-error event and the record error slot carry the raw hook
/// error (see [`error_event_message`]).
pub(crate) async fn trigger_delete_execute<F>(
    app: &App,
    collection: &Collection,
    record: Record,
    actor: Option<Actor>,
    context: RequestContext,
    default: F,
) -> Result<Record, ApiError>
where
    F: for<'a> Fn(&'a mut RecordEvent) -> BoxHookFuture<'a> + Send + Sync + 'static,
{
    let action = RecordAction::Delete;
    let mut event = RecordEvent::new(record, actor, context, action);
    event.app = app.handle();
    match app
        .hooks()
        .on_record_delete_execute
        .trigger_chain_tagged_any(&record_tags(collection), &mut event, default)
        .await
    {
        Ok(()) => Ok(event.record),
        Err(handler_error) => {
            tracing::warn!(%handler_error, ?action, collection = %collection.name, "record execute hook failed");
            Err(map_hook_error(HookStage::Record(action), &handler_error))
        }
    }
}

/// Triggers the model after-success slot.
///
/// The write is already committed, so a handler error is logged and the
/// operation still reports success. Like the other model slots it matches the
/// collection name **and** id tags (see [`model_event_tags`]).
///
/// Call [`trigger_success`] first: PocketBase's record proxy is a `-99` handler
/// on this model chain (`core/record_model.go:112`, `:184`, `:256`) and
/// `tools/hook/hook.go:98-100` runs ascending priority, so a default-priority
/// model handler observes the record success slot before this one.
pub(crate) async fn trigger_model_success(app: &App, action: RecordAction, record: Record) {
    let action = ModelAction::from(action);
    let hook = model_success_hook(app, action);
    if hook.is_empty() {
        return;
    }
    let mut event = ModelEvent::new(ModelValue::Record(record), action);
    event.app = app.handle();
    let table = event.table_name().to_owned();
    let tags = model_event_tags(&event.model);
    let tag_refs = [tags[0].as_str(), tags[1].as_str()];
    if let Err(error) = hook.trigger_tagged_any(&tag_refs, &mut event).await {
        tracing::warn!(%error, ?action, table, "model success hook failed");
    }
}

/// Triggers the model after-error slot with the failure text the pipeline
/// resolved through [`error_event_message`].
///
/// A model-stage hook abort carries the raw hook error (`hook error: <msg>`);
/// every other failure keeps the pipeline's operation envelope and the raw
/// driver text. The HTTP response envelope is unaffected either way. Like the
/// other model slots it matches the collection name **and** id tags (see
/// [`model_event_tags`]).
///
/// A handler error is logged and never masks the original failure.
pub(crate) async fn trigger_model_error(
    app: &App,
    action: RecordAction,
    record: Record,
    error: &ApiError,
) {
    let event_action = ModelAction::from(action);
    let hook = model_error_hook(app, event_action);
    if hook.is_empty() {
        return;
    }
    let mut event = ModelErrorEvent::new(
        ModelValue::Record(record),
        event_action,
        error_event_message(action, error),
    );
    event.raw = error_event_raw(error);
    event.app = app.handle();
    let table = event.table_name().to_owned();
    let tags = model_event_tags(&event.model);
    let tag_refs = [tags[0].as_str(), tags[1].as_str()];
    if let Err(error) = hook.trigger_tagged_any(&tag_refs, &mut event).await {
        tracing::warn!(%error, ?event_action, table, "model error hook failed");
    }
}

/// The tags every record-domain hook matches (PocketBase's
/// `baseRecordEventData.Tags()`): collection name first, then collection id.
fn record_tags(collection: &Collection) -> [&str; 2] {
    [collection.name.as_str(), collection.id.as_str()]
}

/// The two tags a record slot that only knows the collection **name** matches.
///
/// PocketBase's `Record.HookTags()` returns `[collection.Name, collection.Id]`
/// (`core/record_model.go:599-602`) and `TaggedHook.CanTriggerOn` runs a
/// handler when any of the event tags is among the handler's tags
/// (`tools/hook/tagged.go:40-67`). The before/success/error triggers are called
/// with the collection name only, so they resolve the id from the event
/// record's own collection handle ([`Record::collection`]) instead. A record
/// whose collection handle has no id (an empty synthetic collection) falls back
/// to the name tag, which is still the PocketBase tag it carries.
fn event_tags<'a>(collection: &'a str, collection_id: &'a str) -> [&'a str; 2] {
    [
        collection,
        if collection_id.is_empty() {
            collection
        } else {
            collection_id
        },
    ]
}

/// The two tags a model slot matches (PocketBase's `baseModelEventData.Tags()`,
/// `core/events.go:31-41`).
///
/// PocketBase's `Tags()` returns `Model.HookTags()` when the model implements
/// `HookTagger` and `[Model.TableName()]` otherwise. Only `*core.Record`
/// implements the interface (`core/record_model.go:36`, `:599-602`), and its
/// `HookTags()` is exactly `[collection.Name, collection.Id]`; every other
/// model — a collection definition, a `_logs` row — matches the physical table
/// name alone. The record case reuses [`event_tags`], so a record whose
/// collection handle has no id falls back to the name tag, mirroring the
/// non-`HookTagger` branch that only ever has the table name.
fn model_event_tags(model: &ModelValue) -> [String; 2] {
    match model {
        ModelValue::Record(record) => {
            let collection = record.collection();
            let tags = event_tags(&collection.name, &collection.id);
            [tags[0].to_owned(), tags[1].to_owned()]
        }
        other => {
            let table = other.table_name().to_owned();
            [table.clone(), table]
        }
    }
}

/// Triggers PocketBase's `OnRecordValidate` for a create or update.
///
/// Fires immediately after [`trigger_model_validate`] and before the schema
/// validation pass, so it still sees the whole submitted record (including the
/// bcrypt password hash that will be persisted; the schema pass below restores
/// the plain value). The returned record is the event's (possibly mutated)
/// record: the caller applies it to the values that are validated and written,
/// matching PocketBase where a validate handler may repair a field before field
/// validation runs. A handler error aborts the write: the caller cleans up the
/// staged uploads and returns PocketBase's record-model `400` envelope; the
/// shared pipeline's error branch then fires the model and record error slots
/// exactly once, the record error event carrying the raw hook error text (see
/// [`error_event_message`]).
pub(crate) async fn trigger_validate(
    app: &App,
    action: RecordAction,
    collection: &Collection,
    record: Record,
    actor: Option<Actor>,
    context: RequestContext,
) -> Result<Record, ApiError> {
    let hook = &app.hooks().on_record_validate;
    if hook.is_empty() {
        return Ok(record);
    }
    let mut event = RecordEvent::new(record, actor, context, action);
    event.app = app.handle();
    match hook
        .trigger_tagged_any(&record_tags(collection), &mut event)
        .await
    {
        Ok(()) => Ok(event.record),
        Err(handler_error) => {
            tracing::warn!(%handler_error, ?action, collection = %collection.name, "record validate hook failed");
            Err(map_hook_error(HookStage::Record(action), &handler_error))
        }
    }
}

/// Whether any handler is bound to `OnRecordValidate`.
///
/// Callers use this to keep the unbound path allocation-free: the validate
/// event needs an owned record, so the record is only cloned when a handler can
/// actually observe it.
pub(crate) fn has_validate_hook(app: &App) -> bool {
    !app.hooks().on_record_validate.is_empty()
}

/// The record execute slot a [`trigger_execute`] call belongs to.
fn execute_hook(app: &App, action: RecordAction) -> &AsyncHook<RecordEvent> {
    let hooks = app.hooks();
    match action {
        RecordAction::Create => &hooks.on_record_create_execute,
        RecordAction::Update => &hooks.on_record_update_execute,
        RecordAction::Delete => &hooks.on_record_delete_execute,
    }
}

/// Triggers PocketBase's `OnRecord{Create,Update}Execute`.
///
/// The last hook before the INSERT/UPDATE. The delete slot is a chain and uses
/// [`trigger_delete_execute`] instead. It runs after validation, so a handler may
/// force a field value
/// without it being re-validated; the returned record is the event's (possibly
/// mutated) record and the caller must apply it to the values it writes. A
/// handler error aborts the write (the caller cleans up staged uploads) and
/// PocketBase's record-model `400` envelope is returned; the shared pipeline's
/// error branch fires the model and record error slots, the record error event
/// carrying the raw hook error text (see [`error_event_message`]).
///
/// A handler that changes the primary key is rejected with PocketBase's
/// `validation_pk_change` `400` (see [`primary_key_change_error`]); the create
/// pipeline has already staged its uploads and its post-write row lookup under
/// the generated id, and an update addresses the loaded row.
pub(crate) async fn trigger_execute(
    app: &App,
    action: RecordAction,
    collection: &Collection,
    record: Record,
    actor: Option<Actor>,
    context: RequestContext,
) -> Result<Record, ApiError> {
    let hook = execute_hook(app, action);
    if hook.is_empty() {
        return Ok(record);
    }
    let expected_id = record.id().to_owned();
    let mut event = RecordEvent::new(record, actor, context, action);
    event.app = app.handle();
    match hook
        .trigger_tagged_any(&record_tags(collection), &mut event)
        .await
    {
        Ok(()) => {
            ensure_primary_key_unchanged(action, &expected_id, &event.record)?;
            Ok(event.record)
        }
        Err(handler_error) => {
            tracing::warn!(%handler_error, ?action, collection = %collection.name, "record execute hook failed");
            Err(map_hook_error(HookStage::Record(action), &handler_error))
        }
    }
}

/// Copy the values a record hook handler mutated onto its event record back into
/// the values the write is built from.
///
/// It serves every record slot that hands its [`Record`] to a storage map:///
/// - the before slots ([`trigger_before`]) write the handler's fields into the
///   prepared values before the rule/validation pass, so PocketBase's
///   `OnRecordCreate`/`OnRecordUpdate` `e.Record.Set(...)` is persisted (Go
///   gives the handler the same `*core.Record` the save writes,
///   `core/record_model.go:75-90`);
/// - the execute slots ([`trigger_execute`]) write back the final storage map
///   the INSERT/UPDATE statement is built from;
/// - the chained create/update request defaults use it to apply the fields a
///   request handler set on `event.record` before `next()` to the prepared
///   submitted values, matching PocketBase's `form.SetRecord(e.Record)`
///   (`apis/record_crud.go:378`/`:520`).
///
/// The hook [`Record`] is hydrated from the same map, so every schema field the
/// record holds is written back through the record's canonical storage form (a
/// field the handler never touched therefore keeps the value it was hydrated
/// from) and custom (unknown) columns are copied verbatim. The primary key is
/// deliberately left untouched: the create pipeline already staged the uploads
/// and the post-write row lookup under that id, and an update addresses the
/// loaded row. A before/execute handler that changes it is rejected with
/// PocketBase's `validation_pk_change` `400` before this write-back runs (see
/// [`ensure_primary_key_unchanged`]).
pub(crate) fn apply_hook_record(
    collection: &Collection,
    data: &mut Map<String, Value>,
    record: &Record,
) {
    for field in &collection.fields {
        if field.name == "id" {
            continue;
        }
        if record.data().as_map().contains_key(&field.name) {
            data.insert(field.name.clone(), record.get_raw(&field.name));
        }
    }
    for (field, value) in record.custom().as_map() {
        data.insert(field.clone(), value.clone());
    }
}

/// Writes the record a finished model-validate stage carries into the model
/// event.
///
/// PocketBase gives the record event and the model event the same
/// `*core.Record` (`core/record_model.go:75-90`; `newRecordEventFromModelEvent`
/// reuses the pointer, `core/events.go:273-287`), so the `OnRecordValidate`
/// repair is immediately visible on `event.model`. Ferrobase carries records by
/// value, so the pipeline copies the final record back explicitly, after its
/// model-validate default body (PocketBase's `-99` record proxy,
/// `core/record_model.go:56-68`) has run the record validate chain and the
/// schema pass. A handler at default priority therefore observes the repaired
/// values **after** its `next()` returns, while a read before `next()` still
/// sees the submitted snapshot — exactly like Go, where the shared record only
/// changes once the deeper handler ran.
///
/// A failed stage leaves the snapshot alone: the pipeline restores plain
/// passwords for its own schema checks, and that intermediate value must never
/// leak into the event (the hashes are only applied on the success path).
pub(crate) fn sync_model_event_record(event: &mut ModelEvent, record: Option<Record>) {
    if let Some(record) = record {
        event.model = ModelValue::Record(record);
    }
}

/// Copy only the fields a handler changed onto the values the write is built
/// from.
///
/// An update before event hands the handler a **merged** record (the loaded row
/// plus the submitted patch, see [`merged_update_record`]). Writing every field
/// of that record back into the patch would make stored values look submitted
/// again — most visibly a password-type column, which the update path would
/// then re-hash even though the client omitted it. Comparing against the record
/// the handler received (`base`) applies exactly the handler's `Set(...)` delta:
/// submitted fields, previously unsubmitted fields and reverts all reach the
/// write, while untouched stored values stay out of the patch.
pub(crate) fn apply_hook_record_changes(
    collection: &Collection,
    data: &mut Map<String, Value>,
    base: &Record,
    changed: &Record,
) {
    for field in &collection.fields {
        if field.name == "id" {
            continue;
        }
        if !changed.data().as_map().contains_key(&field.name) {
            continue;
        }
        if changed.get_raw(&field.name) == base.get_raw(&field.name) {
            continue;
        }
        data.insert(field.name.clone(), changed.get_raw(&field.name));
    }
    for (field, value) in changed.custom().as_map() {
        if base.custom().as_map().get(field) == Some(value) {
            continue;
        }
        data.insert(field.clone(), value.clone());
    }
}

/// The single-record query hook a [`trigger_query`] call belongs to.
fn query_hook(app: &App, action: QueryAction) -> &AsyncHook<RecordQueryEvent> {
    let hooks = app.hooks();
    match action {
        QueryAction::View => &hooks.on_record_view_query,
        QueryAction::Update => &hooks.on_record_update_query,
        QueryAction::Delete => &hooks.on_record_delete_query,
    }
}

/// The PocketBase query hook family that runs before a single-record SELECT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryAction {
    /// `OnRecordViewQuery` (`GET .../records/{id}`).
    View,
    /// `OnRecordUpdateQuery` (the shared update pipeline; also
    /// `RecordService::save`).
    Update,
    /// `OnRecordDeleteQuery` (the shared delete pipeline; also
    /// `RecordService::delete`).
    Delete,
}

/// The result of a single-record query hook chain: the query the default read
/// must execute plus the legacy condition/sort facets a handler may have set.
///
/// The trigger publishes no result of its own; the endpoint's default closure
/// takes this snapshot through [`QueryHookResult::take_from`] at `next()` time
/// (PocketBase's live `e.Query`, read by the terminal element of the chain).
pub(crate) struct QueryHookResult {
    /// Point-read query as the handler left it (PocketBase's `e.Query`).
    pub query: SelectQuery,
    /// Condition the handler appended through the legacy
    /// [`RecordQueryEvent::and_where`]/[`RecordQueryEvent::or_where`]
    /// accessors, if any.
    pub condition: Option<RawExpr>,
    /// Sort the handler set through the legacy [`RecordQueryEvent::set_sort`]
    /// accessor, if any.
    pub sort: Option<String>,
}

impl QueryHookResult {
    /// Takes the query/legacy facets the handlers left on `event`.
    ///
    /// Called by the endpoint's default read when the chain reaches its
    /// terminal element, i.e. exactly at the point PocketBase's own read
    /// consumes `e.Query`. The handle is moved out (the default read owns the
    /// statement it renders), so a handler that keeps editing the event after
    /// `next()` cannot change the already-executed read — PocketBase's ordering.
    pub(crate) fn take_from(event: &mut RecordQueryEvent) -> Self {
        Self {
            query: event
                .take_query()
                .expect("point-read query installed by the trigger"),
            condition: event.condition().cloned(),
            sort: event.sort().map(str::to_owned),
        }
    }
}

/// Bundled inputs for [`trigger_query`]'s event setup.
///
/// The endpoint owns these values before the chain runs; the struct keeps the
/// trigger within clippy's argument budget without an allow. The field order
/// mirrors the former argument order.
pub(crate) struct RecordQueryHookInput<'a> {
    pub(crate) collection: &'a Collection,
    pub(crate) query: SelectQuery,
    pub(crate) resolver: OwnedRecordFilterResolver,
    pub(crate) actor: Option<Actor>,
    pub(crate) context: RequestContext,
    pub(crate) hook_request: Option<Arc<ferrobase_core::RequestContext>>,
}

/// Runs PocketBase's `OnRecord{View,Update,Delete}Query` as a **chain** whose
/// terminal element is the endpoint's point read.
///
/// PocketBase triggers the query hooks before its own `FindRecordById`
/// (`apis/record_crud.go:208`/`:480`), letting handlers mutate the live
/// `e.Query`; the row load is the endpoint's work right after. Ferrobase makes
/// that work the chain's `default`, so a handler decides with
/// [`ferrobase_core::ChainEvent::next`] (`e.Next()`) whether it runs:
///
/// 1. the endpoint hands over the real [`SelectQuery`] it built (the `id`
///    predicate, the collection rule, `LIMIT 1`/`OFFSET 0`) plus the owned field
///    resolver a client filter would use (`e.Query`/`e.Query.Resolver()`);
/// 2. the registered handlers run in priority order;
/// 3. `default` — the caller's closure, which renders the statement from the
///    event's query and executes the point read — is the terminal element. It
///    runs only when a handler calls `next()` (or when no handler is bound), and
///    it sees the query/facets as they were **at that moment**, so a pre-`next()`
///    mutation changes the row the operation addresses while a post-`next()`
///    mutation does not (PocketBase's ordering, where `e.Next()` is the read).
///
/// A handler that returns without `next()` stops the chain: no statement is
/// built and no row is read. The caller distinguishes the two cases through its
/// own one-shot slot (the `default` closure's output), and answers Go's
/// un-written `200 OK` with an empty body for the stopped case
/// ([`default_skipped_response`]).
///
/// The legacy facets keep working inside `default`: the condition a handler
/// appended through
/// [`RecordQueryEvent::and_where`]/[`RecordQueryEvent::or_where`] is AND-ed into
/// the statement, and a sort set through
/// [`RecordQueryEvent::set_sort`] is re-applied when the handler did not also
/// mutate the query handle. The query handle wins when both are used. A handler
/// error follows PocketBase's `recordFetchError`: the request is reported as the
/// normal `404` (not a `500`); an error returned after `next()` still wins (the
/// read may already have run, but the endpoint does not answer it). No slot is
/// fired here; when the shared update/delete pipeline later handles the error,
/// its normal error branch still fires the model/record error slots, exactly
/// like a missing row would. The update and delete triggers live in the shared
/// pipelines, so the HTTP handler and
/// [`crate::record_service::RecordService`] share one trigger point (the
/// service path has no request and uses the default context).
///
/// `default` is stored in a one-shot slot because the chain API needs an `Fn`
/// terminal element while the read owns non-`Clone` inputs: it is taken on the
/// first call, and the chain cursor makes a second call impossible.
pub(crate) async fn trigger_query<F>(
    app: &App,
    action: QueryAction,
    input: RecordQueryHookInput<'_>,
    default: F,
) -> Result<(), ApiError>
where
    F: for<'a> FnOnce(&'a mut RecordQueryEvent) -> BoxHookFuture<'a> + Send + 'static,
{
    let RecordQueryHookInput {
        collection,
        query,
        resolver,
        actor,
        context,
        hook_request,
    } = input;
    let hook = query_hook(app, action);
    // A single-record query hook runs before the row load, so the event has no
    // record to carry (PocketBase's `RecordQueryEvent` has no record field).
    let mut event =
        RecordQueryEvent::new(collection.clone(), None, actor, context).with_request(hook_request);
    event.set_query(query);
    event.set_resolver(resolver);
    event.app = app.handle();

    let tags = [collection.name.clone(), collection.id.clone()];
    let tag_refs = [tags[0].as_str(), tags[1].as_str()];
    let slot = Arc::new(Mutex::new(Some(default)));
    let chain = hook
        .trigger_chain_tagged_any(&tag_refs, &mut event, move |event| {
            let slot = Arc::clone(&slot);
            Box::pin(async move {
                // `Fn` terminal, `FnOnce` body: the handler that reaches the
                // tail consumes the read. A second call cannot happen (the
                // cursor is consumed) and is a no-op if it somehow did.
                let Some(default) = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                else {
                    return Ok(());
                };
                default(event).await
            })
        })
        .await;
    match chain {
        Ok(()) => Ok(()),
        Err(handler_error) => {
            tracing::warn!(%handler_error, ?action, collection = %collection.name, "record query hook failed");
            Err(map_hook_error(HookStage::Query, &handler_error))
        }
    }
}

/// The result of a list-query hook chain: the query the default read must
/// execute plus the paging/condition values a handler may have set.
///
/// The trigger publishes no result of its own; the endpoint's default closure
/// takes this snapshot through [`ListQueryHookResult::take_from`] at `next()`
/// time (PocketBase's live `e.Query` and provider view, read by the terminal
/// element of the chain).
pub(crate) struct ListQueryHookResult {
    /// Page/count query as the handler left it (PocketBase's `e.Query`).
    pub query: SelectQuery,
    /// Whether the total count is skipped (PocketBase's `SkipTotal`).
    pub skip_total: bool,
    /// Condition the handler appended through the legacy
    /// [`RecordsListQueryEvent::and_where`]/[`RecordsListQueryEvent::or_where`]
    /// accessors, if any.
    pub condition: Option<RawExpr>,
    /// Sort the handler set through the legacy
    /// [`RecordsListQueryEvent::set_sort`] accessor, if any.
    pub sort: Option<String>,
    /// Raw page as the event ended (`e.Page()`, still unnormalized).
    ///
    /// This is the request's `?page=` value — `0` for `?page=0`, `-3` for
    /// `?page=-3` — or the provider default 1 when the request omitted it,
    /// possibly replaced by `set_page`. The endpoint applies
    /// `search.Provider.Exec`'s normalization when it builds `LIMIT`/`OFFSET`.
    pub page: i64,
    /// Raw page size as the event ended (`e.PerPage()`, still unnormalized).
    ///
    /// The request's `?perPage=` value (`0`, `5000`, ...) or the provider
    /// default 30 when the request omitted it, possibly replaced by
    /// `set_per_page`. The endpoint clamps it when it builds `LIMIT`.
    pub per_page: i64,
}

impl ListQueryHookResult {
    /// Takes the query and paging values the handlers left on `event`.
    ///
    /// Called by the endpoint's default read when the chain reaches its
    /// terminal element, i.e. exactly at the point PocketBase's own
    /// `searchProvider.Exec` consumes `e.Query`. The handle is moved out (the
    /// default read owns the statements it renders), so a handler that keeps
    /// editing the event after `next()` cannot change the already-executed page
    /// — PocketBase's ordering.
    pub(crate) fn take_from(event: &mut RecordsListQueryEvent) -> Self {
        Self {
            query: event
                .take_query()
                .expect("list query installed by the trigger"),
            skip_total: event.skip_total(),
            condition: event.condition().cloned(),
            sort: event.sort().map(str::to_owned),
            page: event.page(),
            per_page: event.per_page(),
        }
    }
}

/// Bundled inputs for [`trigger_list_query`]'s event setup.
///
/// The endpoint owns these values (including the request's raw paging view)
/// before the chain runs; the struct keeps the trigger within clippy's argument
/// budget without an allow. The field order mirrors the former argument order.
pub(crate) struct RecordsListQueryHookInput<'a> {
    pub(crate) collection: &'a Collection,
    pub(crate) query: SelectQuery,
    pub(crate) resolver: OwnedRecordFilterResolver,
    pub(crate) page: Option<i64>,
    pub(crate) per_page: Option<i64>,
    pub(crate) skip_total: bool,
    pub(crate) actor: Option<Actor>,
    pub(crate) context: RequestContext,
    pub(crate) hook_request: Option<Arc<ferrobase_core::RequestContext>>,
}

/// Runs PocketBase's `OnRecordsListQuery` as a **chain** whose terminal element
/// is the endpoint's page/count read.
///
/// PocketBase triggers the hook after the query was built and before
/// `searchProvider.Exec` (`apis/record_crud.go:95`); the execution is the
/// endpoint's work right after. Ferrobase makes that work the chain's `default`:
/// the endpoint hands over the real [`SelectQuery`] and the owned field resolver
/// it built (`e.Query`/`e.Query.Resolver()`), the registered handlers run in
/// priority order, and `default` — which renders both statements and executes
/// the page/count read — runs only when a handler calls
/// [`ferrobase_core::ChainEvent::next`] (`e.Next()`). Fires exactly once per
/// list request: the count statement is rendered from the same query inside
/// `default`, so the hook is not re-run for it.
///
/// A handler that returns without `next()` stops the chain: neither statement is
/// built and the page is never read. The caller distinguishes the two cases
/// through its own one-shot slot (the `default` closure's output), and answers
/// Go's un-written `200 OK` with an empty body for the stopped case
/// ([`default_skipped_response`]).
///
/// The event's paging view is seeded from the request's **raw**
/// `?page=`/`?perPage=` values (`page`/`per_page` below, parsed by the list
/// handler with `strconv.Atoi` semantics) plus the `skipTotal` flag — exactly
/// the values `search.Provider.Parse` stores before `Exec` runs, so a handler
/// sees `e.Page()`/`e.PerPage()` verbatim (`0` for `?page=0`, `5000` for
/// `?perPage=5000`). `None` means the parameter was absent and the provider
/// default (1/30) applies. The endpoint applies `Exec`'s normalization inside
/// `default`, right before building `LIMIT`/`OFFSET`.
///
/// The legacy facets keep working inside `default`: a condition appended through
/// [`RecordsListQueryEvent::and_where`]/[`RecordsListQueryEvent::or_where`] is
/// AND-ed into the executed query, and a sort set through
/// [`RecordsListQueryEvent::set_sort`] is re-applied when the handler did not
/// also mutate the query handle; `set_page`/`set_per_page` replace the provider
/// view and apply when the handler did not write the handle's own
/// `LIMIT`/`OFFSET`. The query handle wins when both are used. A handler error
/// aborts the request with PocketBase's generic `400`.
///
/// `default` is stored in a one-shot slot for the same reason as
/// [`trigger_query`]: the chain API needs an `Fn` terminal element while the
/// read owns non-`Clone` inputs.
pub(crate) async fn trigger_list_query<F>(
    app: &App,
    input: RecordsListQueryHookInput<'_>,
    default: F,
) -> Result<(), ApiError>
where
    F: for<'a> FnOnce(&'a mut RecordsListQueryEvent) -> BoxHookFuture<'a> + Send + 'static,
{
    let RecordsListQueryHookInput {
        collection,
        query,
        resolver,
        page,
        per_page,
        skip_total,
        actor,
        context,
        hook_request,
    } = input;
    let hook = &app.hooks().on_records_list_query;
    let mut event = RecordsListQueryEvent::new(
        collection.clone(),
        None,
        actor,
        context,
        page,
        per_page,
        skip_total,
    )
    .with_request(hook_request);
    event.set_query(query);
    event.set_resolver(resolver);
    event.app = app.handle();

    let tags = [collection.name.clone(), collection.id.clone()];
    let tag_refs = [tags[0].as_str(), tags[1].as_str()];
    let slot = Arc::new(Mutex::new(Some(default)));
    let chain = hook
        .trigger_chain_tagged_any(&tag_refs, &mut event, move |event| {
            let slot = Arc::clone(&slot);
            Box::pin(async move {
                let Some(default) = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                else {
                    return Ok(());
                };
                default(event).await
            })
        })
        .await;
    match chain {
        Ok(()) => Ok(()),
        Err(handler_error) => {
            tracing::warn!(%handler_error, collection = %collection.name, "records list query hook failed");
            Err(map_hook_error(HookStage::Request, &handler_error))
        }
    }
}

/// Triggers PocketBase's `OnRecordEnrich` before an API record is serialized.
///
/// The record is hydrated from the response map, the hook may add or rewrite
/// fields, and the mutated record is written back into the map. Mutations are
/// visible in the response only and are never persisted. The `collectionId` /
/// `collectionName` API helper keys are preserved. `error_message` is the
/// PocketBase envelope message for this response (`Failed to enrich record.`
/// for single-record responses, `Failed to enrich records.` for a list item). A
/// handler error aborts the response with the `500` PocketBase reserves for a
/// failing enrich (`Failed to enrich record(s).`).
pub(crate) async fn trigger_enrich(
    app: &App,
    collection: &Collection,
    record: &mut Map<String, Value>,
    actor: Option<Actor>,
    context: RequestContext,
    error_message: &'static str,
) -> Result<(), ApiError> {
    let hook = &app.hooks().on_record_enrich;
    if hook.is_empty() {
        return Ok(());
    }
    let Some(hydrated) = stored_record(collection, record) else {
        return Ok(());
    };
    // A `?fields=` response can omit the id, but `to_api_map()` always emits
    // one. Remember whether it was part of the response so a missing id is not
    // reintroduced (an empty id would otherwise appear as an added field).
    let had_id = record.contains_key("id");
    let mut event = RecordEnrichEvent::new(hydrated, actor, context);
    event.app = app.handle();
    if let Err(handler_error) = hook
        .trigger_tagged_any(&record_tags(collection), &mut event)
        .await
    {
        tracing::warn!(%handler_error, collection = %collection.name, "record enrich hook failed");
        return Err(map_hook_error(
            HookStage::Enrich(error_message),
            &handler_error,
        ));
    }
    let mut enriched = event.record.to_api_map();
    if !had_id && event.record.id().is_empty() {
        enriched.remove("id");
    }
    for key in ["collectionId", "collectionName"] {
        if let Some(value) = record.get(key) {
            enriched.insert(key.to_owned(), value.clone());
        }
    }
    *record = enriched;
    Ok(())
}

/// PocketBase's plural enrich failure envelope (list responses).
pub(crate) const ENRICH_RECORDS_ERROR: &str = "Failed to enrich records.";
/// PocketBase's singular enrich failure envelope (view/create/update).
pub(crate) const ENRICH_RECORD_ERROR: &str = "Failed to enrich record.";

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

/// PocketBase's answer for a handler that returned without calling `e.Next()`
/// and wrote no response: `200 OK` with an empty body.
///
/// Go writes `200` for a handler that returns without writing — not `204` — and
/// sets no content type, so this is a bare [`Response::new`] with an empty
/// body, not a `Json`/`StatusCode` conversion.
pub(crate) fn default_skipped_response() -> axum::response::Response {
    axum::response::Response::new(axum::body::Body::empty())
}

/// Applies the request-level evaluation order to a hook outcome.
///
/// The order is PocketBase's: a response the handler wrote (`e.Written()`) wins;
/// otherwise the derived skip — [`HookOutcome::skip_default`], true when the
/// handler returned without `e.Next()` — answers the empty `200 OK` above;
/// otherwise the endpoint runs its default logic, signalled by `None`. See
/// [`ferrobase_core::HookOutcome`].
pub(crate) fn short_circuit(outcome: &mut HookOutcome) -> Option<axum::response::Response> {
    response_override(outcome).or_else(|| outcome.skip_default.then(default_skipped_response))
}

/// Triggers an API request hook before the handler parses or loads anything.
///
/// The record payload is built lazily, so the no-handler path keeps its exact
/// pre-hook cost. A handler error aborts the request: the caller turns it into
/// PocketBase's generic `400` envelope without parsing the body, running the
/// query or loading the row.
///
/// # Response override and the derived skip (approximation of `e.Written()`/`e.Next()`)
///
/// The return value is the event's [`HookOutcome`]: the opaque response a
/// handler stored (PocketBase's `e.JSON`/`e.String` + `return nil`) plus the
/// derived skip, which `outcome()` computes from the chain cursor. The caller
/// evaluates it with [`short_circuit`]:
///
/// 1. a stored response is returned immediately (the default logic is skipped),
/// 2. otherwise the derived skip answers `200 OK` with an empty body,
/// 3. otherwise the default logic runs.
///
/// A handler that stores a response and then returns an error still wins: the
/// stored response is returned (the error is logged), matching Go where the
/// response is already on the wire. See
/// [`crate::hook_errors::response_override`].
pub(crate) async fn trigger_request(
    app: &App,
    action: RequestAction,
    collection: &Collection,
    record: impl FnOnce() -> Option<Record>,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<HookOutcome, ApiError> {
    let hook = request_hook(app, action);
    if hook.is_empty() {
        // No handler can stop the chain, so the endpoint's default work runs.
        return Ok(HookOutcome {
            response: None,
            skip_default: false,
        });
    }
    let mut event = RecordRequestEvent::new(
        collection.clone(),
        record(),
        actor_from_auth(auth),
        request_context(auth, request),
    )
    .with_request(crate::request_context::shared(request));
    event.app = app.handle();
    // `RecordRequestEvent` carries the collection, and PocketBase's
    // `baseCollectionEventData.Tags()` (`[collection.Id, collection.Name]`)
    // is what `OnRecord*Request` matches, so a handler bound with either
    // identifier observes the request.
    match hook
        .trigger_tagged_any(&record_tags(collection), &mut event)
        .await
    {
        Ok(()) => Ok(event.outcome()),
        Err(handler_error) => {
            tracing::warn!(%handler_error, ?action, collection = %collection.name, "record request hook failed");
            if let Some(response) = response_override(&mut event) {
                // Re-store the downcast response so the caller sees one uniform
                // [`HookOutcome`]; a stored response wins over the error.
                event.set_response(response);
                return Ok(event.outcome());
            }
            Err(map_hook_error(HookStage::Request, &handler_error))
        }
    }
}

/// Builds the API request event handed to a record request hook.
///
/// Kept next to the triggers so the chained write slots
/// ([`trigger_request_chain`]) and the observe-only list/view slot
/// ([`trigger_request`]) build exactly the same payload: the resolved
/// collection, the known target record, the actor derived from the auth
/// context, the request metadata and the app handle.
pub(crate) fn request_event(
    app: &App,
    collection: &Collection,
    record: Option<Record>,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> RecordRequestEvent {
    let mut event = RecordRequestEvent::new(
        collection.clone(),
        record,
        actor_from_auth(auth),
        request_context(auth, request),
    )
    .with_request(crate::request_context::shared(request));
    event.app = app.handle();
    event
}

/// Runs one record write request hook as a PocketBase chain whose terminal
/// element is the endpoint's own pipeline.
///
/// PocketBase wraps `POST`/`PATCH`/`DELETE` in
/// `OnRecord{Create,Update,Delete}Request().Trigger(event, default)`
/// (`apis/record_crud.go:374`, `:515`, `:622`), where `default` is the
/// operation's whole body: parse the request, run the rule and validation, write
/// the row, fire the after-success/after-error model slots, enrich and answer.
/// [`trigger_request_chain`] is that shape: the registered handlers run in
/// priority order and `default` is appended as the last chain element. A handler
/// continues with [`ChainEvent::next`] (`e.Next()`), which runs the default;
/// one that returns without calling it stops the chain, so the default never
/// parses or writes anything.
///
/// # `default` is one-shot
///
/// The chain API stores its terminal element as an `Fn`, but PocketBase's
/// one-off handler (`hook.Trigger(event, oneOffHandlerFuncs...)`) is consumed by
/// its single call and Ferrobase's default body owns non-`Clone` inputs (the
/// `axum` [`Request`](axum::extract::Request)). The body is therefore taken out
/// of a one-shot slot on the first call; a second call (impossible through
/// `ChainEvent::next`, whose cursor is consumed) is a no-op.
///
/// # Response slot
///
/// `default` reports its result through the event's response slot
/// ([`RecordRequestEvent::set_response`]) — the same slot a handler uses for
/// `e.Written()` — so success and pipeline failures (rule denial, validation
/// errors, `404`, database errors) keep their exact HTTP rendering and the
/// `Error::Api` channels (`raw_data`/request-log details) are never rewritten by
/// the hook-error mapping. The returned [`axum::response::Response`] follows
/// PocketBase's evaluation order:
///
/// 1. a response the handler wrote and the default body's answer are merged in
///    write order: the handler's status/headers win and the default body is
///    appended (Go's `net/http`) — [`crate::hook_response::merge_default_response`];
/// 2. otherwise a failed default renders through the request-stage envelope, so
///    a typed [`ferrobase_core::Error::Api`] keeps its status/message/`data`;
/// 3. otherwise no handler let the chain reach the default, so the request
///    answers the un-written `200 OK` with an empty body and nothing was
///    written ([`default_skipped_response`]).
///
/// Case 3 is PocketBase's `next_called == false` + empty response slot: a
/// handler that returned without `e.Next()` skipped the default work. The
/// response slot, not the flag, is what also distinguishes a chain that stopped
/// *after* a `next()` call, where the default may already have run.
///
/// # `e.Written()` does not cancel the default
///
/// PocketBase consults `e.Written()` only in `apis/record_helpers.go:72` (the
/// error envelope) and the JSVM bridge; `e.Next()` always runs the terminal
/// handler. A handler that answers the request and then calls `next()`
/// therefore still writes the row: Go's `net/http` appends the default JSON
/// after the handler's bytes and keeps the handler's status. The previous
/// Ferrobase "written response skips the default" short-circuit is gone; only
/// "no `next()`" skips it.
///
/// [Request]: axum::extract::Request
pub(crate) async fn trigger_request_chain<F>(
    app: &App,
    action: RequestAction,
    mut event: RecordRequestEvent,
    default: F,
) -> axum::response::Response
where
    F: for<'a> FnOnce(&'a mut RecordRequestEvent) -> BoxHookFuture<'a> + Send + 'static,
{
    let hook = request_hook(app, action);
    // The record domain's PocketBase tags: collection name first, then id, so a
    // handler bound with either observes the request exactly once.
    let tags = [event.collection.name.clone(), event.collection.id.clone()];
    let tag_refs = [tags[0].as_str(), tags[1].as_str()];
    // One-shot slot: see "`default` is one-shot" above.
    let slot = Arc::new(Mutex::new(Some(default)));
    // The closure is written inline so the higher-ranked `Fn` bound of the
    // chain trigger drives its inference (a named closure would need a return
    // type annotation the compiler cannot make higher-ranked).
    let chain = hook
        .trigger_chain_tagged_any(&tag_refs, &mut event, move |event| {
            let slot = Arc::clone(&slot);
            Box::pin(async move {
                // PocketBase's default handler runs even when a handler already
                // wrote a response: `e.Next()` always reaches the terminal, and
                // Go's `net/http` keeps the first status line and appends the
                // later body. Take the hook's response aside so the default's
                // own `set_response` cannot drop it, run the default, then
                // merge both in that write order.
                let hook_response = response_override(event);
                let Some(default) = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                else {
                    // A second `next()` (impossible through the chain cursor):
                    // leave the first response in place.
                    if let Some(hook_response) = hook_response {
                        event.set_response(hook_response);
                    }
                    return Ok(());
                };
                let result = default(event).await;
                let default_response = response_override(event);
                if let Some(response) =
                    crate::hook_response::merge_default_response(hook_response, default_response)
                {
                    event.set_response(response);
                }
                result
            })
        })
        .await;
    let next_called = event.next_called();
    if let Some(response) = response_override(&mut event) {
        return response;
    }
    match chain {
        Ok(()) => {
            tracing::debug!(
                next_called,
                ?action,
                collection = %event.collection.name,
                "record request hook chain stopped before the default work"
            );
            default_skipped_response()
        }
        Err(handler_error) => {
            tracing::warn!(
                %handler_error,
                ?action,
                collection = %event.collection.name,
                "record request hook failed"
            );
            map_hook_error(HookStage::Request, &handler_error).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_event_tags_match_pocketbase_hook_tags() {
        // A record model implements `HookTagger`: its tags are
        // `[collection.name, collection.id]` (`core/record_model.go:599-602`).
        let collection = Collection::new_base("posts");
        let collection_id = collection.id.clone();
        assert!(!collection_id.is_empty());
        let event = ModelEvent::new(
            ModelValue::Record(Record::new(Arc::new(collection))),
            ModelAction::Create,
        );
        assert_eq!(
            model_event_tags(&event.model),
            ["posts".to_owned(), collection_id]
        );

        // A record whose collection handle has no id falls back to the name
        // tag, exactly like the record-slot helper (`event_tags`).
        let mut synthetic = Collection::new_base("posts");
        synthetic.id.clear();
        let event = ModelEvent::new(
            ModelValue::Record(Record::new(Arc::new(synthetic))),
            ModelAction::Create,
        );
        assert_eq!(
            model_event_tags(&event.model),
            ["posts".to_owned(), "posts".to_owned()]
        );

        // A non-record model does not implement `HookTagger`, so PocketBase's
        // `baseModelEventData.Tags()` returns the physical table name only
        // (`core/events.go:36-40`); the second tag repeats it so the same
        // single-tag match keeps working.
        let event = ModelEvent::new(
            ModelValue::Other {
                table: "_logs".to_owned(),
                value: json!({}),
            },
            ModelAction::Create,
        );
        assert_eq!(
            model_event_tags(&event.model),
            ["_logs".to_owned(), "_logs".to_owned()]
        );
    }

    #[test]
    fn hook_abort_event_carries_the_raw_hook_error() {
        let error = map_hook_error(
            HookStage::Record(RecordAction::Create),
            &ferrobase_core::Error::Hook("boom".to_owned()),
        );
        assert_eq!(error_event_message(RecordAction::Create, &error), "boom");
        assert_eq!(error_event_raw(&error), None);
    }

    #[test]
    fn typed_hook_abort_event_carries_the_api_message() {
        let error = map_hook_error(
            HookStage::Record(RecordAction::Create),
            &ferrobase_core::Error::api(403, "nope", json!({"reason": "x"})),
        );
        assert_eq!(error.status, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(error_event_message(RecordAction::Create, &error), "nope");
        assert_eq!(error_event_raw(&error), None);
    }

    #[test]
    fn database_failures_keep_the_envelope_and_expose_the_driver_text() {
        let error = crate::hook_errors::with_driver_error(
            ApiError::bad_request(crate::hook_errors::record_hook_message(
                RecordAction::Create,
            )),
            "sqlite error: UNIQUE constraint failed: posts.title",
        );
        assert_eq!(
            error_event_message(RecordAction::Create, &error),
            "Failed to create record."
        );
        assert_eq!(
            error_event_raw(&error).as_deref(),
            Some("sqlite error: UNIQUE constraint failed: posts.title")
        );
    }

    #[test]
    fn non_hook_failures_keep_the_operation_envelope() {
        // Rule denial / database failure: the envelope without raw data.
        let rule = ApiError::bad_request(crate::hook_errors::record_hook_message(
            RecordAction::Update,
        ));
        assert_eq!(
            error_event_message(RecordAction::Update, &rule),
            "Failed to update record."
        );
        assert_eq!(error_event_raw(&rule), None);
        // Field-level validation: `data` is non-empty, so the message stays the
        // envelope even if raw details are attached.
        let field = ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            crate::hook_errors::record_hook_message(RecordAction::Create),
            json!({"title": {"code": "validation_too_long", "message": "Too long."}}),
        );
        assert_eq!(
            error_event_message(RecordAction::Create, &field),
            "Failed to create record."
        );
        // A fetch failure keeps its own 404 message (a 404, never a hook abort).
        let missing = ApiError::not_found_row();
        assert_eq!(
            error_event_message(RecordAction::Delete, &missing),
            "The requested resource wasn't found."
        );
    }
}
