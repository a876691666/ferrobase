//! Relation `cascadeDelete` handling for the record delete path.
//!
//! Mirrors PocketBase v0.42.3's `core/record_model.go`:
//!
//! - `onRecordDeleteExecute` fetches every collection relation that points to
//!   the deleted collection *before* opening the transaction;
//! - inside one transaction it deletes the record first, then
//!   `cascadeRecordDelete` walks the referencing collections sorted by name,
//!   and for each relation field deletes the referencing records in batches of
//!   up to 8000 ids;
//! - `deleteRefRecords` removes the deleted record id from the referencing
//!   field value and then:
//!     * recursively deletes the record when `cascadeDelete` is set and no
//!       other reference remains (`len(ids) == 0`),
//!     * fails the whole delete with Go's "part of a required relation
//!       reference" error when the field is `required` and no reference
//!       remains,
//!     * otherwise persists the unset value with `SaveNoValidate` (which also
//!       refreshes the `onUpdate` autodate fields and broadcasts a realtime
//!       `update` event after commit).
//!
//! Deleting the record *before* its dependents is also Go's cycle guard: an
//! `A <-> B` relation can never recurse forever because one side is already
//! gone. The explicit `visited` set below additionally makes the recursion
//! immune to dangling references and duplicate field scans.
//!
//! Side effects follow PocketBase's `OnModelAfterDeleteSuccess` semantics,
//! which are deferred to transaction completion:
//!
//! - the delete/update realtime broadcasts are prepared before the row is
//!   removed (Go's delete "dry cache") and only handed to the queue when the
//!   whole tree succeeded; a rolled-back batch drops them;
//! - the record storage directories are removed after commit, so a
//!   cascade delete that rolls back keeps its files;
//! - deleting an auth record also deletes its `_authOrigins`,
//!   `_externalAuths`, `_mfas` and `_otps` rows in the same transaction
//!   (`core/auth_origin_model.go`'s generic `recordRefHooks`) and clears the
//!   realtime clients authenticated against it.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use ferrobase_core::App;
use ferrobase_dbx::{
    And, Builder, Expression, HashExp, RawExpr, SelectQuery, SqliteBuilder, json_each_exists,
    params as dbx_params,
};
use ferrobase_realtime::RecordAction;
use ferrobase_schema::{Collection, Field, FieldType};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::records::{
    DeferredRecord, RealtimeEffect, dbx_bind_values, now_timestamp, prepare_record_broadcast,
    query_one_by_id, sql_value_to_json,
};

/// Go's `cascadeRecordDelete` batch size.
const CASCADE_BATCH_SIZE: usize = 8000;

/// Go's `TruncateCollection` page size (`core/collection_query.go`).
const TRUNCATE_PAGE_SIZE: usize = 500;

/// The auth side tables Go's `recordRefHooks` cleans on auth record delete.
const AUTH_SIDE_TABLES: [&str; 4] = ["_authOrigins", "_externalAuths", "_mfas", "_otps"];

/// Why a cascade delete could not be completed.
#[derive(Debug)]
pub(crate) enum CascadeError {
    /// Go: "the record cannot be deleted because it is part of a required
    /// reference in record %s (%s collection)".
    RequiredReference {
        record_id: String,
        collection_name: String,
    },
    /// A database error while deleting/updating a record.
    Database(String),
    /// A busy/locked database error, kept typed so the delete handler can
    /// retry the whole transaction with PocketBase's schedule.
    Locked(ferrobase_db::Error),
}

impl CascadeError {
    /// Returns `true` when the failure is SQLite lock contention.
    ///
    /// Only these errors are retried; a required-relation failure or any other
    /// database error is terminal.
    pub(crate) fn is_lock_error(&self) -> bool {
        matches!(self, Self::Locked(error) if error.is_lock_error())
    }
}

impl std::fmt::Display for CascadeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequiredReference {
                record_id,
                collection_name,
            } => write!(
                f,
                "the record cannot be deleted because it is part of a required reference in record {record_id} ({collection_name} collection)"
            ),
            Self::Database(message) => f.write_str(message),
            Self::Locked(error) => write!(f, "{error}"),
        }
    }
}

impl From<ferrobase_db::Error> for CascadeError {
    fn from(error: ferrobase_db::Error) -> Self {
        if error.is_lock_error() {
            Self::Locked(error)
        } else {
            Self::Database(error.to_string())
        }
    }
}

impl From<rusqlite::Error> for CascadeError {
    fn from(error: rusqlite::Error) -> Self {
        Self::from(ferrobase_db::Error::Sqlite(error))
    }
}

/// One referencing relation field found by
/// `App.FindCachedCollectionReferences`.
struct Reference {
    collection: Collection,
    fields: Vec<Field>,
}

/// The cascade-wide inputs every recursive step shares: the app snapshot and
/// the reference map built once per root delete.
///
/// Bundled so the recursive helpers stay within clippy's argument budget
/// without an allow.
struct CascadePlan<'a> {
    app: &'a App,
    reference_map: &'a HashMap<String, Vec<Reference>>,
}

/// One referencing record a cascade step must handle.
///
/// Bundled with [`CascadePlan`] for the same reason:
/// [`delete_or_unset_reference`] used to take these six values as separate
/// arguments.
struct ReferenceTarget<'a> {
    /// Collection that holds the referencing record.
    collection: &'a Collection,
    /// Relation field pointing back at the deleted record.
    field: &'a Field,
    /// Whether the relation holds multiple ids.
    multiple: bool,
    /// PocketBase's `cascadeDelete` option for this relation.
    cascade_delete: bool,
    /// Id of the referencing record.
    reference_id: &'a str,
    /// Id of the record being deleted.
    deleted_id: &'a str,
}

/// Deletes `record` from `collection` and recursively applies every relation
/// `cascadeDelete`/unset rule.
///
/// The caller owns the transaction: this function must run inside a
/// [`ferrobase_db::TransactionScope`] (the batch endpoint or the delete
/// handler's own scope). It returns the realtime/file side effects in
/// PocketBase's after-success registration order; the caller applies them only
/// after a successful commit.
pub(crate) async fn delete_record(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
) -> Result<Vec<RealtimeEffect>, CascadeError> {
    let collections = app.collections();
    let references = reference_map(&collections);
    let mut effects = Vec::new();
    let mut visited = HashSet::new();

    let plan = CascadePlan {
        app,
        reference_map: &references,
    };

    delete_tree(&plan, collection, record, &mut effects, &mut visited).await?;

    Ok(effects)
}

/// Builds Go's `FindCachedCollectionReferences` result for every collection
/// in one pass: target collection id -> referencing collections (sorted by
/// name) and their relation fields in field order.
fn reference_map(collections: &[Collection]) -> HashMap<String, Vec<Reference>> {
    let mut map: HashMap<String, Vec<Reference>> = HashMap::new();
    for candidate in collections {
        if candidate.is_view() {
            continue;
        }
        for field in &candidate.fields {
            if field.field_type != FieldType::Relation {
                continue;
            }
            let Ok(options) = field.as_relation() else {
                continue;
            };
            if options.collection_id.is_empty() {
                continue;
            }
            let references = map.entry(options.collection_id.clone()).or_default();
            match references
                .iter_mut()
                .find(|reference| reference.collection.id == candidate.id)
            {
                Some(reference) => reference.fields.push(field.clone()),
                None => references.push(Reference {
                    collection: candidate.clone(),
                    fields: vec![field.clone()],
                }),
            }
        }
    }
    for references in map.values_mut() {
        references.sort_by(|left, right| left.collection.name.cmp(&right.collection.name));
    }
    map
}

/// Returns the referencing collections of `collection`, or an empty slice.
fn references_for<'a>(
    references: &'a HashMap<String, Vec<Reference>>,
    collection: &Collection,
) -> &'a [Reference] {
    references
        .get(&collection.id)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// Deletes every record of `collection` through the normal delete cascade.
///
/// Mirrors PocketBase's `BaseApp.TruncateCollection`
/// (`core/collection_query.go`): one transaction, records read in pages of 500,
/// each record deleted with `txApp.Delete` so relation cascades, auth side
/// tables, file cleanup and realtime broadcasts all run. The returned effects
/// must be applied only after the transaction committed; a failed page (e.g. a
/// required relation reference) rolls the whole truncate back.
///
/// Unlike a bare `DELETE FROM`, a second truncate still returns success with
/// zero records and a rolled-back truncate leaves every row intact.
pub(crate) async fn truncate_collection(
    app: &App,
    collection: &Collection,
) -> Result<Vec<RealtimeEffect>, CascadeError> {
    if app.db().in_transaction_scope() {
        // The caller owns the surrounding scope (and the effects it flushes).
        return truncate_within(app, collection).await;
    }

    let scope = app
        .db()
        .begin_transaction_scope()
        .await
        .map_err(CascadeError::from)?;
    match scope.run(truncate_within(app, collection)).await {
        Ok(effects) => match scope.commit() {
            Ok(()) => Ok(effects),
            Err(error) => {
                tracing::warn!(%error, "truncate transaction commit failed");
                if let Err(rollback) = scope.rollback() {
                    tracing::warn!(%rollback, "truncate transaction rollback failed");
                }
                Err(CascadeError::from(error))
            }
        },
        Err(error) => {
            if let Err(rollback) = scope.rollback() {
                tracing::warn!(%rollback, "truncate transaction rollback failed");
            }
            Err(error)
        }
    }
}

/// The truncate unit of work, already inside the caller's transaction scope.
async fn truncate_within(
    app: &App,
    collection: &Collection,
) -> Result<Vec<RealtimeEffect>, CascadeError> {
    let mut effects = Vec::new();

    loop {
        let ids = select_truncate_page(app, collection).await?;
        if ids.is_empty() {
            return Ok(effects);
        }

        for id in ids {
            // Go's `RecordQuery` hydrates the full record and `Delete(record)`
            // re-reads nothing; the row may already be gone when a self
            // relation cascade removed it earlier in this page.
            let Some(record) = app
                .db()
                .with_conn(|conn| query_one_by_id(conn, collection, &id))
                .await?
            else {
                continue;
            };
            effects.extend(delete_record(app, collection, &record).await?);
        }
    }
}

/// Selects the next page of record ids (Go's `RecordQuery(collection).Limit(500)`).
async fn select_truncate_page(
    app: &App,
    collection: &Collection,
) -> Result<Vec<String>, CascadeError> {
    let statement = SelectQuery::new(&["id"])
        .from_table(collection.name.clone())
        .limit(TRUNCATE_PAGE_SIZE)
        .to_sql()
        .map_err(|error| CascadeError::Database(error.to_string()))?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    Ok(app
        .db()
        .with_conn(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(values.iter()), |row| {
                row.get::<_, String>(0)
            })?;
            rows.collect()
        })
        .await?)
}

/// Deletes one record, then cascades into its dependents (post-order).
///
/// The effects appended for this record (its `delete` broadcast, auth client
/// reset and storage cleanup) are appended *after* the effects of its
/// dependents, matching Go's `txInfo.OnComplete` registration order: the
/// after-success hook of a record runs once its whole cascade has completed.
fn delete_tree<'a>(
    plan: &'a CascadePlan<'a>,
    collection: &'a Collection,
    record: &'a Map<String, Value>,
    effects: &'a mut Vec<RealtimeEffect>,
    visited: &'a mut HashSet<(String, String)>,
) -> Pin<Box<dyn Future<Output = Result<(), CascadeError>> + Send + 'a>> {
    let CascadePlan { app, reference_map } = *plan;
    Box::pin(async move {
        let id = record
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if id.is_empty() {
            return Ok(());
        }
        if !visited.insert((collection.id.clone(), id.clone())) {
            // Already handled (or being handled) in this cascade.
            return Ok(());
        }

        // Go's delete dry-cache: prepare the access-checked broadcast while the
        // row still exists, send it only after the transaction commits.
        let pending = prepare_record_broadcast(app, collection, record, RecordAction::Delete).await;

        let statement = SqliteBuilder::new()
            .delete(
                &collection.name,
                Some(Box::new(HashExp::new(dbx_params([("id", json!(id))])))),
            )
            .to_sql()
            .map_err(|error| CascadeError::Database(error.to_string()))?;
        let values = dbx_bind_values(&statement);
        let sql = statement.sql;
        let deleted = app
            .db()
            .with_write(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
            .await?;
        if deleted == 0 {
            // The record disappeared while the cascade was running (Go's
            // `deleteRefRecords` skips `sql.ErrNoRows`).
            return Ok(());
        }

        if collection.is_auth() {
            delete_auth_side_tables(app, &collection.id, &id).await?;
        }

        // Go fetches the collections referencing *each* deleted record's own
        // collection; the reference map covers the whole collection snapshot.
        let references = references_for(reference_map, collection);

        // The cascade rules are per-record: `same_collection` excludes the record
        // itself, exactly like Go's `refCollection.Id == mainRecord.Collection().Id`
        // branch.
        for reference in references {
            for field in &reference.fields {
                let Ok(options) = field.as_relation() else {
                    continue;
                };
                let multiple = options.max_select > 1;
                let same_collection = reference.collection.id == collection.id;

                loop {
                    let ids = select_reference_ids(
                        app,
                        &reference.collection,
                        field,
                        &id,
                        multiple,
                        same_collection,
                    )
                    .await?;
                    if ids.is_empty() {
                        break;
                    }
                    let total = ids.len();
                    for reference_id in ids {
                        delete_or_unset_reference(
                            plan,
                            ReferenceTarget {
                                collection: &reference.collection,
                                field,
                                multiple,
                                cascade_delete: options.cascade_delete,
                                reference_id: reference_id.as_str(),
                                deleted_id: id.as_str(),
                            },
                            effects,
                            visited,
                        )
                        .await?;
                    }
                    if total < CASCADE_BATCH_SIZE {
                        break;
                    }
                }
            }
        }

        // Go's `OnModelAfterDeleteSuccess` is deferred to transaction completion,
        // so the side effects of a record are registered after its whole subtree.
        effects.push(RealtimeEffect::CleanupRecordFiles {
            collection: collection.clone(),
            record_id: id.clone(),
        });
        if collection.is_auth() {
            effects.push(RealtimeEffect::UnsetAuthRecord {
                collection_id: collection.id.clone(),
                id: id.clone(),
            });
        }
        effects.push(RealtimeEffect::Send(pending));

        Ok(())
    })
}

/// Handles one referencing record: cascade-delete it, fail on a required
/// reference, or unset the deleted id from its relation value.
async fn delete_or_unset_reference(
    plan: &CascadePlan<'_>,
    target: ReferenceTarget<'_>,
    effects: &mut Vec<RealtimeEffect>,
    visited: &mut HashSet<(String, String)>,
) -> Result<(), CascadeError> {
    let CascadePlan { app, .. } = *plan;
    let ReferenceTarget {
        collection: ref_collection,
        field,
        multiple,
        cascade_delete,
        reference_id,
        deleted_id,
    } = target;
    // Go re-fetches the record right before acting so the field value is
    // fresh; a previously cascaded record is simply skipped.
    let Some(mut reference) = load_record(app, ref_collection, reference_id).await? else {
        return Ok(());
    };

    let mut ids = relation_ids(&reference, field, multiple);
    // Go walks the slice backwards and removes the first match from the end.
    if let Some(position) = ids.iter().rposition(|value| value == deleted_id) {
        ids.remove(position);
    }

    // Go only cascades when *this* field has no other references left; a
    // multi-value record that still points to another record is kept, even
    // when another field of the same record still references the deleted row.
    if cascade_delete && ids.is_empty() {
        return delete_tree(plan, ref_collection, &reference, effects, visited).await;
    }

    if field.required == Some(true) && ids.is_empty() {
        return Err(CascadeError::RequiredReference {
            record_id: reference_id.to_owned(),
            collection_name: ref_collection.name.clone(),
        });
    }

    save_unset_reference(app, ref_collection, field, &mut reference, &ids, multiple).await?;
    effects.push(RealtimeEffect::Record(Box::new(DeferredRecord {
        collection: ref_collection.clone(),
        record: reference,
        action: RecordAction::Update,
    })));
    Ok(())
}

/// Persists the new relation value with Go's `SaveNoValidate` side effects:
/// the `onUpdate` autodate fields are refreshed and no field validation runs.
async fn save_unset_reference(
    app: &App,
    collection: &Collection,
    field: &Field,
    record: &mut Map<String, Value>,
    ids: &[String],
    multiple: bool,
) -> Result<(), CascadeError> {
    let value = if multiple {
        Value::Array(ids.iter().map(|id| json!(id)).collect())
    } else {
        Value::String(ids.first().cloned().unwrap_or_default())
    };

    let now = now_timestamp();
    let mut assignments: Vec<(String, SqlValue)> = vec![(
        field.name.clone(),
        match &value {
            Value::String(text) => SqlValue::Text(text.clone()),
            other => SqlValue::Text(other.to_string()),
        },
    )];
    for candidate in &collection.fields {
        if candidate.field_type != FieldType::Autodate {
            continue;
        }
        if candidate
            .as_autodate()
            .is_ok_and(|options| options.on_update)
        {
            assignments.push((candidate.name.clone(), SqlValue::Text(now.clone())));
            record.insert(candidate.name.clone(), json!(now));
        }
    }
    record.insert(field.name.clone(), value);

    let mut fields = ferrobase_dbx::Params::new();
    for (name, value) in assignments {
        fields.insert(name, sql_value_to_json(&value));
    }
    let record_id = record
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let statement = SqliteBuilder::new()
        .update(
            &collection.name,
            fields,
            Some(Box::new(HashExp::new(dbx_params([(
                "id",
                json!(record_id),
            )])))),
        )
        .to_sql()
        .map_err(|error| CascadeError::Database(error.to_string()))?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;

    app.db()
        .with_write(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            Ok(())
        })
        .await?;
    Ok(())
}

/// Loads a record through the scoped transaction connection.
async fn load_record(
    app: &App,
    collection: &Collection,
    id: &str,
) -> Result<Option<Map<String, Value>>, CascadeError> {
    let collection = Arc::new(collection.clone());
    let id = id.to_owned();
    Ok(app
        .db()
        .with_conn(move |conn| query_one_by_id(conn, &collection, &id))
        .await?)
}

/// Returns the `id`s of the records referencing `deleted_id` through `field`.
///
/// Single-value relations are compared directly, multi-value relations use
/// `json_each` like Go's `dbutils.JSONEach` query. Records of the same
/// collection are excluded when the deleted record itself would match.
async fn select_reference_ids(
    app: &App,
    collection: &Collection,
    field: &Field,
    deleted_id: &str,
    multiple: bool,
    same_collection: bool,
) -> Result<Vec<String>, CascadeError> {
    // Multi-value relations use the dbx `json_each` EXISTS expression with the
    // deleted id bound; a single-value relation uses the equality `HashExp`
    // instead.
    let mut terms: Vec<Box<dyn Expression>> = if multiple {
        vec![Box::new(json_each_exists(
            &collection.name,
            &field.name,
            json!(deleted_id),
        ))]
    } else {
        vec![Box::new(HashExp::new(dbx_params([(
            field.name.as_str(),
            json!(deleted_id),
        )])))]
    };
    if same_collection {
        terms.push(Box::new(RawExpr::new("id <> ?", vec![json!(deleted_id)])));
    }
    let statement = SelectQuery::new(&["id"])
        .from_table(collection.name.clone())
        .where_(And::new(terms))
        .limit(CASCADE_BATCH_SIZE)
        .to_sql()
        .map_err(|error| CascadeError::Database(error.to_string()))?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    Ok(app
        .db()
        .with_conn(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(values.iter()), |row| {
                row.get::<_, String>(0)
            })?;
            rows.collect()
        })
        .await?)
}

/// Extracts the relation ids of a stored field value.
fn relation_ids(record: &Map<String, Value>, field: &Field, multiple: bool) -> Vec<String> {
    let value = record.get(&field.name);
    if multiple {
        return match value {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect(),
            // Defensive: a multi field read without JSON parsing.
            Some(Value::String(text)) if !text.is_empty() => {
                serde_json::from_str::<Vec<String>>(text).unwrap_or_default()
            }
            _ => Vec::new(),
        };
    }
    match value {
        Some(Value::String(id)) if !id.is_empty() => vec![id.clone()],
        _ => Vec::new(),
    }
}

/// Deletes the auxiliary rows Go's `recordRefHooks` removes for an auth
/// record, inside the same transaction.
async fn delete_auth_side_tables(
    app: &App,
    collection_id: &str,
    record_id: &str,
) -> Result<(), CascadeError> {
    let collection_id = collection_id.to_owned();
    let record_id = record_id.to_owned();
    app.db()
        .with_write(move |conn| {
            for table in AUTH_SIDE_TABLES {
                delete_auth_side_rows(conn, table, &collection_id, &record_id)?;
            }
            Ok(())
        })
        .await?;
    Ok(())
}

fn delete_auth_side_rows(
    conn: &Connection,
    table: &str,
    collection_id: &str,
    record_id: &str,
) -> rusqlite::Result<()> {
    let statement = SqliteBuilder::new()
        .delete(
            table,
            Some(Box::new(HashExp::new(dbx_params([
                ("collectionRef", json!(collection_id)),
                ("recordRef", json!(record_id)),
            ])))),
        )
        .to_sql()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    conn.execute(
        &statement.sql,
        params_from_iter(dbx_bind_values(&statement).iter()),
    )?;
    Ok(())
}
