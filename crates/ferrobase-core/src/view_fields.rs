//! App-aware derivation of view collection fields from a `viewQuery`.
//!
//! Mirrors PocketBase's `core.CreateViewFields` (`core/view.go`): the query is
//! parsed for selected columns and referenced collections, a temporary SQL view
//! is created to learn the actual result columns, and every field is cloned from
//! its source collection when possible (otherwise PocketBase's JSON fallback is
//! used).
//!
//! This is the shared implementation used by the collections API (create /
//! update / import), the dependent-view resync, and
//! `POST /api/collections/meta/dry-run-view`.
//!
//! NB! The query is interpolated into SQL. Like PocketBase this method is
//! vulnerable to SQL injection and must only be called with trusted input (the
//! superuser-only view editor).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrobase_schema::{
    Collection, ColumnInfo, Field, SchemaError, quote_identifier, table_columns,
};
use rusqlite::Connection;

/// Message PocketBase returns when the query has no `id` column.
pub const MISSING_ID_COLUMN: &str =
    "missing required id column (you can use `(ROW_NUMBER() OVER()) as id` if you don't have one)";

/// Message PocketBase returns for wildcard projections.
pub const WILDCARD_COLUMNS: &str = "wildcard columns (*) are not supported - manually type the collection field names you want the view query to have";

/// Fields and normalized query derived from a view select query.
pub struct DerivedViewFields {
    /// Fields derived from the query (same shape as a view collection's fields).
    pub fields: Vec<Field>,
    /// The query with the `id` column cast to text when it is not already text
    /// (Go's `normalizeViewQueryId`). Stored `viewQuery` values stay untouched.
    pub normalized_query: String,
    /// True when the query result has no `id` column. Go's `CreateViewFields`
    /// still returns the partially derived fields together with the error, and
    /// its validator then reports the missing primary key on those fields.
    pub missing_id: bool,
}

/// Parses and derives the view fields for `select_query`.
pub fn derive_view_fields(
    conn: &Connection,
    collections: &[Collection],
    select_query: &str,
) -> Result<DerivedViewFields, String> {
    let query = normalize_select_query(select_query)?;
    let parsed = parse_identifiers(&query)?;
    // Go's `parseQueryToFields` rejects wildcard projections before it touches
    // the database (the error must win over a missing table).
    if parsed.columns.iter().any(|column| column.alias == "*") {
        return Err(WILDCARD_COLUMNS.to_owned());
    }

    let probe_name = format!("_fb_view_fields_{}", random_string(8));
    conn.execute_batch(&format!(
        "CREATE VIEW {} AS SELECT * FROM ({})",
        quote_identifier(&probe_name),
        query
    ))
    .map_err(format_sqlite_error)?;

    let columns = match table_columns(conn, &probe_name) {
        Ok(columns) => columns,
        Err(error) => {
            // SQLite reports missing columns/tables only when the view is used,
            // so always clean the probe up before returning the error.
            let _ = conn.execute_batch(&format!(
                "DROP VIEW IF EXISTS {}",
                quote_identifier(&probe_name)
            ));
            return Err(match error {
                SchemaError::Sqlite(error) => format_sqlite_error(error),
                other => other.to_string(),
            });
        }
    };
    conn.execute_batch(&format!(
        "DROP VIEW IF EXISTS {}",
        quote_identifier(&probe_name)
    ))
    .map_err(format_sqlite_error)?;

    let fields = build_view_fields(&parsed, &columns, collections)?;
    let missing_id = !columns.iter().any(|column| column.name == "id");
    let normalized_query = normalize_id_cast(&query, &parsed, &columns);

    Ok(DerivedViewFields {
        fields,
        normalized_query,
        missing_id,
    })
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
            field
                .options
                .insert("onlyInt".to_owned(), serde_json::json!(true));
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
            field
                .options
                .insert("onlyInt".to_owned(), serde_json::json!(true));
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
    field
        .options
        .insert("maxSize".to_owned(), serde_json::json!(1));
    field
}

fn default_view_id_field() -> Field {
    let mut field = Field::text("id");
    field.system = true;
    field.required = Some(true);
    field
        .options
        .insert("primaryKey".to_owned(), serde_json::json!(true));
    field
        .options
        .insert("pattern".to_owned(), serde_json::json!("^[a-z0-9]+$"));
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
pub fn normalize_select_query(query: &str) -> Result<String, String> {
    let trimmed = query.trim().trim_matches(';').trim();
    check_balanced(trimmed)?;
    if statement_count(trimmed) > 1 {
        return Err("multiple statements are not supported".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// Ports the tokenizer's unbalanced parenthesis/quote detection (Go returns
/// the buffered token starting after the last top-level separator).
fn check_balanced(query: &str) -> Result<(), String> {
    let chars: Vec<char> = query.chars().collect();
    let mut start = 0usize;
    let mut parens = 0i32;
    let mut quote: Option<char> = None;
    let mut previous = '\0';
    for (index, &ch) in chars.iter().enumerate() {
        let escaped = previous == '\\';
        if !escaped {
            if ch == '(' && quote.is_none() {
                parens += 1;
            } else if ch == ')' && parens > 0 && quote.is_none() {
                parens -= 1;
            } else if ch == '\'' || ch == '"' || ch == '`' {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
        }
        let separator =
            matches!(ch, ',' | ' ' | '\n' | '\t') && parens == 0 && quote.is_none() && !escaped;
        previous = ch;
        if separator {
            start = index + 1;
        }
    }
    if parens > 0 || quote.is_some() {
        let buffered: String = chars[start..].iter().collect();
        return Err(format!(
            "unbalanced parenthesis or quoted expression: {}",
            serde_json::to_string(&buffered).unwrap_or_else(|_| format!("{buffered:?}"))
        ));
    }
    Ok(())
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

/// Reproduces Go's tokenizer balance error.
///
/// `tools/tokenizer` reads one token at a time (separators `,`, space, `\n`,
/// `\t`, quoting and parenthesis aware) and reports the unterminated token as
/// `unbalanced parenthesis or quoted expression: %q`.
fn unbalanced_expression(query: &str) -> Option<String> {
    let mut token_start = 0usize;
    let mut parens = 0i32;
    let mut quote: Option<char> = None;
    let mut previous: Option<char> = None;

    for (index, ch) in query.char_indices() {
        let escaped = previous == Some('\\');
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

        let separator =
            matches!(ch, ',' | ' ' | '\n' | '\t') && parens == 0 && quote.is_none() && !escaped;
        if separator {
            token_start = index + ch.len_utf8();
            previous = None;
            continue;
        }

        previous = Some(ch);
    }

    if parens > 0 || quote.is_some() {
        let token = &query[token_start..];
        return Some(format!(
            "unbalanced parenthesis or quoted expression: {token:?}"
        ));
    }
    None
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
    if let Some(error) = unbalanced_expression(&query) {
        return Err(error);
    }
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
    fn unbalanced_parenthesis_matches_go_tokenizer_message() {
        assert_eq!(
            normalize_select_query("SELECT ( FROM"),
            Err("unbalanced parenthesis or quoted expression: \"( FROM\"".to_owned())
        );
        assert_eq!(
            normalize_select_query("select id, ('a' from users"),
            Err("unbalanced parenthesis or quoted expression: \"('a' from users\"".to_owned())
        );
        assert_eq!(
            normalize_select_query("select 'unterminated"),
            Err("unbalanced parenthesis or quoted expression: \"'unterminated\"".to_owned())
        );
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
    fn unbalanced_expressions_report_go_tokenizer_errors() {
        assert_eq!(
            parse_identifiers("SELECT ( FROM").unwrap_err(),
            "unbalanced parenthesis or quoted expression: \"( FROM\""
        );
        assert_eq!(
            parse_identifiers("SELECT 'abc").unwrap_err(),
            "unbalanced parenthesis or quoted expression: \"'abc\""
        );
    }

    #[test]
    fn statements_inside_quotes_are_not_split() {
        assert_eq!(statement_count("select ';' as id"), 1);
        assert_eq!(statement_count("select 1; select 2"), 2);
    }
}
