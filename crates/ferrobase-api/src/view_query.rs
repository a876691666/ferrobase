//! View query introspection for `POST /api/collections/meta/dry-run-view`.
//!
//! Mirrors PocketBase's `core.DryRunView` / `core.CreateViewFields`
//! (`core/view.go`): the query is parsed for selected columns and referenced
//! collections, a temporary SQL view is created to learn the actual result
//! columns, fields are derived (cloned from the reference collection when
//! possible, otherwise PocketBase's JSON fallback), and finally a 10-record
//! sample is executed.
//!
//! It also owns the view-collection *file* projection used by
//! `GET /api/files/{collection}/{record}/{filename}`: [`resolve_view_file_field`]
//! / [`find_view_file_record`] reproduce Go's `FindRecordByViewFile`, which
//! maps a view record + filename back to the base record that stores the bytes.
//!
//! NB! The query is interpolated into SQL. Like PocketBase this method is
//! vulnerable to SQL injection and must only be called with trusted input
//! (the dashboard's superuser-only view editor).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrobase_core::App;
use ferrobase_schema::{Collection, ColumnInfo, Field, FieldType, quote_identifier, table_columns};
use rusqlite::Connection;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value, json};

use crate::records::query_one;

/// Message PocketBase returns when the query has no `id` column.
pub(crate) const MISSING_ID_COLUMN: &str =
    "missing required id column (you can use `(ROW_NUMBER() OVER()) as id` if you don't have one)";

/// Message PocketBase returns for wildcard projections.
pub(crate) const WILDCARD_COLUMNS: &str = "wildcard columns (*) are not supported - manually type the collection field names you want the view query to have";

/// Result of a successful dry-run.
pub(crate) struct DryRunViewResult {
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
    let query = normalize_select_query(query)?;
    let parsed = parse_identifiers(&query)?;

    let collections = app.collections();
    app.db()
        .with_write(move |conn| Ok(run(conn, &query, &parsed, &collections, sample_size)))
        .await
        .map_err(|error| error.to_string())?
}

fn run(
    conn: &mut Connection,
    query: &str,
    parsed: &ParsedQuery,
    collections: &[Collection],
    sample_size: usize,
) -> Result<DryRunViewResult, String> {
    // Everything happens in a transaction so the temporary view is always
    // removed, even when the query itself fails.
    let tx = conn.transaction().map_err(format_sqlite_error)?;

    let probe_name = format!("_fb_dry_run_{}", random_string(8));
    tx.execute_batch(&format!(
        "CREATE VIEW {} AS SELECT * FROM ({})",
        quote_identifier(&probe_name),
        query
    ))
    .map_err(format_sqlite_error)?;
    let columns = table_columns(&tx, &probe_name).map_err(format_schema_error)?;
    tx.execute_batch(&format!(
        "DROP VIEW IF EXISTS {}",
        quote_identifier(&probe_name)
    ))
    .map_err(format_sqlite_error)?;

    let fields = build_view_fields(parsed, &columns, collections)?;

    if !columns.iter().any(|column| column.name == "id") {
        return Err(MISSING_ID_COLUMN.to_owned());
    }

    let mut temp_collection = Collection::new_view(format!("temp_view_{}", random_string(5)));
    temp_collection.assign_generated_id();
    temp_collection.fields = fields.clone();

    let normalized = normalize_id_cast(query, parsed, &columns);
    let sql = format!("SELECT * FROM ({normalized}) LIMIT {sample_size}");
    let sample = sample_records(&tx, &temp_collection, &sql)?;

    tx.commit().map_err(format_sqlite_error)?;

    Ok(DryRunViewResult { fields, sample })
}

fn sample_records(
    conn: &Connection,
    collection: &Collection,
    sql: &str,
) -> Result<Vec<Value>, String> {
    let mut statement = conn.prepare(sql).map_err(format_sqlite_error)?;
    let mut rows = statement.query([]).map_err(format_sqlite_error)?;

    let mut sample = Vec::new();
    let mut seen_ids = HashSet::new();

    while let Some(row) = rows.next().map_err(format_sqlite_error)? {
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

/// Formats SQLite failures the way the Go driver does
/// (`SQL logic error: no such table: main.nope (1).`).
fn format_sqlite_error(error: rusqlite::Error) -> String {
    let sql_message = match &error {
        rusqlite::Error::SqliteFailure(inner, Some(message)) => {
            Some((inner.extended_code, message.as_str()))
        }
        rusqlite::Error::SqlInputError {
            error: inner, msg, ..
        } => Some((inner.extended_code, msg.as_str())),
        _ => None,
    };
    if let Some((extended_code, message)) = sql_message
        && extended_code & 0xff == 1
    {
        return format!("SQL logic error: {message} (1)");
    }
    error.to_string()
}

fn format_schema_error(error: ferrobase_schema::SchemaError) -> String {
    match error {
        ferrobase_schema::SchemaError::Sqlite(error) => format_sqlite_error(error),
        other => other.to_string(),
    }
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

// ---------------------------------------------------------------------------
// Field construction
// ---------------------------------------------------------------------------

fn build_view_fields(
    parsed: &ParsedQuery,
    columns: &[ColumnInfo],
    collections: &[Collection],
) -> Result<Vec<Field>, String> {
    let by_alias = resolve_collections(parsed, collections);
    let main_table = parsed.tables.first().map(|table| table.alias.as_str());

    let mut suggested: BTreeMap<String, Field> = BTreeMap::new();

    for column in &parsed.columns {
        if column.alias == "*" {
            return Err(WILDCARD_COLUMNS.to_owned());
        }

        if column.alias == "id" {
            suggested.insert(column.alias.clone(), default_view_id_field());
            continue;
        }

        let lower = column.original.to_ascii_lowercase();

        if lower.starts_with("count(") {
            let mut field = Field::number(&column.alias);
            field.options.insert("onlyInt".to_owned(), json!(true));
            suggested.insert(column.alias.clone(), field);
            continue;
        }
        if lower.starts_with("total(") {
            suggested.insert(column.alias.clone(), Field::number(&column.alias));
            continue;
        }

        if let Some(field) = cast_field(&lower, &column.alias) {
            suggested.insert(column.alias.clone(), field);
            continue;
        }

        let parts: Vec<&str> = column.original.split('.').collect();
        let (field_name, collection) = if parts.len() == 2 {
            (parts[1], by_alias.get(parts[0]).copied())
        } else {
            (
                parts[0],
                main_table.and_then(|alias| by_alias.get(alias)).copied(),
            )
        };

        let Some(collection) = collection else {
            suggested.insert(column.alias.clone(), default_view_field(&column.alias));
            continue;
        };

        let Some(field) = collection
            .fields
            .iter()
            .find(|field| field.name.eq_ignore_ascii_case(field_name))
        else {
            suggested.insert(column.alias.clone(), default_view_field(&column.alias));
            continue;
        };

        // An id reference is represented as a single relation to the source
        // collection.
        if field_name.eq_ignore_ascii_case("id") {
            suggested.insert(
                column.alias.clone(),
                Field::relation(&column.alias, collection.id.clone(), 1),
            );
            continue;
        }

        let mut clone = field.clone();
        clone.id = clone_field_id();
        clone.name = column.alias.clone();
        suggested.insert(column.alias.clone(), clone);
    }

    // Output order follows the actual query columns, as SQLite reports them.
    let mut builder = Collection::new_view("");
    for column in columns {
        let field = suggested
            .get(&column.name)
            .cloned()
            .unwrap_or_else(|| default_view_field(&column.name));
        builder.add_field(field);
    }

    Ok(builder.fields)
}

/// Maps PocketBase's `cast(... as <type>)` heuristics; `None` when the cast
/// target is not special-cased (the caller then falls back to column
/// resolution, mirroring Go's switch fall-through).
fn cast_field(lower_original: &str, name: &str) -> Option<Field> {
    let target = cast_target(lower_original)?;
    match target {
        "real" | "decimal" | "numeric" => Some(Field::number(name)),
        "int" | "integer" => {
            let mut field = Field::number(name);
            field.options.insert("onlyInt".to_owned(), json!(true));
            Some(field)
        }
        "text" => Some(Field::text(name)),
        "boolean" | "bool" => Some(Field::bool(name)),
        _ => None,
    }
}

fn cast_target(lower_original: &str) -> Option<&str> {
    let rest = lower_original.strip_prefix("cast")?.trim_start();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    if inner.len() < 4 {
        return None;
    }
    // Go requires whitespace before the `as` keyword.
    let (_, type_part) = inner.rsplit_once(" as ")?;
    let target = type_part.trim();
    if target.is_empty()
        || !target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    Some(target)
}

fn default_view_field(name: &str) -> Field {
    if name == "id" {
        return default_view_id_field();
    }

    let mut field = Field::json(name);
    field.options.insert("maxSize".to_owned(), json!(1));
    field
}

fn default_view_id_field() -> Field {
    let mut field = Field::text("id");
    field.system = true;
    field.required = Some(true);
    field.options.insert("primaryKey".to_owned(), json!(true));
    field
        .options
        .insert("pattern".to_owned(), json!("^[a-z0-9]+$"));
    field
}

fn resolve_collections<'a>(
    parsed: &ParsedQuery,
    collections: &'a [Collection],
) -> HashMap<String, &'a Collection> {
    let mut result = HashMap::new();
    for table in &parsed.tables {
        if table.alias.contains('(') {
            continue; // expressions/sub-selects
        }
        if let Some(collection) = collections
            .iter()
            .find(|collection| collection.name == table.original)
        {
            result.insert(table.alias.clone(), collection);
        }
    }
    result
}

// ---------------------------------------------------------------------------
// View-collection file resolution (Go's `core.App.FindRecordByViewFile`)
// ---------------------------------------------------------------------------

/// The base collection and file field a view field ultimately projects.
///
/// Go's `parseQueryToFields` clones the source field for every view column, so
/// a view over `select doc as attachment from posts` gets a `FileField` named
/// `attachment` that still knows it comes from `posts.doc`. Ferrobase's view
/// field materialization is coarser (see `materialize_view_fields`), so the
/// source is resolved on demand from the view query instead.
#[derive(Debug, Clone)]
pub(crate) struct ViewFileField {
    /// Collection that physically owns the file.
    pub collection: Collection,
    /// File field in `collection` (`field.name` is the *base* field name).
    pub field: Field,
}

/// Resolves a view field name to the base file field it projects, following
/// nested view queries exactly like Go's `findFirstNonViewQueryFileField`
/// (`core/view.go`).
///
/// Returns `None` when the field does not resolve to a collection field (e.g.
/// a computed/aggregated column), when the referenced collection is missing,
/// or when the recursion cap is reached. The caller is responsible for
/// checking that the resolved field is a file field (Go only calls
/// `FindRecordByViewFile` for materialized file fields).
pub(crate) fn resolve_view_file_field(
    view: &Collection,
    collections: &[Collection],
    file_field_name: &str,
) -> Option<ViewFileField> {
    resolve_view_file_field_at(view, collections, file_field_name, 1)
}

fn resolve_view_file_field_at(
    view: &Collection,
    collections: &[Collection],
    file_field_name: &str,
    level: usize,
) -> Option<ViewFileField> {
    // Go's arbitrary (but documented) circular-recursion guard.
    if level > 5 {
        return None;
    }

    let query = normalize_select_query(view.view_query()).ok()?;
    let parsed = parse_identifiers(&query).ok()?;
    let by_alias = resolve_collections(&parsed, collections);
    let main_table = parsed.tables.first().map(|table| table.alias.as_str());

    for column in &parsed.columns {
        if column.alias != file_field_name {
            continue;
        }
        // `parseQueryToFields` special-cases the `id` alias (as well as
        // aggregates and casts) with a `queryField` that has no source field,
        // so those columns can never be a view file source.
        if column.alias == "id" {
            continue;
        }

        let parts: Vec<&str> = column.original.split('.').collect();
        let (field_name, collection) = if parts.len() == 2 {
            (parts[1], by_alias.get(parts[0]).copied())
        } else {
            (
                parts[0],
                main_table.and_then(|alias| by_alias.get(alias)).copied(),
            )
        };
        let Some(collection) = collection else {
            continue;
        };
        // Go looks the field up case-insensitively and treats a miss as a
        // default (non-file) column.
        let Some(field) = collection
            .fields
            .iter()
            .find(|field| field.name.eq_ignore_ascii_case(field_name))
        else {
            continue;
        };

        if collection.is_view() {
            // Nested view: continue with the *source field name* inside the
            // referenced view's own query.
            return resolve_view_file_field_at(collection, collections, &field.name, level + 1);
        }

        return Some(ViewFileField {
            collection: collection.clone(),
            field: field.clone(),
        });
    }

    None
}

/// Finds the base record whose file field contains `filename`, mirroring
/// Go's `FindRecordByViewFile` query (`core/view.go:202-254`).
///
/// Single-value file fields are matched with `column = ?`; multi-value fields
/// join `json_each(column)` like PocketBase's `dbutils.JSONEach` guard. Go
/// always `LIMIT 1`s and never orders, so an ambiguous filename resolves to
/// the first row SQLite returns — the same row here because it is the same
/// table and query shape.
pub(crate) async fn find_view_file_record(
    app: &App,
    source: &ViewFileField,
    filename: &str,
) -> Option<String> {
    let table = quote_identifier(&source.collection.name);
    let column = quote_identifier(&source.field.name);
    let multiple = source
        .field
        .as_file()
        .is_ok_and(|options| options.max_select > 1);

    let sql = if multiple {
        format!(
            "SELECT {table}.* FROM {table} INNER JOIN {} AS _je_file \
             ON _je_file.value = ?1 LIMIT 1",
            json_each_expr(&column)
        )
    } else {
        format!("SELECT * FROM {table} WHERE {column} = ?1 LIMIT 1")
    };

    let collection = Arc::new(source.collection.clone());
    let record = app
        .db()
        .with_conn(move |conn| {
            query_one(
                conn,
                &sql,
                &[SqlValue::Text(filename.to_owned())],
                &collection,
            )
        })
        .await
        .ok()??;

    record.get("id").and_then(Value::as_str).map(str::to_owned)
}

/// Go's `dbutils.JSONEach(column)` guard.
///
/// It coerces a legacy scalar or empty value into an array so the join works
/// for records written before a field became multi-value.
fn json_each_expr(column: &str) -> String {
    format!(
        "json_each(CASE WHEN iif(json_valid({column}), json_type({column}) = 'array', FALSE) \
         THEN {column} ELSE json_array({column}) END)"
    )
}

/// Wraps the query so a non-text `id` column is returned as text, matching
/// `normalizeViewQueryId` in Go.
fn normalize_id_cast(query: &str, parsed: &ParsedQuery, columns: &[ColumnInfo]) -> String {
    let id_is_text = columns.iter().any(|column| {
        column.name.eq_ignore_ascii_case("id") && column.column_type.eq_ignore_ascii_case("TEXT")
    });
    if id_is_text {
        return query.to_owned();
    }

    let select = parsed
        .columns
        .iter()
        .map(|column| {
            if column.alias == "id" {
                format!(
                    "CAST({} AS TEXT) AS {}",
                    quote_identifier(&column.alias),
                    quote_identifier(&column.alias)
                )
            } else {
                quote_identifier(&column.alias)
            }
        })
        .collect::<Vec<_>>();

    if select.is_empty() {
        return query.to_owned();
    }

    format!("SELECT {} FROM ({query})", select.join(", "))
}

// ---------------------------------------------------------------------------
// Query normalization and the rudimentary identifiers parser
// ---------------------------------------------------------------------------

/// Trims the query and rejects multiple statements (`normalizeViewSelectQuery`).
pub(crate) fn normalize_select_query(query: &str) -> Result<String, String> {
    let trimmed = query.trim().trim_matches(';').trim();
    if statement_count(trimmed) > 1 {
        return Err("multiple statements are not supported".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn statement_count(query: &str) -> usize {
    let mut count = 1;
    let mut parens = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in query.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' | '"' | '`' => match quote {
                Some(active) if active == ch => quote = None,
                None => quote = Some(ch),
                _ => {}
            },
            _ if quote.is_some() => {}
            '(' => parens += 1,
            ')' => parens -= 1,
            ';' if parens <= 0 => count += 1,
            _ => {}
        }
    }
    count
}

/// A column or table reference extracted from the query.
#[derive(Debug, Clone)]
struct Identifier {
    /// Referenced expression/column, e.g. `users.email` or `count(*)`.
    original: String,
    /// Resulting column alias, e.g. `mail`.
    alias: String,
}

/// Columns and tables referenced by a SELECT query.
#[derive(Debug, Clone, Default)]
struct ParsedQuery {
    columns: Vec<Identifier>,
    tables: Vec<Identifier>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    None,
    Select,
    From,
    Join,
}

fn parse_identifiers(query: &str) -> Result<ParsedQuery, String> {
    let query = strip_comments(query);
    let tokens = tokenize(&query, &[',', ' ', '\n', '\t'], true);

    let mut select_parts = String::new();
    let mut from_parts = String::new();
    let mut join_parts = String::new();

    let mut part = Part::None;
    let mut skip = false;
    let mut index = 0;

    while index < tokens.len() {
        let token = &tokens[index];
        let trimmed = token.trim().to_ascii_lowercase();

        // Join keywords. Go rewrites them to a single marker before
        // tokenizing; we consume the whole phrase here instead.
        if let Some(consumed) = join_phrase_len(&tokens[index..]) {
            if part == Part::Join {
                join_parts.push(',');
            }
            part = Part::Join;
            skip = false;
            index += consumed;
            continue;
        }

        if is_discard_keyword(&trimmed, &tokens[index..]) {
            skip = true;
            index += discard_keyword_len(&trimmed, &tokens[index..]);
            continue;
        }

        match trimmed.as_str() {
            "select" => {
                part = Part::Select;
                skip = false;
                index += 1;
                continue;
            }
            "from" => {
                part = Part::From;
                skip = false;
                index += 1;
                continue;
            }
            "distinct" => {
                index += 1;
                continue;
            }
            _ => {}
        }

        if part == Part::Join && trimmed == "on" {
            skip = true;
        }

        if !skip {
            let builder = match part {
                Part::Select => Some(&mut select_parts),
                Part::From => Some(&mut from_parts),
                Part::Join => Some(&mut join_parts),
                Part::None => None,
            };
            if let Some(builder) = builder {
                builder.push(' ');
                builder.push_str(token);
            }
        }

        index += 1;
    }

    let columns = extract_identifiers(&select_parts)?;
    let mut tables = extract_identifiers(&from_parts)?;
    tables.extend(extract_identifiers(&join_parts)?);

    Ok(ParsedQuery { columns, tables })
}

fn join_phrase_len(tokens: &[String]) -> Option<usize> {
    if tokens.is_empty() {
        return None;
    }
    let first = tokens[0].trim().to_ascii_lowercase();
    let second = tokens.get(1).map(|token| token.trim().to_ascii_lowercase());
    let third = tokens.get(2).map(|token| token.trim().to_ascii_lowercase());

    match first.as_str() {
        "join" => Some(1),
        "left" | "right" | "full" => match (second.as_deref(), third.as_deref()) {
            (Some("outer"), Some("join")) => Some(3),
            (Some("join"), _) => Some(2),
            _ => None,
        },
        "inner" | "outer" | "cross" => match second.as_deref() {
            Some("join") => Some(2),
            _ => None,
        },
        _ => None,
    }
}

fn discard_keyword_len(token: &str, tokens: &[String]) -> usize {
    if token == "group" && tokens.len() > 1 && tokens[1].trim().eq_ignore_ascii_case("by") {
        return 2;
    }
    1
}

fn is_discard_keyword(token: &str, tokens: &[String]) -> bool {
    matches!(
        token,
        "where" | "having" | "order" | "limit" | "with" | "group"
    ) && (token != "group" || (tokens.len() > 1 && tokens[1].trim().eq_ignore_ascii_case("by")))
}

fn strip_comments(query: &str) -> String {
    let mut output = String::with_capacity(query.len());
    let mut chars = query.chars().peekable();
    let mut quote: Option<char> = None;

    while let Some(ch) = chars.next() {
        match quote {
            Some(active) => {
                output.push(ch);
                if ch == active {
                    quote = None;
                }
            }
            None => {
                if ch == '\'' || ch == '"' || ch == '`' {
                    quote = Some(ch);
                    output.push(ch);
                } else if ch == '-' && chars.peek() == Some(&'-') {
                    for next in chars.by_ref() {
                        if next == '\n' {
                            output.push(' ');
                            break;
                        }
                    }
                } else if ch == '/' && chars.peek() == Some(&'*') {
                    chars.next();
                    let mut previous = '\0';
                    for next in chars.by_ref() {
                        if previous == '*' && next == '/' {
                            break;
                        }
                        previous = next;
                    }
                    output.push(' ');
                } else {
                    output.push(ch);
                }
            }
        }
    }

    output
}

/// Splits `input` on the given separators, respecting quotes and parentheses.
/// When `keep_separator` is set, the separator is appended to the token
/// (PocketBase's tokenizer behavior).
fn tokenize(input: &str, separators: &[char], keep_separator: bool) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    let mut parens = 0i32;
    let mut quote: Option<char> = None;
    let mut previous = '\0';

    while index < chars.len() {
        let ch = chars[index];
        let escaped = previous == '\\';

        let is_separator = separators.contains(&ch) && parens == 0 && quote.is_none() && !escaped;

        if is_separator {
            let mut token: String = chars[start..index].iter().collect();
            if keep_separator {
                token.push(ch);
            }
            if !token.trim().is_empty() {
                tokens.push(token);
            }
            index += 1;
            start = index;
            previous = '\0';
            continue;
        }

        if !escaped {
            if ch == '(' && quote.is_none() {
                parens += 1;
            } else if ch == ')' && quote.is_none() && parens > 0 {
                parens -= 1;
            } else if ch == '\'' || ch == '"' || ch == '`' {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
        }

        previous = ch;
        index += 1;
    }

    let token: String = chars[start..].iter().collect();
    if !token.trim().is_empty() {
        tokens.push(token);
    }

    tokens
}

fn extract_identifiers(raw: &str) -> Result<Vec<Identifier>, String> {
    let mut result = Vec::new();
    for raw_identifier in tokenize(raw, &[','], false) {
        let parts = tokenize(&raw_identifier, &[' ', '\n', '\t'], false);
        result.push(identifier_from_parts(&parts)?);
    }
    Ok(result)
}

fn identifier_from_parts(parts: &[String]) -> Result<Identifier, String> {
    let mut identifier = Identifier {
        original: String::new(),
        alias: String::new(),
    };

    match parts.len() {
        3 => {
            if !parts[1].eq_ignore_ascii_case("as") {
                return Err(format!(
                    "invalid identifier part - expected \"as\", got {}",
                    parts[1]
                ));
            }
            identifier.original = parts[0].clone();
            identifier.alias = parts[2].clone();
        }
        2 => {
            identifier.original = parts[0].clone();
            identifier.alias = parts[1].clone();
        }
        1 => {
            let sub_parts: Vec<&str> = parts[0].split('.').collect();
            identifier.original = parts[0].clone();
            identifier.alias = sub_parts
                .last()
                .map(|part| (*part).to_owned())
                .unwrap_or_default();
        }
        _ => {
            return Err(format!("invalid identifier parts [{}]", parts.join(" ")));
        }
    }

    identifier.original = trim_raw_identifier(&identifier.original, "");
    identifier.alias = trim_raw_identifier(&identifier.alias, "'");

    Ok(identifier)
}

fn trim_raw_identifier(raw: &str, extra: &str) -> String {
    let mut trim_chars = String::from("`\"[];");
    trim_chars.push_str(extra);

    raw.split('.')
        .map(|part| part.trim_matches(|ch| trim_chars.contains(ch)))
        .collect::<Vec<_>>()
        .join(".")
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn clone_field_id() -> String {
    format!("_clone_{}", random_string(4))
}

fn random_string(len: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_columns_and_tables() {
        let parsed = parse_identifiers("select id, users.email as mail from users").unwrap();
        assert_eq!(parsed.columns.len(), 2);
        assert_eq!(parsed.columns[0].original, "id");
        assert_eq!(parsed.columns[0].alias, "id");
        assert_eq!(parsed.columns[1].original, "users.email");
        assert_eq!(parsed.columns[1].alias, "mail");
        assert_eq!(parsed.tables.len(), 1);
        assert_eq!(parsed.tables[0].original, "users");
        assert_eq!(parsed.tables[0].alias, "users");
    }

    #[test]
    fn parses_table_alias_and_join() {
        let parsed = parse_identifiers(
            "select id, u.email as mail from users u join posts p on p.id = u.id",
        )
        .unwrap();
        assert_eq!(parsed.tables.len(), 2);
        assert_eq!(parsed.tables[1].original, "posts");
        assert_eq!(parsed.tables[1].alias, "p");
    }

    #[test]
    fn wildcard_and_multi_statement_are_rejected() {
        assert_eq!(
            normalize_select_query("select 1 as id;").unwrap(),
            "select 1 as id"
        );
        assert!(normalize_select_query("select 1 as id; delete from users").is_err());

        let parsed = parse_identifiers("select users.* from users").unwrap();
        assert_eq!(parsed.columns[0].alias, "*");
    }

    #[test]
    fn cast_targets_match_pocketbase() {
        assert_eq!(cast_target("cast(1 as text)"), Some("text"));
        assert_eq!(cast_target("cast(1 as integer)"), Some("integer"));
        assert_eq!(cast_target("cast(1 as blob)"), Some("blob"));
        assert_eq!(cast_target("cast(1 as text"), None);
        assert_eq!(cast_target("1"), None);
    }

    #[test]
    fn statements_inside_quotes_are_not_split() {
        assert_eq!(statement_count("select ';' as id"), 1);
        assert_eq!(statement_count("select 1; select 2"), 2);
    }
}
