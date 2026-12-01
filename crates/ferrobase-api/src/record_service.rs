//! Public record service for the Rust-native record model (W22/W23).
//!
//! [`RecordService`] is the supported, public way to find, save and delete a
//! [`ferrobase_record::Record`](ferrobase_record::Record) from Rust code
//! without going through HTTP. It deliberately reuses the **existing** record
//! pipeline instead of reimplementing it:
//!
//! - creates go through [`crate::records::create_record_internal`] (the same
//!   path OAuth2/internal creates use),
//! - updates go through the factored core of the HTTP update handler
//!   ([`crate::records::update_record_with_rules`]) so the collection rule,
//!   field preparation, validation, token-key rotation and realtime broadcast
//!   are identical,
//! - deletes go through the factored core of the HTTP delete handler
//!   ([`crate::records::delete_record_with_rules`]) including the relation
//!   cascade, lock retry and realtime effect dispatch.
//!
//! The service only exposes [`ferrobase_core::App`], [`ferrobase_schema::Collection`],
//! [`ferrobase_record::Record`] and [`crate::ApiError`]; no axum type appears in
//! its public surface. Errors are returned as [`crate::ApiError`] so callers can
//! reproduce PocketBase's exact `status`/`message`/`data` envelope.
//!
//! # Rules and visibility
//!
//! `save` and `delete` enforce the collection's `createRule`/`updateRule`/
//! `deleteRule` exactly like the HTTP handlers (a `nil` rule means "superusers
//! only", `""` is public). `find_by_id` is a raw point read that bypasses view
//! rules, mirroring Go's `FindRecordById`; use the HTTP API when a read must be
//! evaluated against the `viewRule`. Deletes use the same
//! rule-versus-missing-row 404 distinction as `DELETE .../records/{id}`.
//!
//! # Custom data and files
//!
//! [`ferrobase_record::Record::json`] (and therefore [`RecordService::save`])
//! excludes the custom (unknown field) map, so custom values are never
//! persisted.
//!
//! Staged files are **not** supported by `save` yet. The exact gap is at the
//! bytes: [`ferrobase_record::StagedFile`] only records `field`/`name`/`size`/
//! `content_type`, while the existing upload path
//! ([`crate::records::apply_uploads`]) needs `ferrobase_files::Upload` values
//! produced by the multipart body reader. `save` therefore rejects a record
//! with staged files (`400`) instead of silently dropping them; once the record
//! model can carry upload bytes (or the upload path accepts an
//! `Upload`-producing adapter) this is the single place to wire it in.
//!
//! # Hooks
//!
//! `save` and `delete` are the trigger points for the core record hooks
//! ([`ferrobase_core::AppHooks::on_record_create`] and the matching
//! update/delete/success/error slots). The before slot runs after the service's
//! own view/staged-file checks but **before** the shared pipeline's rules and
//! validation (PocketBase's `OnRecordCreate`/`OnRecordUpdate` stage); the
//! success slot runs after the row and realtime broadcast exist; the error slot
//! runs for every failure after the before hook. This commit deliberately wires
//! the hooks only through this service seam: the HTTP create/update/delete
//! handlers still bypass them and keep their byte-identical behavior.
//!
//! # Example
//!
//! ```no_run
//! use ferrobase_api::record_service::RecordAppExt;
//! use ferrobase_record::Record;
//!
//! # async fn example(app: &ferrobase_core::App, collection: std::sync::Arc<ferrobase_schema::Collection>) -> Result<(), ferrobase_api::ApiError> {
//! let mut record = Record::new(collection);
//! record.set("title", "Hello");
//! let outcome = app.record_service().save(&mut record, None).await?;
//! assert!(outcome.created);
//! assert!(!record.id().is_empty());
//! # Ok(())
//! # }
//! ```

use std::sync::Arc;

use ferrobase_core::{App, AsyncHook, RecordAction, RecordErrorEvent, RecordEvent};
use ferrobase_record::{Actor, ProxyRecord, Record, RequestContext};
use ferrobase_schema::Collection;
use serde_json::{Map, Value};

use crate::auth::AuthContext;
use crate::error::ApiError;
use crate::records::{
    create_record_internal, delete_record_with_rules, expand_record, query_one_by_id,
    record_fetch_db_error, update_record_with_rules,
};

/// The result of a successful [`RecordService::save`].
///
/// `record` is the hydrated record returned by the save pipeline; the record
/// passed to `save` is hydrated in place with the same state. `created`
/// reports whether the call performed a create (`true`) or an update
/// (`false`).
#[derive(Debug, Clone)]
pub struct SaveOutcome {
    /// The stored record, refreshed from the database row.
    pub record: Record,
    /// `true` when a new row was inserted, `false` for an update.
    pub created: bool,
}

/// A public find/save/delete facade over the existing record pipeline.
///
/// Obtain one with [`RecordAppExt::record_service`] (or construct it directly
/// from a borrowed [`App`]).
#[derive(Clone, Copy)]
pub struct RecordService<'a> {
    app: &'a App,
}

/// Adds [`App::record_service`] to [`ferrobase_core::App`].
pub trait RecordAppExt {
    /// Returns a [`RecordService`] bound to this app.
    fn record_service(&self) -> RecordService<'_>;
}

impl RecordAppExt for App {
    fn record_service(&self) -> RecordService<'_> {
        RecordService { app: self }
    }
}

impl<'a> RecordService<'a> {
    /// Creates a service for `app`.
    #[must_use]
    pub fn new(app: &'a App) -> Self {
        Self { app }
    }

    /// Returns the app this service writes through.
    #[must_use]
    pub fn app(&self) -> &'a App {
        self.app
    }

    /// Loads a record by id, or `None` when the row does not exist.
    ///
    /// This is the Rust equivalent of Go's `FindRecordById`: it performs the
    /// plain `WHERE id = ?` point read and does **not** evaluate the collection
    /// `viewRule` (use the HTTP API for a rule-scoped read). The returned
    /// [`Record`] has its original snapshot populated, so it can be mutated
    /// and passed to [`RecordService::save`] for an update.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] for database failures (with PocketBase's
    /// `recordFetchError` mapping of timeouts/missing tables to `404`).
    pub async fn find_by_id(
        &self,
        collection: &Collection,
        id: &str,
    ) -> Result<Option<Record>, ApiError> {
        self.find_by_id_with_expand(collection, id, "", None).await
    }

    /// Loads a record by id and, when `expand` is non-empty, resolves the
    /// relation expansion specification against `actor` before hydrating the
    /// [`Record`].
    ///
    /// `expand` uses PocketBase's comma-separated syntax (`"author,tags"`);
    /// nested paths follow the same rules as the HTTP `?expand=` parameter.
    ///
    /// # Errors
    ///
    /// Same as [`RecordService::find_by_id`].
    pub async fn find_by_id_with_expand(
        &self,
        collection: &Collection,
        id: &str,
        expand: &str,
        actor: Option<&AuthContext>,
    ) -> Result<Option<Record>, ApiError> {
        let collection_for_query = Arc::new(collection.clone());
        let id_for_query = id.to_owned();
        let row = self
            .app
            .db()
            .with_conn_retry(move |conn| {
                query_one_by_id(conn, &collection_for_query, &id_for_query)
            })
            .await
            .map_err(record_fetch_db_error)?;

        let Some(mut data) = row else {
            return Ok(None);
        };
        if !expand.is_empty() {
            expand_record(self.app, collection, &mut data, expand, actor, None).await;
        }
        record_from_map(Arc::new(collection.clone()), data).map(Some)
    }

    /// Saves `record`: inserts it when it has no persisted original snapshot,
    /// otherwise updates the existing row.
    ///
    /// A record is treated as new when its id is empty or its original
    /// snapshot is empty (a [`Record`] built from scratch or with
    /// [`Record::with_id`]). A record loaded with [`RecordService::find_by_id`]
    /// or returned by a previous save has an original snapshot and is updated.
    ///
    /// On success `record` is hydrated in place from the stored row (new id,
    /// data and original snapshot) and the same snapshot is returned in
    /// [`SaveOutcome::record`].
    ///
    /// # Rules
    ///
    /// Creates evaluate `createRule`, updates evaluate `updateRule`; a `nil`
    /// rule means "superusers only" and `""` is public. Pass the request's
    /// [`AuthContext`] as `actor` to evaluate `{:auth.*}` inside rules. There
    /// is no HTTP request, so `@request.*` resolves to its default context.
    ///
    /// # Errors
    ///
    /// Returns the same [`ApiError`] envelopes as the HTTP create/update
    /// endpoints (`403` for a `nil` rule, `400 Failed to create record.` /
    /// `Failed to update record.` validation envelopes, `404` for a denied
    /// update rule or a missing row). A record with staged files is rejected
    /// with `400` because the upload path is not wired to the record model yet.
    pub async fn save(
        &self,
        record: &mut Record,
        actor: Option<&AuthContext>,
    ) -> Result<SaveOutcome, ApiError> {
        let collection = record.collection().clone();
        if collection.is_view() {
            return Err(ApiError::bad_request("Unsupported collection type."));
        }
        if !record.staged_files().is_empty() {
            return Err(ApiError::bad_request(
                "RecordService does not support staged file uploads yet.",
            ));
        }

        let data = record.json().as_object().cloned().unwrap_or_else(Map::new);
        let creating = record.id().is_empty() || record.original_id().is_empty();
        let action = if creating {
            RecordAction::Create
        } else {
            RecordAction::Update
        };

        let actor_model = actor_from_auth(actor);
        let context = record_context(actor_model.as_ref());
        let tag = collection.name.clone();
        let hooks = self.app.hooks();
        let (before, success, error_hook) = if creating {
            (
                &hooks.on_record_create,
                &hooks.on_record_create_success,
                &hooks.on_record_create_error,
            )
        } else {
            (
                &hooks.on_record_update,
                &hooks.on_record_update_success,
                &hooks.on_record_update_error,
            )
        };

        // PocketBase's `OnRecordCreate`/`OnRecordUpdate` stage: the service's
        // local checks ran, the pipeline's rule/validation steps run next. A
        // hook failure aborts before anything is written and fires the error
        // hook, mirroring Go's trigger return value.
        let mut event =
            RecordEvent::new(record.clone(), actor_model.clone(), context.clone(), action);
        if let Err(hook_error) = before.trigger_tagged(&tag, &mut event).await {
            let failure = ApiError::internal("Something went wrong while processing your request.");
            trigger_record_error(
                error_hook,
                &tag,
                record,
                actor_model,
                context,
                action,
                failure.message.clone(),
            )
            .await;
            tracing::warn!(%hook_error, "record save before hook failed");
            return Err(failure);
        }

        let saved = if creating {
            create_record_internal(self.app, &collection, data, actor, None).await
        } else {
            // Target the persisted row, not a mutated id: if the caller changed
            // the primary key, the shared pipeline reports Go's
            // `validation_pk_change` error for the submitted `id`.
            let id = record.original_id().to_owned();
            update_record_with_rules(
                self.app,
                &collection,
                &id,
                data,
                Vec::new(),
                actor,
                None,
                None,
                false,
            )
            .await
        };

        let saved = match saved {
            Ok(saved) => saved,
            Err(error) => {
                trigger_record_error(
                    error_hook,
                    &tag,
                    record,
                    actor_model,
                    context,
                    action,
                    error.message.clone(),
                )
                .await;
                return Err(error);
            }
        };

        let saved = match hydrate(record, saved) {
            Ok(saved) => saved,
            Err(error) => {
                trigger_record_error(
                    error_hook,
                    &tag,
                    record,
                    actor_model,
                    context,
                    action,
                    error.message.clone(),
                )
                .await;
                return Err(error);
            }
        };

        let mut event = RecordEvent::new(saved.clone(), actor_model, context, action);
        if let Err(hook_error) = success.trigger_tagged(&tag, &mut event).await {
            // The row is already committed: an after-success hook cannot roll
            // it back, so the error is logged and the save still succeeds.
            tracing::warn!(%hook_error, "record save success hook failed");
        }

        Ok(SaveOutcome {
            record: saved,
            created: creating,
        })
    }

    /// Deletes `record`, enforcing `deleteRule` first.
    ///
    /// The delete runs through the existing cascade path: relation references
    /// are cleaned up, the whole unit is transactional and realtime delete
    /// events are dispatched exactly like `DELETE .../records/{id}`.
    ///
    /// # Errors
    ///
    /// Returns `403` when `deleteRule` is `nil` and the actor is not a
    /// superuser, `404` when the rule denies the row (or the row is missing),
    /// and `400 Failed to delete record. ...` when the cascade fails, matching
    /// the HTTP endpoint's envelopes.
    pub async fn delete(
        &self,
        record: &Record,
        actor: Option<&AuthContext>,
    ) -> Result<(), ApiError> {
        let actor_model = actor_from_auth(actor);
        let context = record_context(actor_model.as_ref());
        let tag = record.collection().name.clone();
        let hooks = self.app.hooks();

        // PocketBase's `OnRecordDelete` stage: fires before the rule check and
        // the write. A hook failure aborts the delete and fires the error hook.
        let mut event = RecordEvent::new(
            record.clone(),
            actor_model.clone(),
            context.clone(),
            RecordAction::Delete,
        );
        if let Err(hook_error) = hooks
            .on_record_delete
            .trigger_tagged(&tag, &mut event)
            .await
        {
            let failure = ApiError::internal("Something went wrong while processing your request.");
            trigger_record_error(
                &hooks.on_record_delete_error,
                &tag,
                record,
                actor_model,
                context,
                RecordAction::Delete,
                failure.message.clone(),
            )
            .await;
            tracing::warn!(%hook_error, "record delete before hook failed");
            return Err(failure);
        }

        match delete_record_with_rules(self.app, record.collection(), record.id(), actor, None)
            .await
        {
            Ok(()) => {
                let mut event =
                    RecordEvent::new(record.clone(), actor_model, context, RecordAction::Delete);
                if let Err(hook_error) = hooks
                    .on_record_delete_success
                    .trigger_tagged(&tag, &mut event)
                    .await
                {
                    tracing::warn!(%hook_error, "record delete success hook failed");
                }
                Ok(())
            }
            Err(error) => {
                trigger_record_error(
                    &hooks.on_record_delete_error,
                    &tag,
                    record,
                    actor_model,
                    context,
                    RecordAction::Delete,
                    error.message.clone(),
                )
                .await;
                Err(error)
            }
        }
    }
}

/// Maps the API auth context onto the record crate's plain actor.
///
/// `ferrobase-record` must not depend on `ferrobase-api` (or `ferrobase-auth`),
/// so the record event carries the neutral [`Actor`] shape.
fn actor_from_auth(auth: Option<&AuthContext>) -> Option<Actor> {
    auth.map(|context| Actor {
        id: context.record.id.clone(),
        collection: context.record.collection_name.clone(),
        is_superuser: context.record.is_superuser(),
    })
}

/// Builds the request metadata for a service call.
///
/// There is no HTTP request on the service path, so PocketBase's
/// `@request.context` stays `default`; only the actor is propagated.
fn record_context(actor: Option<&Actor>) -> RequestContext {
    RequestContext {
        actor: actor.cloned(),
        ..RequestContext::default()
    }
}

/// Fires an `on_record_*_error` hook and logs a handler failure.
///
/// Called on every failure path after the before hook (rule denial, validation,
/// database error, hydration error). The error hook cannot change the returned
/// [`ApiError`], matching PocketBase's after-error stage.
async fn trigger_record_error(
    hook: &AsyncHook<RecordErrorEvent>,
    tag: &str,
    record: &Record,
    actor: Option<Actor>,
    context: RequestContext,
    action: RecordAction,
    message: String,
) {
    let mut event = RecordErrorEvent::new(record.clone(), actor, context, action, message);
    if let Err(error) = hook.trigger_tagged(tag, &mut event).await {
        tracing::warn!(%error, "record error hook failed");
    }
}

/// Saves a [`ProxyRecord`] (W23 convenience).
///
/// This is a free function rather than an inherent `impl ProxyRecord` because
/// the proxy type lives in `ferrobase-record`; adding an inherent impl from
/// `ferrobase-api` would be a cross-crate inherent impl, which Rust forbids.
/// The proxy's underlying record is hydrated in place.
///
/// # Errors
///
/// Same as [`RecordService::save`].
pub async fn save_proxy_record(
    app: &App,
    proxy: &mut ProxyRecord,
    actor: Option<&AuthContext>,
) -> Result<SaveOutcome, ApiError> {
    app.record_service().save(proxy.record_mut(), actor).await
}

/// Deletes a [`ProxyRecord`] (W23 convenience).
///
/// See [`save_proxy_record`] for why this is a free function.
///
/// # Errors
///
/// Same as [`RecordService::delete`].
pub async fn delete_proxy_record(
    app: &App,
    proxy: &ProxyRecord,
    actor: Option<&AuthContext>,
) -> Result<(), ApiError> {
    app.record_service().delete(proxy.record(), actor).await
}

/// Builds a [`Record`] from a stored row map.
///
/// The API-only `collectionId`/`collectionName` helper keys the record
/// endpoints add for serialization are not part of the record model.
fn record_from_map(
    collection: Arc<Collection>,
    mut data: Map<String, Value>,
) -> Result<Record, ApiError> {
    data.remove("collectionId");
    data.remove("collectionName");
    Record::from_data(collection, data).map_err(|error| {
        tracing::warn!(%error, "record service hydration failed");
        ApiError::internal("Something went wrong while processing your request.")
    })
}

/// Replaces `record` with the stored row and returns the hydrated snapshot.
fn hydrate(record: &mut Record, data: Map<String, Value>) -> Result<Record, ApiError> {
    let collection = Arc::clone(record.collection_arc());
    let hydrated = record_from_map(collection, data)?;
    *record = hydrated.clone();
    Ok(hydrated)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    use ferrobase_core::Config;
    use ferrobase_schema::{Collection, Field};

    use super::*;

    type Seen = Arc<Mutex<Vec<String>>>;

    fn test_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-api-record-service-{}-{}-{label}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// Binds one `label-before` / `label-success` / `label-error` triple to the
    /// create hooks.
    fn bind_create_hooks(app: &mut App, seen: &Seen) {
        let before = Arc::clone(seen);
        app.hooks_mut().on_record_create.bind(move |event| {
            let before = Arc::clone(&before);
            let action = event.action;
            Box::pin(async move {
                before
                    .lock()
                    .unwrap()
                    .push(format!("create-before-{action:?}"));
                Ok(())
            })
        });
        let success = Arc::clone(seen);
        app.hooks_mut().on_record_create_success.bind(move |event| {
            let success = Arc::clone(&success);
            let action = event.action;
            Box::pin(async move {
                success
                    .lock()
                    .unwrap()
                    .push(format!("create-success-{action:?}"));
                Ok(())
            })
        });
        let error = Arc::clone(seen);
        app.hooks_mut().on_record_create_error.bind(move |event| {
            let error = Arc::clone(&error);
            let action = event.action;
            let message = event.error.clone();
            Box::pin(async move {
                error
                    .lock()
                    .unwrap()
                    .push(format!("create-error-{action:?}:{message}"));
                Ok(())
            })
        });
    }

    fn bind_update_hooks(app: &mut App, seen: &Seen) {
        let before = Arc::clone(seen);
        app.hooks_mut().on_record_update.bind(move |event| {
            let before = Arc::clone(&before);
            let action = event.action;
            Box::pin(async move {
                before
                    .lock()
                    .unwrap()
                    .push(format!("update-before-{action:?}"));
                Ok(())
            })
        });
        let success = Arc::clone(seen);
        app.hooks_mut().on_record_update_success.bind(move |event| {
            let success = Arc::clone(&success);
            let action = event.action;
            Box::pin(async move {
                success
                    .lock()
                    .unwrap()
                    .push(format!("update-success-{action:?}"));
                Ok(())
            })
        });
    }

    fn bind_delete_hooks(app: &mut App, seen: &Seen) {
        let before = Arc::clone(seen);
        app.hooks_mut().on_record_delete.bind(move |event| {
            let before = Arc::clone(&before);
            let action = event.action;
            Box::pin(async move {
                before
                    .lock()
                    .unwrap()
                    .push(format!("delete-before-{action:?}"));
                Ok(())
            })
        });
        let success = Arc::clone(seen);
        app.hooks_mut().on_record_delete_success.bind(move |event| {
            let success = Arc::clone(&success);
            let action = event.action;
            Box::pin(async move {
                success
                    .lock()
                    .unwrap()
                    .push(format!("delete-success-{action:?}"));
                Ok(())
            })
        });
    }

    /// Creates a public (rule-less) base collection with a `title` text field.
    async fn public_collection(app: &App, name: &str) -> Collection {
        let mut collection = Collection::new_base(name);
        collection.add_field(Field::text("title"));
        collection.create_rule = Some(String::new());
        collection.update_rule = Some(String::new());
        collection.delete_rule = Some(String::new());
        app.save_collection(&mut collection, None)
            .await
            .expect("save collection");
        collection
    }

    #[tokio::test]
    async fn record_hooks_run_before_then_after_success_and_filter_by_collection() {
        let dir = test_dir("order");
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));

        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        bind_create_hooks(&mut app, &seen);
        bind_update_hooks(&mut app, &seen);
        bind_delete_hooks(&mut app, &seen);

        // A tag that does not match the saved collection must be skipped.
        let wrong = Arc::clone(&seen);
        app.hooks_mut()
            .on_record_create
            .bind_tagged("some_other_collection", 0, move |_| {
                let wrong = Arc::clone(&wrong);
                Box::pin(async move {
                    wrong.lock().unwrap().push("wrong-tag".to_owned());
                    Ok(())
                })
            });
        // A matching tag runs before the untagged handler (lower priority).
        let tagged = Arc::clone(&seen);
        app.hooks_mut()
            .on_record_create
            .bind_tagged("hook_posts", -10, move |_| {
                let tagged = Arc::clone(&tagged);
                Box::pin(async move {
                    tagged.lock().unwrap().push("tagged-create".to_owned());
                    Ok(())
                })
            });

        app.bootstrap().await.expect("bootstrap");
        let posts = public_collection(&app, "hook_posts").await;

        let mut record = Record::new(Arc::new(posts));
        record.set("title", "one");
        let created = app
            .record_service()
            .save(&mut record, None)
            .await
            .expect("create record");
        assert!(created.created);
        assert!(!record.id().is_empty());

        record.set("title", "two");
        let updated = app
            .record_service()
            .save(&mut record, None)
            .await
            .expect("update record");
        assert!(!updated.created);

        app.record_service()
            .delete(&record, None)
            .await
            .expect("delete record");

        let seen = seen.lock().unwrap();
        assert_eq!(
            *seen,
            vec![
                "tagged-create".to_owned(),
                "create-before-Create".to_owned(),
                "create-success-Create".to_owned(),
                "update-before-Update".to_owned(),
                "update-success-Update".to_owned(),
                "delete-before-Delete".to_owned(),
                "delete-success-Delete".to_owned(),
            ]
        );
        assert!(
            !seen.iter().any(|entry| entry == "wrong-tag"),
            "a tag for another collection must not run: {seen:?}"
        );

        drop(seen);
        app.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn record_create_error_path_fires_the_error_hook_not_success() {
        let dir = test_dir("error");
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        bind_create_hooks(&mut app, &seen);
        app.bootstrap().await.expect("bootstrap");

        // A `nil` create rule means "superusers only"; the anonymous service
        // actor is rejected inside the pipeline, after the before hook.
        let mut locked = public_collection(&app, "hook_locked").await;
        let previous = locked.clone();
        locked.create_rule = None;
        app.save_collection(&mut locked, Some(&previous))
            .await
            .expect("lock create rule");

        let mut record = Record::new(Arc::new(locked));
        record.set("title", "denied");
        let error = app
            .record_service()
            .save(&mut record, None)
            .await
            .expect_err("an anonymous create against a nil rule must fail");
        assert_eq!(error.status, axum::http::StatusCode::FORBIDDEN);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "before + error only: {seen:?}");
        assert_eq!(seen[0], "create-before-Create");
        assert!(
            seen[1].starts_with("create-error-Create:"),
            "unexpected error event: {}",
            seen[1]
        );
        assert!(!seen[1].is_empty());

        drop(seen);
        app.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
