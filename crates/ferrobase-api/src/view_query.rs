//! View query introspection for `POST /api/collections/meta/dry-run-view`.
//!
//! Field derivation is shared with the actual view collection create/update
//! path (`ferrobase_core::view_fields`), so the dry-run preview and the stored
//! schema can never diverge. This module only adds the 10-record sample.
//!
//! NB! The query is interpolated into SQL. Like PocketBase this method is
//! vulnerable to SQL injection and must only be called with trusted input
//! (the dashboard's superuser-only view editor).

use std::collections::HashSet;

use ferrobase_core::App;
use ferrobase_core::view_fields::{MISSING_ID_COLUMN, derive_view_fields};
use ferrobase_schema::{Collection, Field, FieldType};
use rusqlite::Connection;
use serde_json::{Map, Value, json};

/// Result of a successful dry-run.
pub struct DryRunViewResult {
    /// Fields derived from the query (same shape as a view collection's fields).
    pub fields: Vec<Field>,
    /// Up to `sample_size` sample records, shaped like PocketBase records.
    pub sample: Vec<Value>,
}

/// Parses and samples `query`, returning the inferred fields and sample records.
pub(crate) async fn dry_run(
    app: &App,
    query: &str,
    sample_size: usize,
) -> Result<DryRunViewResult, String> {
    let collections = app.collections();
    app.db()
        .with_write(move |conn| Ok(run(conn, &collections, query, sample_size)))
        .await
        .map_err(|error| error.to_string())?
}

fn run(
    conn: &Connection,
    collections: &[Collection],
    query: &str,
    sample_size: usize,
) -> Result<DryRunViewResult, String> {
    let derived = derive_view_fields(conn, collections, query)?;
    if derived.missing_id {
        return Err(MISSING_ID_COLUMN.to_owned());
    }

    let mut temp_collection = Collection::new_view(format!("temp_view_{}", random_string(5)));
    temp_collection.assign_generated_id();
    temp_collection.fields = derived.fields.clone();

    let sql = format!(
        "SELECT * FROM ({}) LIMIT {sample_size}",
        derived.normalized_query
    );
    let sample = sample_records(conn, &temp_collection, &sql)?;

    Ok(DryRunViewResult {
        fields: derived.fields,
        sample,
    })
}

fn sample_records(
    conn: &Connection,
    collection: &Collection,
    sql: &str,
) -> Result<Vec<Value>, String> {
    let mut statement = conn.prepare(sql).map_err(|error| error.to_string())?;
    let mut rows = statement.query([]).map_err(|error| error.to_string())?;

    let mut sample = Vec::new();
    let mut seen_ids = HashSet::new();

    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let mut record =
            crate::records::row_to_record(collection, row).map_err(|error| error.to_string())?;
        normalize_number_values(&mut record, &collection.fields);

        let id = match record.get("id") {
            Some(Value::String(id)) if !id.is_empty() => id.clone(),
            Some(Value::String(_)) | Some(Value::Null) | None => return Err(empty_ids_error()),
            Some(other) if !other.to_string().is_empty() => other.to_string(),
            Some(_) => return Err(empty_ids_error()),
        };
        if !seen_ids.insert(id) {
            return Err("the query could return records with non-unique ids".to_owned());
        }

        let mut output = Map::new();
        output.insert("collectionId".to_owned(), json!(collection.id));
        output.insert("collectionName".to_owned(), json!(collection.name));
        for (key, value) in record {
            output.insert(key, value);
        }
        sample.push(Value::Object(output));
    }

    Ok(sample)
}

fn empty_ids_error() -> String {
    "the query could return records with empty or invalid ids".to_owned()
}

/// Go's `encoding/json` renders `float64(1)` as `1`; serde_json keeps `1.0`.
/// Whole `number` field values are converted to integers for wire parity.
fn normalize_number_values(record: &mut Map<String, Value>, fields: &[Field]) {
    for field in fields {
        if field.field_type != FieldType::Number {
            continue;
        }
        let Some(Value::Number(number)) = record.get(&field.name) else {
            continue;
        };
        if !number.is_f64() {
            continue;
        }
        let Some(value) = number.as_f64() else {
            continue;
        };
        if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
            record.insert(field.name.clone(), json!(value as i64));
        }
    }
}

fn random_string(len: usize) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT: AtomicU64 = AtomicU64::new(1);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let mut seed = now ^ NEXT.fetch_add(1, Ordering::Relaxed).rotate_left(17);

    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut output = String::with_capacity(len);
    for _ in 0..len {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        let value = seed.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33;
        output.push(ALPHABET[(value % ALPHABET.len() as u64) as usize] as char);
    }
    output
}
