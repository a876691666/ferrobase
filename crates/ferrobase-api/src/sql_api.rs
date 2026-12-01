//! `/api/sql` — run raw SQLite statements as a superuser.
//!
//! Mirrors `apis/sql.go` in PocketBase v0.42.3:
//!
//! - `POST /api/sql` with `{"query": "..."}` and a superuser token.
//! - The response is
//!   `{execTime, affectedRows, columns:[{name,type,nullable}], rows:[[...]]}`.
//! - `execTime` is milliseconds, `columns`/`rows` are always present (`[]` for
//!   a write statement).
//! - Every column value is scanned into a `*string` by upstream (Go's
//!   `rows.Scan(&*string)`), so integers, reals and blobs are serialized as
//!   **strings** and SQL`NULL` as JSON `null`.
//! - A statement list is handled like Go's `dbx`/`modernc` driver: write
//!   statements run in one transaction and report `sqlite3_changes()` after the
//!   last statement; read statements execute every statement but answer only
//!   the last statement's result set.
//! - Error messages go through Go's `Sentenize`, so they end with a period
//!   (`... syntax error (1).`).
//!
//! Upstream only *loosely* classifies the submitted SQL (a `SELECT` prefix is
//! read, a known write prefix is a transaction, anything else is read) and
//! deliberately lets a superuser run arbitrary SQLite, including multiple
//! statements and writes hidden in a `SELECT`-prefixed script. Ferrobase keeps
//! that contract instead of adding restrictions that would break drop-in
//! behavior.

use std::ffi::CStr;
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ffi};
use serde::Serialize;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};

use crate::auth::require_superuser;
use crate::error::ApiError;

/// Upper bound on the accepted `query` length in bytes (`validation.Length(0, 5000)`).
const MAX_QUERY_BYTES: usize = 5000;
/// Rows returned per read query (`runSQLMaxRows`).
const MAX_ROWS: usize = 1000;
/// Request body limit, matching the router's `DefaultBodyLimit`.
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Prefixes that mark a query as a mutation (`knownWriteQueryPrefixes`).
const WRITE_PREFIXES: [&str; 8] = [
    "INSERT", "CREATE", "UPDATE", "DELETE", "DROP", "DETACH", "ALTER", "REPLACE",
];

/// One entry of the response `columns` array.
#[derive(Debug, Serialize)]
struct SqlColumn {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    /// `modernc.org/sqlite` always reports `(true, true)` for nullable.
    nullable: bool,
}

/// PocketBase's `runSQLResult` wire shape.
#[derive(Debug, Serialize)]
struct SqlResult {
    #[serde(rename = "execTime")]
    exec_time: i64,
    #[serde(rename = "affectedRows")]
    affected_rows: i64,
    columns: Vec<SqlColumn>,
    rows: Vec<Vec<Value>>,
}

/// Execution outcome before `execTime` is attached.
#[derive(Debug, Default)]
struct SqlOutcome {
    affected_rows: i64,
    columns: Vec<SqlColumn>,
    rows: Vec<Vec<Value>>,
}

/// Dispatches `/api/sql`.
///
/// Only `POST` is registered upstream; other methods fall through to the
/// router's 404 envelope. CORS preflight is answered by the global middleware,
/// but handle `OPTIONS` defensively like the other route modules.
pub(crate) async fn dispatch(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::POST => run(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        // PocketBase's GET catch-all serves `/{path...}` as a file lookup, so
        // an unhandled GET 404s with `ErrFileNotFound`; other methods get the
        // router's generic resource-404 envelope.
        Method::GET | Method::HEAD => ApiError::file_not_found().into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

async fn run(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    let query = match bind_query(request).await {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };

    if let Err(error) = validate_query(&query) {
        return error.into_response();
    }

    // `executeQuery` trims before classifying and executing.
    let query = query.trim();
    let started = Instant::now();

    let outcome = match execute(&app, query).await {
        Ok(outcome) => outcome,
        Err(raw) => {
            return ApiError::bad_request(failed_to_execute(&raw)).into_response();
        }
    };

    Json(SqlResult {
        exec_time: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        affected_rows: outcome.affected_rows,
        columns: outcome.columns,
        rows: outcome.rows,
    })
    .into_response()
}

/// Returns the "loading" 400 used when the body cannot be bound.
fn loading_error() -> ApiError {
    ApiError::bad_request("An error occurred while loading the submitted data.")
}

/// Builds the execution 400 exactly like `e.BadRequestError(...)`.
///
/// `router.NewApiError` runs the message through `inflector.Sentenize`, which
/// adds a trailing period, so the wire message ends with one (`... (1).`).
fn failed_to_execute(raw: &str) -> String {
    sentenize(format!("Failed to execute query. Raw error:\n{raw}"))
}

/// Appends a period unless the message already ends with `.`, `?` or `!`.
fn sentenize(mut message: String) -> String {
    if !message.ends_with(['.', '?', '!']) {
        message.push('.');
    }
    message
}

/// Mirrors Go's `e.BindBody` for the two-field `runSQLForm`.
///
/// Upstream reads the body before validation, so an empty body (or
/// `Content-Length: 0`) leaves `query` at its zero value and produces the
/// `validation_required` envelope rather than a binding error.
async fn bind_query(request: Request) -> Result<String, ApiError> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let query_string = request.uri().query().unwrap_or_default().to_owned();

    let body = to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|_| loading_error())?;
    if body.is_empty() {
        return Ok(String::new());
    }

    // Go uses a case-sensitive prefix check on the raw header value.
    if content_type.starts_with("application/json") {
        // Only the first JSON value is decoded; trailing bytes are ignored,
        // like `json.UnmarshalDecode` on the request body.
        let mut deserializer = serde_json::Deserializer::from_slice(&body);
        let value = StrictJson::deserialize(&mut deserializer)
            .map_err(|_| loading_error())?
            .0;
        return match value {
            // `json.Unmarshal("null", &form)` is a no-op.
            Value::Null => Ok(String::new()),
            Value::Object(map) => {
                // Case-insensitive name matching means `{"query":..,"Query":..}`
                // targets the same struct field twice, which the decoder
                // rejects as a duplicate.
                if map
                    .keys()
                    .filter(|key| key.eq_ignore_ascii_case("query"))
                    .count()
                    > 1
                {
                    return Err(loading_error());
                }
                match body_field(&map, "query") {
                    None | Some(Value::Null) => Ok(String::new()),
                    Some(Value::String(query)) => Ok(query.clone()),
                    Some(_) => Err(loading_error()),
                }
            }
            _ => Err(loading_error()),
        };
    }

    if content_type.starts_with("application/x-www-form-urlencoded") {
        // Go's `ParseForm` merges body and URL query values, body first.
        let mut values = url::form_urlencoded::parse(&body)
            .into_owned()
            .collect::<Vec<_>>();
        values.extend(url::form_urlencoded::parse(query_string.as_bytes()).into_owned());
        return Ok(values
            .into_iter()
            .find(|(key, _)| key == "query")
            .map(|(_, value)| value)
            .unwrap_or_default());
    }

    // `ErrUnsupportedContentType` for every other non-empty body.
    Err(ApiError::bad_request("Unsupported Content-Type."))
}

/// JSON value that rejects duplicate object member names at any depth.
///
/// PocketBase decodes the body with `encoding/json/v2` (via `jsontext`), which
/// errors on duplicate names; `{"query":"a","query":"b"}` is a 400 instead of
/// a last-wins overwrite. `StrictJson` reproduces that while still only reading
/// the first top-level value.
struct StrictJson(Value);

impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(StrictJsonVisitor)
    }
}

struct StrictJsonVisitor;

impl<'de> Visitor<'de> for StrictJsonVisitor {
    type Value = StrictJson;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(StrictJson(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(StrictJson(Value::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(StrictJson(Value::from(value)))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(StrictJson(Value::from(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(StrictJson(Value::String(value.to_owned())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(StrictJson(Value::String(value)))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(StrictJson(Value::Null))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(StrictJson(Value::Null))
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        while let Some(item) = sequence.next_element::<StrictJson>()? {
            items.push(item.0);
        }
        Ok(StrictJson(Value::Array(items)))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut object = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom("duplicate object member name"));
            }
            let value = map.next_value::<StrictJson>()?;
            object.insert(key, value.0);
        }
        Ok(StrictJson(Value::Object(object)))
    }
}

/// Case-insensitive JSON field lookup (`json.MatchCaseInsensitiveNames`).
fn body_field<'a>(map: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    if let Some(value) = map.get(name) {
        return Some(value);
    }
    map.iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// Reproduces `runSQLForm.validate()`'s ozzo-validation envelope.
fn validate_query(query: &str) -> Result<(), ApiError> {
    if query.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while validating the submitted data.",
            json!({
                "query": {
                    "code": "validation_required",
                    "message": "Cannot be blank.",
                },
            }),
        ));
    }

    if query.len() > MAX_QUERY_BYTES {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while validating the submitted data.",
            json!({
                "query": {
                    "code": "validation_length_too_long",
                    "message": "The length must be no more than 5000.",
                    "params": {"max": 5000, "min": 0},
                },
            }),
        ));
    }

    Ok(())
}

/// Splits the script and dispatches to the write or read execution path.
///
/// Errors are the raw driver text that upstream interpolates into
/// `Failed to execute query. Raw error:\n...`.
async fn execute(app: &App, query: &str) -> Result<SqlOutcome, String> {
    // `executeQuery`'s empty check runs after the trim in `run`.
    if query.is_empty() {
        return Err("empty query".to_owned());
    }

    let statements = split_statements(query).map_err(|error| sqlite_error_message(&error))?;
    if statements.is_empty() {
        // A script consisting only of comments or stray semicolons compiles to
        // no statement. Go's driver returns no rows without an error, which the
        // endpoint serializes as an empty result.
        return Ok(SqlOutcome::default());
    }

    if is_write_query(query) {
        match app
            .db()
            .transaction(|tx| run_write(tx, &statements).map_err(Into::into))
            .await
        {
            Ok(affected_rows) => Ok(SqlOutcome {
                affected_rows,
                ..SqlOutcome::default()
            }),
            Err(error) => Err(db_error_message(&error)),
        }
    } else {
        // Go's `/api/sql` uses its own 3-minute context
        // (`runSQLMaxTimeout`), never `--queryTimeout`.
        match app
            .db()
            .with_conn_unbounded(|conn| run_read(conn, &statements))
            .await
        {
            Ok(outcome) => Ok(outcome),
            Err(error) => Err(db_error_message(&error)),
        }
    }
}

/// Executes every statement, answering the last statement's result set.
///
/// Go's driver replaces its rows handle after each row-producing statement and
/// answers whatever the *last* statement produced (empty columns/rows when the
/// last statement is a DDL/DML statement). Intermediate row statements are
/// stepped once and finalized; ferrobase does the same.
fn run_read(conn: &Connection, statements: &[&str]) -> rusqlite::Result<SqlOutcome> {
    let outcome = read_statements(conn, statements);
    // Upstream leaves a user-supplied `BEGIN` open on the pooled connection.
    // Ferrobase rolls it back so a read-pool connection cannot leak a write
    // transaction to later requests.
    if !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    outcome
}

fn read_statements(conn: &Connection, statements: &[&str]) -> rusqlite::Result<SqlOutcome> {
    let last = statements.len().saturating_sub(1);
    let mut outcome = SqlOutcome::default();

    for (index, statement) in statements.iter().enumerate() {
        let mut stmt = conn.prepare(statement)?;
        if index != last {
            let mut rows = stmt.query([])?;
            let _ = rows.next()?;
            continue;
        }

        let columns: Vec<SqlColumn> = stmt
            .columns()
            .map(|column| SqlColumn {
                name: column.name().to_owned(),
                ty: column
                    .decl_type()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default(),
                nullable: true,
            })
            .collect();

        let mut rows = stmt.query([])?;
        while outcome.rows.len() < MAX_ROWS {
            let Some(row) = rows.next()? else { break };
            let mut values = Vec::with_capacity(columns.len());
            for column in 0..columns.len() {
                values.push(sql_value_to_json(row.get_ref(column)?));
            }
            outcome.rows.push(values);
        }
        outcome.columns = columns;
    }

    Ok(outcome)
}

/// Executes every statement inside the caller's transaction.
///
/// `affectedRows` is `sqlite3_changes()` after the last statement, exactly like
/// upstream (which builds a driver `Result` per statement and reports the last
/// one). SQLite does not reset the counter for DDL, so a `CREATE TABLE` reports
/// the connection's previous DML count — this is upstream's observable
/// behavior, including the "stale" value on a connection that has already
/// written rows.
fn run_write(conn: &Connection, statements: &[&str]) -> rusqlite::Result<i64> {
    for statement in statements {
        let mut stmt = conn.prepare(statement)?;
        let mut rows = stmt.query([])?;
        while rows.next()?.is_some() {}
    }
    Ok(i64::try_from(conn.changes()).unwrap_or(i64::MAX))
}

/// Serializes a SQLite value the way Go's `**string` scan + `encoding/json`
/// does: everything except `NULL` becomes a JSON string.
fn sql_value_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(number) => Value::String(number.to_string()),
        ValueRef::Real(number) => Value::String(go_format_float(number)),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            // Go's `encoding/json` replaces invalid UTF-8 bytes with U+FFFD,
            // exactly like `from_utf8_lossy`.
            Value::String(String::from_utf8_lossy(bytes).into_owned())
        }
    }
}

/// Formats a float like Go's `strconv.FormatFloat(value, 'g', -1, 64)`.
///
/// `database/sql` uses that format when scanning a REAL into `*string`, so the
/// JSON value for e.g. `1e6` must be `"1e+06"` and `0.0001` must be `"0.0001"`.
fn go_format_float(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Inf".to_owned()
        } else {
            "+Inf".to_owned()
        };
    }

    let negative = value.is_sign_negative();
    // Rust's LowerExp prints the shortest round-tripping digits, the same
    // digits Go's Ryu-based shortest formatting picks.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("LowerExp always contains an exponent");
    let exponent: i32 = exponent.parse().expect("LowerExp exponent is an integer");
    let mut digits: String = mantissa.chars().filter(|ch| *ch != '.').collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }

    let mut out = String::new();
    if negative {
        out.push('-');
    }

    // Go uses exponent form when the decimal exponent is outside [-4, 6).
    if !(-4..6).contains(&exponent) {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exponent < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exponent.abs()));
    } else if exponent >= 0 {
        let point = exponent as usize + 1;
        if digits.len() <= point {
            out.push_str(&digits);
            out.extend(std::iter::repeat_n('0', point - digits.len()));
        } else {
            out.push_str(&digits[..point]);
            out.push('.');
            out.push_str(&digits[point..]);
        }
    } else {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-exponent - 1) as usize));
        out.push_str(&digits);
    }

    out
}

/// Mirrors Go's loose query-type check: a `SELECT` prefix is always a read;
/// otherwise a known write prefix makes it a transaction.
fn is_write_query(query: &str) -> bool {
    if starts_with_keyword(query, "SELECT") {
        return false;
    }
    WRITE_PREFIXES
        .iter()
        .any(|prefix| starts_with_keyword(query, prefix))
}

/// Case-insensitive prefix test (`strings.HasPrefix(strings.ToUpper(q), p)`).
fn starts_with_keyword(query: &str, prefix: &str) -> bool {
    query
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|bytes| bytes.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Splits a script into statements using SQLite's own tokenizer.
///
/// `sqlite3_complete()` understands string literals, quoted identifiers,
/// comments and `CREATE TRIGGER ... BEGIN ... END;` bodies, so a semicolon
/// inside any of those does not split the statement. Comment- and
/// whitespace-only fragments are dropped, like the driver's
/// prepare-and-skip-empty loop.
fn split_statements(sql: &str) -> rusqlite::Result<Vec<&str>> {
    let mut buffer = sql.as_bytes().to_vec();
    buffer.push(0);
    let length = buffer.len();

    let mut statements = Vec::new();
    let mut start = 0usize;
    for index in 0..length - 1 {
        if buffer[index] != b';' {
            continue;
        }

        // `sqlite3_complete` needs a NUL-terminated prefix; terminate the copy
        // just after this semicolon for the duration of the call.
        let next = buffer[index + 1];
        buffer[index + 1] = 0;
        let complete = unsafe { ffi::sqlite3_complete(buffer.as_ptr().cast()) } == 1;
        buffer[index + 1] = next;

        if complete && has_sql_content(&sql[start..=index]) {
            statements.push(&sql[start..=index]);
            start = index + 1;
        }
    }

    if start < sql.len() && has_sql_content(&sql[start..]) {
        statements.push(&sql[start..]);
    }

    Ok(statements)
}

/// Returns `true` when the fragment contains a token other than whitespace,
/// comments or stray semicolons.
fn has_sql_content(fragment: &str) -> bool {
    let bytes = fragment.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            byte if byte.is_ascii_whitespace() || byte == b';' => index += 1,
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
            }
            _ => return true,
        }
    }
    false
}

/// Maps a `ferrobase-db` error to Go's raw error text.
fn db_error_message(error: &ferrobase_db::Error) -> String {
    match error {
        ferrobase_db::Error::Sqlite(error) => sqlite_error_message(error),
        other => other.to_string(),
    }
}

/// Renders a rusqlite error the way `modernc.org/sqlite` does:
/// `errstr(rc): errmsg (rc)`, e.g. `SQL logic error: near "x": syntax error (1)`.
fn sqlite_error_message(error: &rusqlite::Error) -> String {
    // No arguments are bound (upstream runs `NewQuery(query)` without params),
    // so unbound placeholders surface as modernc's missing-argument error.
    if let rusqlite::Error::InvalidParameterCount(provided, needed) = error
        && *needed > 0
    {
        return format!("missing argument with index {}", provided + 1);
    }

    let (code, message) = match error {
        rusqlite::Error::SqliteFailure(code, message) => (code.extended_code, message.as_deref()),
        rusqlite::Error::SqlInputError { error, msg, .. } => {
            (error.extended_code, Some(msg.as_str()))
        }
        other => return other.to_string(),
    };

    let primary = code & 0xff;
    let name = sqlite_errstr(primary);
    let bus = if primary == ffi::SQLITE_BUSY {
        " (SQLITE_BUSY)"
    } else {
        ""
    };

    match message {
        Some(message) if message != name => {
            format!("{name}: {message} ({primary}){bus}")
        }
        _ => format!("{name} ({primary}){bus}"),
    }
}

fn sqlite_errstr(code: i32) -> String {
    // SAFETY: `sqlite3_errstr` only maps a result code to a static string.
    unsafe {
        let text = ffi::sqlite3_errstr(code);
        if text.is_null() {
            return format!("SQLite error {code}");
        }
        CStr::from_ptr(text).to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, StatusCode, header};
    use ferrobase_auth::jwt;
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tower::ServiceExt;

    static NEXT_DB_ID: AtomicU64 = AtomicU64::new(0);

    /// Bootstraps an app with one superuser and returns its router + token.
    async fn test_router() -> (axum::Router, Arc<App>, String) {
        let id = NEXT_DB_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-sql-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");

        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_test', '', 'tokenkey_test', 'su@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [],
                )?;
                // `CREATE TABLE` reports the connection's `sqlite3_changes()`,
                // which the bootstrap/fixture writes left non-zero. A no-op DML
                // resets it so the upstream "fresh connection" assertions hold.
                conn.execute("DELETE FROM `_params` WHERE 0", [])?;
                Ok(())
            })
            .await
            .expect("insert superuser");

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_test", collection.id.clone());
        let token = jwt::sign_for(
            claims,
            &format!("tokenkey_test{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign token");

        let app = Arc::new(app);
        (crate::router(Arc::clone(&app)), app, token)
    }

    async fn post_json(
        router: axum::Router,
        token: Option<&str>,
        body: impl Into<Body>,
    ) -> (StatusCode, Value) {
        let mut request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/sql")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, token);
        }
        let response = router
            .oneshot(request.body(body.into()).unwrap())
            .await
            .unwrap();

        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn post_query(router: axum::Router, token: &str, query: &str) -> (StatusCode, Value) {
        post_json(router, Some(token), json!({ "query": query }).to_string()).await
    }

    #[tokio::test]
    async fn guest_is_unauthorized() {
        let (router, _app, _token) = test_router().await;
        let (status, _) = post_json(router, None, r#"{"query":"select 1"}"#).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn guest_envelope_matches_pocketbase() {
        let (router, _app, _token) = test_router().await;

        // Assert the exact bytes like the other envelope tests.
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/sql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"select 1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            r#"{"data":{},"message":"The request requires valid record authorization token.","status":401}"#
        );
    }

    #[tokio::test]
    async fn invalid_json_body_is_loading_error() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_json(router, Some(&token), "{not json").await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "An error occurred while loading the submitted data.",
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn non_string_query_is_loading_error() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_json(router, Some(&token), r#"{"query":123}"#).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "An error occurred while loading the submitted data."
        );
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn duplicate_json_keys_are_loading_errors() {
        let (router, _app, token) = test_router().await;

        for body in [
            r#"{"query":"select 1","query":"select 2"}"#,
            r#"{"query":"select 1","Query":"select 2"}"#,
            r#"{"query":"select 1","nested":{"a":1,"a":2}}"#,
        ] {
            let (status, response) = post_json(router.clone(), Some(&token), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(
                response["message"], "An error occurred while loading the submitted data.",
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn trailing_json_content_is_ignored() {
        let (router, _app, token) = test_router().await;
        let (status, body) =
            post_json(router, Some(&token), r#"{"query":"select 1"} trailing"#).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["rows"], json!([["1"]]));
    }

    #[tokio::test]
    async fn empty_query_is_validation_error() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(router, &token, "").await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "An error occurred while validating the submitted data.",
                "data": {
                    "query": {
                        "code": "validation_required",
                        "message": "Cannot be blank.",
                    },
                },
            })
        );
    }

    #[tokio::test]
    async fn over_long_query_is_validation_error() {
        let (router, _app, token) = test_router().await;
        let query = "a".repeat(MAX_QUERY_BYTES + 1);
        let (status, body) = post_query(router, &token, &query).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"],
            json!({
                "query": {
                    "code": "validation_length_too_long",
                    "message": "The length must be no more than 5000.",
                    "params": {"max": 5000, "min": 0},
                },
            })
        );
    }

    #[tokio::test]
    async fn whitespace_only_query_reports_empty_query() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(router, &token, "   ").await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "Failed to execute query. Raw error:\nempty query."
        );
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn comment_or_semicolon_only_scripts_return_an_empty_result() {
        let (router, _app, token) = test_router().await;

        for query in [";", "-- just a comment", "/* block */"] {
            let (status, body) = post_query(router.clone(), &token, query).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(body["affectedRows"], 0, "{query}");
            assert_eq!(body["columns"], json!([]), "{query}");
            assert_eq!(body["rows"], json!([]), "{query}");
        }
    }

    #[tokio::test]
    async fn select_returns_go_shape() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(router, &token, "select 1").await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["affectedRows"], 0);
        assert_eq!(
            body["columns"],
            json!([{"name": "1", "type": "", "nullable": true}])
        );
        assert_eq!(body["rows"], json!([["1"]]));
        assert!(body["execTime"].as_i64().unwrap() >= 0);
    }

    #[tokio::test]
    async fn invalid_query_reports_raw_error() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(router, &token, "invalid").await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = body["message"].as_str().unwrap();
        assert!(message.starts_with("Failed to execute query. Raw error:\n"));
        assert!(message.contains("SQL logic error"), "{message}");
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn unbound_placeholders_report_missing_argument() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(router, &token, "select ? as value").await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "Failed to execute query. Raw error:\nmissing argument with index 1."
        );
    }

    #[tokio::test]
    async fn single_write_query_reports_zero_affected_rows() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(
            router.clone(),
            &token,
            "create table test_sql_table(id integer primary key)",
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["affectedRows"], 0);
        assert_eq!(body["columns"], json!([]));
        assert_eq!(body["rows"], json!([]));

        let (_, check) = post_query(
            router,
            &token,
            "select count(*) as total from sqlite_master where type = 'table' and name = 'test_sql_table'",
        )
        .await;
        assert_eq!(check["rows"], json!([["1"]]));
    }

    #[tokio::test]
    async fn ddl_reports_the_connection_change_counter() {
        let (router, _app, token) = test_router().await;
        let (status, _) = post_query(
            router.clone(),
            &token,
            "create table counter_t(id integer primary key);\
             insert into counter_t(id) values(1)",
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // SQLite does not reset `sqlite3_changes()` for DDL and upstream
        // reports the value verbatim, so a following CREATE TABLE answers 1.
        let (status, body) =
            post_query(router, &token, "create table counter_t2(id integer)").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["affectedRows"], 1);
    }

    #[tokio::test]
    async fn multiple_write_queries_report_last_dml_affected_rows() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(
            router.clone(),
            &token,
            "create table test_sql_table(id integer primary key);\
             insert into test_sql_table(id) values(1)",
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["affectedRows"], 1);
        assert_eq!(body["columns"], json!([]));
        assert_eq!(body["rows"], json!([]));

        let (_, check) = post_query(router, &token, "select count(*) from test_sql_table").await;
        assert_eq!(check["rows"], json!([["1"]]));
    }

    #[tokio::test]
    async fn failed_multi_statement_write_rolls_back() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(
            router.clone(),
            &token,
            "create table test_sql_table(id integer primary key);\
             insert into test_sql_table(id) values(1);\
             invalid",
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("SQL logic error")
        );

        let (_, check) = post_query(
            router,
            &token,
            "select count(*) from sqlite_master where name = 'test_sql_table'",
        )
        .await;
        assert_eq!(check["rows"], json!([["0"]]));
    }

    #[tokio::test]
    async fn multiple_read_queries_answer_the_last_result() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(router, &token, "select 1;select 2").await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["affectedRows"], 0);
        assert_eq!(
            body["columns"],
            json!([{"name": "2", "type": "", "nullable": true}])
        );
        assert_eq!(body["rows"], json!([["2"]]));
    }

    #[tokio::test]
    async fn trailing_comment_after_semicolon_is_ignored() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(router, &token, "select 1; -- trailing").await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["columns"],
            json!([{"name": "1", "type": "", "nullable": true}])
        );
        assert_eq!(body["rows"], json!([["1"]]));
    }

    #[tokio::test]
    async fn values_are_stringified_and_typed_like_go() {
        let (router, _app, token) = test_router().await;
        let (status, _) = post_query(
            router.clone(),
            &token,
            "create table typed(id integer, name text, price real, data blob, note text)",
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = post_query(
            router.clone(),
            &token,
            "insert into typed values(1, 'a', 1.5, x'00ff', null)",
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = post_query(router, &token, "select * from typed").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["columns"],
            json!([
                {"name": "id", "type": "INTEGER", "nullable": true},
                {"name": "name", "type": "TEXT", "nullable": true},
                {"name": "price", "type": "REAL", "nullable": true},
                {"name": "data", "type": "BLOB", "nullable": true},
                {"name": "note", "type": "TEXT", "nullable": true},
            ])
        );

        let row = body["rows"][0].as_array().unwrap();
        assert_eq!(row[0], json!("1"));
        assert_eq!(row[1], json!("a"));
        assert_eq!(row[2], json!("1.5"));
        assert_eq!(row[3].as_str().unwrap(), "\u{0}\u{fffd}");
        assert_eq!(row[4], Value::Null);
    }

    #[tokio::test]
    async fn real_values_use_go_float_formatting() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(
            router,
            &token,
            "select 1e6 as big, 0.0001 as small, 1234.5 as plain, -2.5e-7 as tiny",
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["rows"],
            json!([["1e+06", "0.0001", "1234.5", "-2.5e-07"]])
        );
    }

    #[tokio::test]
    async fn unsupported_methods_fall_through_to_pocketbase_404s() {
        let (router, _app, token) = test_router().await;

        let get = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/sql")
                    .header(header::AUTHORIZATION, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get.status(), StatusCode::NOT_FOUND);
        let bytes = get.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            r#"{"data":{},"message":"File not found.","status":404}"#
        );

        let put = router
            .oneshot(
                HttpRequest::builder()
                    .method(Method::PUT)
                    .uri("/api/sql")
                    .header(header::AUTHORIZATION, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::NOT_FOUND);
        let bytes = put.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            r#"{"data":{},"message":"The requested resource wasn't found.","status":404}"#
        );
    }

    #[tokio::test]
    async fn unsupported_content_type_is_rejected() {
        let (router, _app, token) = test_router().await;
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/sql")
                    .header(header::AUTHORIZATION, &token)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from("select 1"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["message"], "Unsupported Content-Type.");
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn read_queries_are_capped_at_1000_rows() {
        let (router, _app, token) = test_router().await;
        let (status, body) = post_query(
            router,
            &token,
            "with recursive seq(value) as (select 1 union all select value + 1 from seq) \
             select value from seq",
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["rows"].as_array().unwrap().len(), MAX_ROWS);
        assert_eq!(body["rows"][0], json!(["1"]));
        assert_eq!(body["rows"][MAX_ROWS - 1], json!(["1000"]));
    }

    #[test]
    fn statement_splitter_ignores_quoted_semicolons() {
        let statements = split_statements("select ';'; select \"a;b\"; -- tail").unwrap();
        assert_eq!(statements.len(), 2);
        assert_eq!(statements[0], "select ';';");
        assert_eq!(statements[1], " select \"a;b\";");
    }

    #[test]
    fn statement_splitter_keeps_trigger_bodies_together() {
        let sql = "create trigger trg after insert on t begin update t set x = 1; end; \
                   select 1";
        let statements = split_statements(sql).unwrap();
        assert_eq!(statements.len(), 2);
        assert!(statements[0].starts_with("create trigger"));
        assert_eq!(statements[1], " select 1");
    }

    #[test]
    fn go_float_format_matches_strconv() {
        assert_eq!(go_format_float(1.0), "1");
        assert_eq!(go_format_float(-0.0), "-0");
        assert_eq!(go_format_float(1e5), "100000");
        assert_eq!(go_format_float(1e6), "1e+06");
        assert_eq!(go_format_float(1e21), "1e+21");
        assert_eq!(go_format_float(0.0001), "0.0001");
        assert_eq!(go_format_float(1e-5), "1e-05");
        assert_eq!(go_format_float(1234.5), "1234.5");
        assert_eq!(go_format_float(f64::MAX), "1.7976931348623157e+308");
        assert_eq!(go_format_float(5e-324), "5e-324");
        assert_eq!(go_format_float(f64::NAN), "NaN");
        assert_eq!(go_format_float(f64::INFINITY), "+Inf");
        assert_eq!(go_format_float(f64::NEG_INFINITY), "-Inf");
    }

    /// W2: `/api/sql` writes, standalone DELETEs and a core collection save all
    /// take the same fair writer gate, so concurrent writers serialize on one
    /// writer instead of leaking `SQLITE_BUSY`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_sql_write_delete_and_collection_save_share_one_writer() {
        let (router, app, token) = test_router().await;

        let mut collection = ferrobase_schema::Collection::new_base("gate_records");
        collection.add_field(ferrobase_schema::Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("save gate_records collection");

        let seed = (1..=10)
            .map(|n| format!("('g{n}', 'g{n}')"))
            .collect::<Vec<_>>()
            .join(", ");
        let (status, _) = post_query(
            router.clone(),
            &token,
            &format!("INSERT INTO gate_records (id, title) VALUES {seed}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Start the three writers together and let them contend for the gate.
        let barrier = Arc::new(tokio::sync::Barrier::new(3));

        let sql_task = {
            let router = router.clone();
            let token = token.clone();
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                let mut failures = Vec::new();
                for n in 1..=10 {
                    let (status, body) = post_query(
                        router.clone(),
                        &token,
                        &format!("INSERT INTO gate_records (id, title) VALUES ('r{n}', 'r{n}')"),
                    )
                    .await;
                    if status != StatusCode::OK {
                        failures.push(format!("sql {n}: {status} {body}"));
                    }
                }
                failures
            })
        };

        let delete_task = {
            let router = router.clone();
            let token = token.clone();
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                let mut failures = Vec::new();
                for n in 1..=10 {
                    let request = HttpRequest::builder()
                        .method(Method::DELETE)
                        .uri(format!("/api/collections/gate_records/records/g{n}"))
                        .header(header::AUTHORIZATION, token.clone())
                        .body(Body::empty())
                        .expect("delete request");
                    let response = router.clone().oneshot(request).await.expect("delete");
                    if response.status() != StatusCode::NO_CONTENT {
                        let status = response.status();
                        let bytes = response.into_body().collect().await.unwrap().to_bytes();
                        failures.push(format!(
                            "delete {n}: {status} {}",
                            String::from_utf8_lossy(&bytes)
                        ));
                    }
                }
                failures
            })
        };

        let save_task = {
            let app = Arc::clone(&app);
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                let mut failures = Vec::new();
                for n in 1..=5 {
                    let current = app.collection("gate_records").expect("collection");
                    let old = current.as_ref().clone();
                    let mut new = old.clone();
                    if let Err(error) = app.save_collection(&mut new, Some(&old)).await {
                        failures.push(format!("save {n}: {error}"));
                    }
                }
                failures
            })
        };

        let mut failures = Vec::new();
        failures.extend(sql_task.await.expect("join sql writer"));
        failures.extend(delete_task.await.expect("join delete writer"));
        failures.extend(save_task.await.expect("join collection save"));
        assert!(
            failures.is_empty(),
            "concurrent writers must serialize on one writer without SQLITE_BUSY: {failures:#?}"
        );

        // 10 deletes removed exactly the 10 seeded rows; the SQL inserts stay.
        let rows: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM gate_records", [], |row| row.get(0))
            })
            .await
            .expect("count gate_records");
        assert_eq!(rows, 10);
    }
}
