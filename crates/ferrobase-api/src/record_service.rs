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

use ferrobase_core::App;
use ferrobase_record::{ProxyRecord, Record};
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

        let saved = if creating {
            create_record_internal(self.app, &collection, data, actor, None).await?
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
            .await?
        };

        let saved = hydrate(record, saved)?;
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
        delete_record_with_rules(self.app, record.collection(), record.id(), actor, None).await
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
