//! Collection persistence: `_collections` rows plus physical table sync.

use ferrobase_db::Database;
use ferrobase_schema::{Collection, CollectionType, delete_table, sync_table, truncate_table};
use rusqlite::{Connection, params};

use crate::error::{Error, Result};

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

    let saved = db
        .with_write(move |conn| {
            sync_table(conn, old.as_ref(), &new).map_err(schema_to_sqlite)?;
            if new.is_view()
                && let Ok(options) = new.view_options_mut()
            {
                options.view_query = user_query;
            }
            upsert(conn, &new)?;
            Ok(new)
        })
        .await
        .map_err(db_error)?;

    *collection = saved;
    Ok(())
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

    let collection = collection.clone();
    db.with_write(move |conn| {
        // `delete_table` drops a view when the collection is a view.
        delete_table(conn, &collection.name).map_err(schema_to_sqlite)?;
        conn.execute("DELETE FROM _collections WHERE id = ?1", [&collection.id])?;
        Ok(())
    })
    .await
    .map_err(Error::Db)
}

/// Removes all rows from a collection table.
pub async fn truncate(db: &Database, collection: &Collection) -> Result<usize> {
    if collection.collection_type == CollectionType::View {
        return Err(Error::Schema(
            "view collections cannot be truncated".to_owned(),
        ));
    }

    let name = collection.name.clone();
    db.with_write(move |conn| truncate_table(conn, &name).map_err(schema_to_sqlite))
        .await
        .map_err(Error::Db)
}

fn upsert(conn: &Connection, collection: &Collection) -> rusqlite::Result<()> {
    let value = collection.to_db_value();
    let fields = value
        .get("fields")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
    let indexes = value
        .get("indexes")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
    let options = value
        .get("options")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Object(Default::default()));

    conn.execute(
        "INSERT INTO _collections
            (id, system, type, name, fields, indexes,
             listRule, viewRule, createRule, updateRule, deleteRule,
             options, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT(id) DO UPDATE SET
            system = excluded.system,
            type = excluded.type,
            name = excluded.name,
            fields = excluded.fields,
            indexes = excluded.indexes,
            listRule = excluded.listRule,
            viewRule = excluded.viewRule,
            createRule = excluded.createRule,
            updateRule = excluded.updateRule,
            deleteRule = excluded.deleteRule,
            options = excluded.options,
            updated = excluded.updated",
        params![
            collection.id,
            collection.system,
            collection.collection_type.as_str(),
            collection.name,
            serde_json::to_string(&fields).unwrap_or_else(|_| "[]".to_owned()),
            serde_json::to_string(&indexes).unwrap_or_else(|_| "[]".to_owned()),
            collection.list_rule,
            collection.view_rule,
            collection.create_rule,
            collection.update_rule,
            collection.delete_rule,
            serde_json::to_string(&options).unwrap_or_else(|_| "{}".to_owned()),
            collection.created,
            collection.updated,
        ],
    )?;
    Ok(())
}

fn schema_to_sqlite(err: ferrobase_schema::SchemaError) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(err))
}
