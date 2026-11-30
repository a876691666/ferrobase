//! Collection persistence: `_collections` rows plus physical table sync.

use ferrobase_db::Database;
use ferrobase_schema::{
    Collection, CollectionType, delete_table, materialize_view_fields, sync_table, truncate_table,
};
use rusqlite::{Connection, params};

use crate::error::{Error, Result};

/// Inserts or updates a collection and synchronizes its physical table.
///
/// For view collections the fields are regenerated from the query (the same
/// materialization Go applies in `Collection.OnModelSaveExecute`) and written
/// back to `collection`, so callers observe the stored schema.
pub async fn save(
    db: &Database,
    collection: &mut Collection,
    old: Option<&Collection>,
) -> Result<()> {
    let mut new = collection.clone();
    let old = old.cloned();

    let saved = db
        .with_write(move |conn| {
            if new.is_view() {
                materialize_view_fields(conn, &mut new).map_err(schema_to_sqlite)?;
            }
            sync_table(conn, old.as_ref(), &new).map_err(schema_to_sqlite)?;
            upsert(conn, &new)?;
            Ok(new)
        })
        .await
        .map_err(Error::Db)?;

    *collection = saved;
    Ok(())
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
