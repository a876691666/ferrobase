//! Collection persistence: `_collections` rows plus physical table sync.

use ferrobase_db::Database;
use ferrobase_dbx::{Builder, Executable, HashExp, SqlExpr, SqliteBuilder, params};
use ferrobase_schema::{Collection, Field, FieldType, delete_table, sync_table};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};

use crate::error::{Error, Result};

/// Converts a dbx/JSON parameter into the SQLite value type `rusqlite` binds.
///
/// dbx renders values as [`serde_json::Value`]; the collection paths keep
/// executing on the surrounding `rusqlite` connection so raw SQLite errors
/// (unique constraints, missing tables, ...) stay exactly what the compat
/// tests assert.
pub(crate) fn json_to_sql(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => SqlValue::Integer(i64::from(*value)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                SqlValue::Integer(integer)
            } else {
                SqlValue::Real(number.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(value) => SqlValue::Text(value.clone()),
        Value::Array(_) | Value::Object(_) => SqlValue::Text(value.to_string()),
    }
}

/// SQLite values for a rendered dbx statement, in placeholder order.
pub(crate) fn sqlite_values(expression: &SqlExpr) -> impl Iterator<Item = SqlValue> + '_ {
    expression.params.iter().map(json_to_sql)
}

/// Renders a dbx statement for execution on a `rusqlite` connection.
///
/// Rendering happens through the T02 `Builder`; only the execution stays on
/// `rusqlite` because `save` must keep its existing `with_write` transaction
/// closure (an upsert plus table sync) and the API forwards raw SQLite error
/// text. A build failure is mapped into `rusqlite`'s conversion-error channel
/// so callers keep the pre-migration error type.
pub(crate) fn rendered_sql(query: &impl Executable) -> rusqlite::Result<SqlExpr> {
    query
        .sql_expr()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

/// The `_collections` row payload shared by the insert and upsert paths.
pub(crate) fn collection_params(collection: &Collection) -> ferrobase_dbx::Params {
    let value = collection.to_db_value();
    let fields = value
        .get("fields")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let indexes = value
        .get("indexes")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let options = value
        .get("options")
        .cloned()
        .unwrap_or_else(|| Value::Object(Default::default()));

    params([
        ("id", json!(&collection.id)),
        ("system", json!(collection.system)),
        ("type", json!(collection.collection_type.as_str())),
        ("name", json!(&collection.name)),
        (
            "fields",
            json!(serde_json::to_string(&fields).unwrap_or_else(|_| "[]".to_owned())),
        ),
        (
            "indexes",
            json!(serde_json::to_string(&indexes).unwrap_or_else(|_| "[]".to_owned())),
        ),
        ("listRule", json!(&collection.list_rule)),
        ("viewRule", json!(&collection.view_rule)),
        ("createRule", json!(&collection.create_rule)),
        ("updateRule", json!(&collection.update_rule)),
        ("deleteRule", json!(&collection.delete_rule)),
        (
            "options",
            json!(serde_json::to_string(&options).unwrap_or_else(|_| "{}".to_owned())),
        ),
        ("created", json!(&collection.created)),
        ("updated", json!(&collection.updated)),
    ])
}

/// `INSERT INTO _collections ... ON CONFLICT(id) DO UPDATE`.
fn upsert_query(collection: &Collection) -> ferrobase_dbx::Query {
    SqliteBuilder.upsert("_collections", collection_params(collection), &["id"])
}

/// Inserts or updates a collection and synchronizes its physical table.
///
/// For view collections the fields are derived from the query against the
/// provided collections schema (the same derivation Go applies in
/// `Collection.OnModelSaveExecute`) and written back to `collection`, so
/// callers observe the stored schema. The physical SQLite view is created from
/// the normalized query (`CAST(id AS TEXT)` when needed), while the stored
/// `viewQuery` keeps the user-provided text, like Go.
pub async fn save(
    db: &Database,
    collections: &[Collection],
    collection: &mut Collection,
    old: Option<&Collection>,
) -> Result<()> {
    let mut new = collection.clone();
    let old = old.cloned();
    apply_pocketbase_collection_save_hooks(&mut new, old.as_ref());

    if new.is_view() {
        let collections = collections.to_vec();
        let query = new.view_query().to_owned();
        let derived = db
            .with_write(move |conn| {
                Ok(crate::view_fields::derive_view_fields(
                    conn,
                    &collections,
                    &query,
                ))
            })
            .await
            .map_err(Error::Db)?
            .map_err(Error::Schema)?;
        if derived.missing_id {
            return Err(Error::Schema(
                crate::view_fields::MISSING_ID_COLUMN.to_owned(),
            ));
        }
        new.fields = derived.fields;
        if let Ok(options) = new.view_options_mut() {
            options.view_query = derived.normalized_query;
        }
    }

    let user_query = collection.view_query().to_owned();

    // Go's `OnCollectionSaveExecute` runs the upsert and the record table sync
    // inside one transaction: a failed sync rolls the `_collections` row back
    // with it.
    let saved = db
        .with_write_transaction(move |conn| {
            // Each attempt starts from the pre-save collection: a retried
            // attempt must not inherit mutations applied by the rolled-back
            // one (e.g. a rewritten `viewQuery`). Inside a TransactionScope
            // the helper runs once on the scope connection and leaves rollback
            // to the outer scope, preserving Go's failed-import cache state.
            let mut next = new.clone();
            save_within(conn, old.as_ref(), &mut next, &user_query)?;
            Ok(next)
        })
        .await
        .map_err(db_error)?;

    *collection = saved;
    Ok(())
}

/// The physical save: `_collections` upsert (Go's `e.Next()`) plus the record
/// table/index sync.
///
/// Go measures the row insert **before** syncing the record table (base/auth)
/// and after creating the view (view collections); the order decides which raw
/// error a failing import reports, so it is reproduced here.
fn save_within(
    conn: &Connection,
    old: Option<&Collection>,
    new: &mut Collection,
    user_query: &str,
) -> rusqlite::Result<()> {
    if new.is_view() {
        sync_table(conn, old, new).map_err(schema_to_sqlite)?;
        if let Ok(options) = new.view_options_mut() {
            options.view_query = user_query.to_owned();
        }
        upsert(conn, new)?;
        return Ok(());
    }

    upsert(conn, new)?;
    sync_table(conn, old, new).map_err(schema_to_sqlite)?;
    Ok(())
}

/// PocketBase's collection save hooks (`core/record_model_superusers.go` and
/// `core/collection_model.go`), applied at the persistence boundary so every
/// save path (REST, batch, import) sees the same stored state.
fn apply_pocketbase_collection_save_hooks(new: &mut Collection, old: Option<&Collection>) {
    // `pbSuperusersCollectionSaveExec`: superusers cannot change their name and
    // are not allowed to use OAuth2 at all (a provider login must never create
    // a superuser), while password auth stays forced and standalone OTP always
    // requires MFA.
    if new.name == "_superusers" {
        new.name = "_superusers".to_owned();
        if let Ok(options) = new.options.as_auth_mut() {
            options.oauth2.enabled = false;
            options.oauth2.providers = None;
            options.password_auth.enabled = true;
            if options.otp.enabled {
                options.mfa.enabled = true;
            }
        }
    }

    // `onCollectionSaveExecute`: changing `authRule` invalidates every
    // previously issued token by rotating the auth token secret.
    let auth_rule_changed = match (
        old.and_then(|old| old.options.as_auth().ok()),
        new.options.as_auth().ok(),
    ) {
        (Some(old_options), Some(new_options)) => old_options.auth_rule != new_options.auth_rule,
        _ => false,
    };
    if auth_rule_changed && let Ok(options) = new.options.as_auth_mut() {
        options.rotate_auth_token_secret();
    }
}

/// Unwraps a [`ferrobase_schema::SchemaError::ValidationErrors`] that the sync
/// layer boxed into a `rusqlite::Error` (e.g. an index whose SQL fails) into
/// [`Error::Validation`], so the API can serialize PocketBase's nested `data`
/// validation object instead of a bare 400.
fn db_error(error: ferrobase_db::Error) -> Error {
    if let ferrobase_db::Error::Sqlite(rusqlite::Error::ToSqlConversionFailure(boxed)) = &error
        && let Some(schema_error) = boxed.downcast_ref::<ferrobase_schema::SchemaError>()
    {
        match schema_error {
            ferrobase_schema::SchemaError::Validation(item) => {
                return Error::Validation(vec![item.clone()]);
            }
            ferrobase_schema::SchemaError::ValidationErrors(items) => {
                return Error::Validation(items.clone());
            }
            _ => {}
        }
    }
    Error::Db(error)
}

/// Deletes a collection table/view and its `_collections` row.
pub async fn delete(db: &Database, collection: &Collection) -> Result<()> {
    if collection.system {
        return Err(Error::Schema(
            "system collections cannot be deleted".to_owned(),
        ));
    }

    let delete = SqliteBuilder.delete(
        "_collections",
        Some(Box::new(HashExp::new(params([(
            "id",
            json!(&collection.id),
        )])))),
    );
    let delete_sql = rendered_sql(&delete).map_err(ferrobase_db::Error::Sqlite)?;

    let collection = collection.clone();
    db.with_write_transaction(move |conn| {
        // `delete_table` drops a view when the collection is a view.
        delete_table(conn, &collection.name).map_err(schema_to_sqlite)?;
        conn.execute(
            &delete_sql.sql,
            params_from_iter(sqlite_values(&delete_sql)),
        )?;
        Ok(())
    })
    .await
    .map_err(Error::Db)
}

/// Returns every collection whose relation fields point at `collection`.
///
/// Mirrors PocketBase's `FindCollectionReferences` /
/// `FindCachedCollectionReferences` (`core/collection_query.go`):
///
/// - collection ids listed in `exclude` are skipped, so the caller can exclude
///   the target collection itself and with it self references;
/// - view collections are **not** filtered out: their `_clone_*` fields retain
///   the source relation's `collectionId` and therefore block deleting the
///   referenced collection exactly like Go;
/// - each returned collection carries its matching relation fields in field
///   order.
///
/// Go returns a map, whose iteration order is random. The API message must be
/// deterministic, so the result is sorted by collection name here.
#[must_use]
pub fn find_references(
    collections: &[Collection],
    collection: &Collection,
    exclude: &[String],
) -> Vec<(Collection, Vec<Field>)> {
    let mut references: Vec<(Collection, Vec<Field>)> = Vec::new();

    for candidate in collections {
        if exclude.iter().any(|id| id == &candidate.id) {
            continue;
        }
        let fields: Vec<Field> = candidate
            .fields
            .iter()
            .filter(|field| field.field_type == FieldType::Relation)
            .filter(|field| {
                field
                    .as_relation()
                    .is_ok_and(|options| options.collection_id == collection.id)
            })
            .cloned()
            .collect();
        if !fields.is_empty() {
            references.push((candidate.clone(), fields));
        }
    }

    references.sort_by(|(left, _), (right, _)| left.name.cmp(&right.name));
    references
}

fn upsert(conn: &Connection, collection: &Collection) -> rusqlite::Result<()> {
    let sql = rendered_sql(&upsert_query(collection))?;
    conn.execute(&sql.sql, params_from_iter(sqlite_values(&sql)))?;
    Ok(())
}

fn schema_to_sqlite(err: ferrobase_schema::SchemaError) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-collections-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn users_collection() -> Collection {
        crate::system::system_collections()
            .unwrap()
            .into_iter()
            .find(|collection| collection.name == "users")
            .expect("users collection fixture")
    }

    /// `FindCachedCollectionReferences`: views count, self is excluded through
    /// the `exclude` id and the collection order is deterministic.
    #[test]
    fn find_references_includes_views_excludes_self_and_sorts_by_name() {
        let mut target = Collection::new_base("target");
        target.id = "target123".to_owned();

        let mut zeta = Collection::new_base("zeta_ref");
        zeta.id = "zeta123".to_owned();
        zeta.fields.push(Field::relation("target", "target123", 1));

        let mut alpha = Collection::new_base("alpha_ref");
        alpha.id = "alpha123".to_owned();
        alpha.fields.push(Field::relation("first", "target123", 1));
        alpha.fields.push(Field::relation("second", "target123", 1));
        alpha
            .fields
            .push(Field::relation("unrelated", "other123", 1));

        let mut view = Collection::new_view("view_ref");
        view.id = "view123".to_owned();
        view.fields.push(Field::relation("target", "target123", 1));

        // A self relation on the target is skipped by the exclude list.
        let mut self_referencing = target.clone();
        self_referencing
            .fields
            .push(Field::relation("parent", "target123", 1));

        let collections = vec![self_referencing, zeta, view, alpha];
        let references = find_references(&collections, &target, &["target123".to_owned()]);

        let names: Vec<&str> = references
            .iter()
            .map(|(collection, _)| collection.name.as_str())
            .collect();
        assert_eq!(names, ["alpha_ref", "view_ref", "zeta_ref"]);

        let alpha_fields: Vec<&str> = references[0]
            .1
            .iter()
            .map(|field| field.name.as_str())
            .collect();
        assert_eq!(alpha_fields, ["first", "second"]);
    }

    /// The `_collections` write is rendered by the T02 `Builder`: one INSERT
    /// with the conflict target that excludes `id` from the update set.
    #[test]
    fn collection_upsert_is_rendered_by_the_dbx_builder() {
        let collection = users_collection();
        let sql = upsert_query(&collection).to_sql().expect("render upsert");

        assert!(
            sql.sql.starts_with(r#"INSERT INTO "_collections" ("#),
            "{}",
            sql.sql
        );
        assert!(
            sql.sql.contains(r#"ON CONFLICT ("id") DO UPDATE SET"#),
            "{}",
            sql.sql
        );
        assert!(
            sql.sql.contains(r#""name" = excluded."name""#),
            "{}",
            sql.sql
        );
        assert!(!sql.sql.contains(r#""id" = excluded."id""#), "{}", sql.sql);
        assert_eq!(sql.params.len(), 14);
        assert!(sql.params.contains(&json!(&collection.id)));
        assert!(sql.params.contains(&json!(&collection.name)));
    }

    /// An upsert against an existing id updates the row in place; `_collections`
    /// is reloaded through the dbx `SelectQuery` in `system::load`.
    #[tokio::test]
    async fn upsert_and_select_roundtrip_through_dbx() {
        let dir = temp_dir("upsert-update");
        let db = Database::open(dir.join("data.db")).await.unwrap();

        let collection = users_collection();
        db.with_write(|conn| upsert(conn, &collection))
            .await
            .unwrap();
        db.with_write(|conn| upsert(conn, &collection))
            .await
            .unwrap();

        let loaded = crate::system::load(&db).await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, collection.id);
        assert_eq!(loaded[0].name, collection.name);
        assert_eq!(loaded[0].collection_type, collection.collection_type);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// SQLite's raw unique-constraint text must still reach the caller: the
    /// collections import response embeds it verbatim.
    #[tokio::test]
    async fn upsert_preserves_raw_sqlite_constraint_error_text() {
        let dir = temp_dir("upsert-unique");
        let db = Database::open(dir.join("data.db")).await.unwrap();

        let collection = users_collection();
        db.with_write(|conn| upsert(conn, &collection))
            .await
            .unwrap();

        let mut duplicate = collection.clone();
        duplicate.id = "rduplicatetest1".to_owned();
        let error = db
            .with_write(move |conn| upsert(conn, &duplicate))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.starts_with("sqlite error: "), "{message}");
        assert!(
            message.contains("UNIQUE constraint failed: _collections.name"),
            "{message}"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
