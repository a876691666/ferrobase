//! View query introspection for `POST /api/collections/meta/dry-run-view`.
//!
//! Field derivation is shared with the actual view collection create/update
//! path (`ferrobase_core::view_fields`), so the dry-run preview and the stored
//! schema can never diverge. This module only adds the 10-record sample.
//!
//! NB! The query is interpolated into SQL. Like PocketBase this method is
//! vulnerable to SQL injection and must only be called with trusted input
//! (the dashboard's superuser-only view editor).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ferrobase_core::App;
use ferrobase_core::view_fields::{MISSING_ID_COLUMN, derive_view_fields};
use ferrobase_dbx::{
    HashExp, Join, ListQuery, Query, SelectQuery, SqlExpr, json_each_source, params as dbx_params,
};
use ferrobase_schema::{Collection, Field, FieldType, ValidationError};
use rusqlite::Connection;
use rusqlite::params_from_iter;
use serde_json::{Map, Value, json};

use crate::records::{dbx_bind_values, query_one_map};

/// Result of a successful dry-run.
pub struct DryRunViewResult {
    /// Fields derived from the query (same shape as a view collection's fields).
    pub fields: Vec<Field>,
    /// Up to `sample_size` sample records, shaped like PocketBase records.
    pub sample: Vec<Value>,
}

/// Parses and samples `query`, returning the inferred fields and sample records.
///
/// Field derivation needs a writable connection (it creates and drops a
/// temporary probe view), while the 10-record sample is a plain SELECT. Go runs
/// the sample through `RecordQuery`, i.e. under the `--queryTimeout` budget, so
/// Ferrobase executes it through the bounded read path instead of the writer.
pub(crate) async fn dry_run(
    app: &App,
    query: &str,
    sample_size: usize,
) -> Result<DryRunViewResult, String> {
    let collections = app.collections();
    let query_owned = query.to_owned();
    let derived = app
        .db()
        .with_write(move |conn| Ok(derive_view_fields(conn, &collections, &query_owned)))
        .await
        .map_err(|error| error.to_string())??;
    if derived.missing_id {
        return Err(MISSING_ID_COLUMN.to_owned());
    }

    let mut temp_collection = Collection::new_view(format!("temp_view_{}", random_string(5)));
    temp_collection.assign_generated_id();
    temp_collection.fields = derived.fields.clone();

    // Go's `DryRunView` validates every generated view field with
    // `Field.ValidateSettings`. A duplicate output column is aliased by SQLite
    // as `id:1`, whose name fails the `^\w+$` rule, and the whole dry-run is
    // rejected before the sample query runs. All validation details are joined
    // like ozzo's `validation.Errors.Error()` (`; ` between sorted keys).
    for (index, field) in derived.fields.iter().enumerate() {
        if let Err(errors) = field.validate_settings(&temp_collection) {
            return Err(invalid_field_error(field, index, &errors));
        }
    }

    let statement = sample_subquery_statement(&derived.normalized_query, sample_size)
        .map_err(|error| error.to_string())?;
    let sample = app
        .db()
        .with_conn_retry(move |conn| Ok(sample_records(conn, &temp_collection, &statement)))
        .await
        .map_err(|error| error.to_string())?;

    Ok(DryRunViewResult {
        fields: derived.fields,
        sample: sample?,
    })
}

/// `SELECT * FROM (<view>) LIMIT ?1`.
///
/// dbx owns the outer wrapper and binds the sample size; the normalized view
/// query is trusted superuser input (same rule as Go's `RecordQuery.From`).
fn sample_subquery_statement(
    normalized_query: &str,
    sample_size: usize,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    Query::sample_subquery(normalized_query, sample_size).to_sql()
}

fn sample_records(
    conn: &Connection,
    collection: &Collection,
    statement: &SqlExpr,
) -> Result<Vec<Value>, String> {
    let values = dbx_bind_values(statement);
    let mut statement_handle = conn
        .prepare(&statement.sql)
        .map_err(|error| error.to_string())?;
    let mut rows = statement_handle
        .query(params_from_iter(values.iter()))
        .map_err(|error| error.to_string())?;

    let mut sample = Vec::new();
    let mut seen_ids = HashSet::new();

    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let record =
            crate::records::row_to_record(collection, row).map_err(|error| error.to_string())?;
        let mut record = record.to_api_map();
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

/// Formats Go's `invalid field "<name>" (<index>): <validation error>`.
fn invalid_field_error(field: &Field, index: usize, errors: &[ValidationError]) -> String {
    let mut details = Vec::with_capacity(errors.len());
    for error in errors {
        let path = if error.path.is_empty() {
            field.name.clone()
        } else {
            error.path.clone()
        };
        let message = lowercase_first(&error.message);
        details.push(format!("{path}: {message}"));
    }
    format!(
        "invalid field {:?} ({}): {}",
        field.name,
        index,
        details.join("; ")
    )
}

fn lowercase_first(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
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
    let statement = find_view_file_statement(source, filename).ok()?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;

    let collection = Arc::new(source.collection.clone());
    let record = app
        .db()
        .with_conn_retry(move |conn| query_one_map(conn, &sql, &values, &collection))
        .await
        .ok()??;

    record.get("id").and_then(Value::as_str).map(str::to_owned)
}

/// Renders the base-record probe for a view file projection.
///
/// Single-value fields use `SELECT * FROM "table" WHERE "field" = ?1 LIMIT ?2`;
/// multi-value fields use PocketBase's `INNER JOIN json_each(...) AS "_je_file"`
/// with the filename bound to the join condition. The table and column are
/// trusted schema identifiers; the filename and the `LIMIT` are always bound.
fn find_view_file_statement(
    source: &ViewFileField,
    filename: &str,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    let multiple = source
        .field
        .as_file()
        .is_ok_and(|options| options.max_select > 1);

    if multiple {
        ListQuery::new(source.collection.name.clone())
            .join(
                Join::inner(
                    json_each_source(&source.field.name).sql,
                    "_je_file",
                    "_je_file.value = ?",
                )
                .with_params([json!(filename)]),
            )
            .limit(1)
            .to_sql()
    } else {
        SelectQuery::new(&["*"])
            .from_table(source.collection.name.clone())
            .where_(HashExp::new(dbx_params([(
                source.field.name.clone(),
                json!(filename),
            )])))
            .limit(1)
            .to_sql()
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn source(collection: &str, field: &str, max_select: i64) -> ViewFileField {
        ViewFileField {
            collection: Collection::new_base(collection),
            field: Field::file(field, 0).with_option("maxSelect", json!(max_select)),
        }
    }

    #[test]
    fn sample_statement_wraps_the_view_and_binds_the_limit() {
        let statement = sample_subquery_statement("SELECT id FROM posts", 10).expect("sample");
        assert_eq!(
            statement.sql,
            "SELECT * FROM (SELECT id FROM posts) LIMIT ?1"
        );
        assert_eq!(statement.params, vec![json!(10)]);
    }

    #[test]
    fn single_file_field_probe_quotes_identifiers_and_binds_values() {
        let statement =
            find_view_file_statement(&source("posts", "doc", 1), "a'b.txt").expect("probe");
        assert_eq!(
            statement.sql,
            r#"SELECT * FROM "posts" WHERE "doc" = ?1 LIMIT ?2"#
        );
        assert_eq!(statement.params, vec![json!("a'b.txt"), json!(1)]);
    }

    #[test]
    fn multi_file_field_probe_renders_inner_json_each_join() {
        let statement =
            find_view_file_statement(&source("posts", "doc", 2), "a'b.txt").expect("probe");
        assert_eq!(
            statement.sql,
            r#"SELECT "posts".* FROM "posts" INNER JOIN json_each(CASE WHEN iif(json_valid("doc"), json_type("doc") = 'array', FALSE) THEN "doc" ELSE json_array("doc") END) AS "_je_file" ON _je_file.value = ?1 LIMIT ?2"#
        );
        assert_eq!(statement.params, vec![json!("a'b.txt"), json!(1)]);
    }

    #[test]
    fn file_field_probe_never_interpolates_the_filename() {
        let filename = "x' OR 1=1 --";
        let single =
            find_view_file_statement(&source("posts", "doc", 1), filename).expect("single");
        let multi = find_view_file_statement(&source("posts", "doc", 5), filename).expect("multi");
        assert!(!single.sql.contains(filename));
        assert!(!multi.sql.contains(filename));
    }
}
