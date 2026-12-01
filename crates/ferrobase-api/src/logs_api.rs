//! `/api/logs` (superuser) backed by PocketBase's auxiliary database.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_filter::{FilterError, NullFallback, ResolvedField, Resolver};
use ferrobase_jobs::logs::{LogOrder, LogQuery, LogStore};
use serde_json::{Value, json};

use crate::error::ApiError;

/// Dispatches `/api/logs` and `/api/logs/stats`.
pub(crate) async fn root(State(app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    let path = request.uri().path().to_owned();
    if path.ends_with("/stats") {
        // Go registers only GET for `/api/logs/stats`; an unsupported method is
        // answered by the router's generic resource 404 (before auth), so a
        // DELETE can never truncate the logs.
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            return ApiError::not_found().into_response();
        }
        if let Err(error) = crate::auth::require_superuser(&request) {
            return error.into_response();
        }
        return stats(State(app), request).await;
    }
    match *request.method() {
        Method::GET | Method::HEAD => {
            if let Err(error) = crate::auth::require_superuser(&request) {
                return error.into_response();
            }
            list(State(app), request).await
        }
        Method::DELETE => {
            if let Err(error) = crate::auth::require_superuser(&request) {
                return error.into_response();
            }
            truncate(State(app), request).await
        }
        _ => ApiError::not_found().into_response(),
    }
}

/// `/api/logs/{id}`
pub(crate) async fn item(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET {
        return ApiError::not_found().into_response();
    }

    match with_store(&app, |store| store.find(&id)).await {
        Ok(Some(entry)) => Json(entry).into_response(),
        // Go's `FindLogById` returns `sql.ErrNoRows`, which the request log
        // records as the raw 404 detail.
        Ok(None) => ApiError::not_found_row().into_response(),
        Err(error) => error.into_response(),
    }
}

/// PocketBase's `search.DefaultPerPage`.
const DEFAULT_PER_PAGE: i64 = 30;
/// PocketBase's `search.MaxPerPage`.
const MAX_PER_PAGE: i64 = 1000;
/// PocketBase's `search.DefaultSortExprLimit`.
const MAX_SORT_FIELDS: usize = 8;
/// PocketBase's `search.MaxFilterLength`.
const MAX_FILTER_LENGTH: usize = 3500;

/// The parsed `search.Provider` query parameters.
struct ListParams {
    page: i64,
    per_page: i64,
    skip_total: bool,
    order: LogOrder,
}

/// Mirrors `search.Provider.Parse` + the page/perPage normalization in
/// `search.Provider.Exec`.
///
/// Every failure carries the raw Go error text, which is what PocketBase stores
/// in the request log's `details` attribute.
fn parse_list_params(query: &str) -> std::result::Result<ListParams, String> {
    let mut page = 1;
    let mut per_page = DEFAULT_PER_PAGE;
    let mut skip_total = false;
    let mut order = LogOrder::natural();

    // Go only parses a parameter when it is present and non-empty; the URL
    // query encoder never produces empty values unless the client sent them.
    if let Some(raw) = param(query, "skipTotal").filter(|value| !value.is_empty()) {
        skip_total = parse_go_bool(&raw)?;
    }
    if let Some(raw) = param(query, "page").filter(|value| !value.is_empty()) {
        page = parse_go_int(&raw)?;
    }
    if let Some(raw) = param(query, "perPage").filter(|value| !value.is_empty()) {
        per_page = parse_go_int(&raw)?;
    }
    if let Some(raw) = param(query, "sort").filter(|value| !value.is_empty()) {
        order = parse_sort(&raw)?;
    }

    // `Exec` normalization.
    if page <= 0 {
        page = 1;
    }
    if per_page <= 0 {
        per_page = DEFAULT_PER_PAGE;
    } else if per_page > MAX_PER_PAGE {
        per_page = MAX_PER_PAGE;
    }

    Ok(ListParams {
        page,
        per_page,
        skip_total,
        order,
    })
}

/// Go's `strconv.Atoi` (base 10), including its error text.
fn parse_go_int(raw: &str) -> std::result::Result<i64, String> {
    raw.parse::<i64>().map_err(|error| {
        use std::num::IntErrorKind;
        let reason = match error.kind() {
            IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => "value out of range",
            _ => "invalid syntax",
        };
        format!("strconv.Atoi: parsing {raw:?}: {reason}")
    })
}

/// Go's `strconv.ParseBool`.
fn parse_go_bool(raw: &str) -> std::result::Result<bool, String> {
    match raw {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
        _ => Err(format!(
            "strconv.ParseBool: parsing {raw:?}: invalid syntax"
        )),
    }
}

/// `search.ParseSortFromString` + `SortField.BuildExpr` for the log field
/// resolver (`id`, `created`, `level`, `message`, `data`).
fn parse_sort(raw: &str) -> std::result::Result<LogOrder, String> {
    let fields: Vec<&str> = raw.split(',').collect();
    // Go checks the limit before resolving any field.
    if fields.len() > MAX_SORT_FIELDS {
        return Err("max sort expressions limit reached".to_owned());
    }

    let mut clauses = Vec::with_capacity(fields.len());
    for field in fields {
        let field = field.trim();
        let (name, descending) = match field.strip_prefix('-') {
            Some(name) => (name, true),
            None => (field.strip_prefix('+').unwrap_or(field), false),
        };
        let column = match name {
            "id" => "`id`",
            "created" => "`created`",
            "level" => "`level`",
            "message" => "`message`",
            // `data` is a JSON column; sorting uses its raw text, like Go.
            "data" => "`data`",
            "@rowid" => "`rowid`",
            "@random" => "@random", // direction ignored; LogOrder renders RANDOM()
            _ => return Err(format!("invalid sort field {name:?}")),
        };
        clauses.push((column, descending));
    }
    Ok(LogOrder::from_clauses(clauses))
}

async fn list(State(app): State<Arc<App>>, request: Request) -> Response {
    let params = request.uri().query().unwrap_or_default();

    let parsed = match parse_list_params(params) {
        Ok(parsed) => parsed,
        Err(details) => return api_bad_request(details),
    };

    let mut query = LogQuery {
        limit: Some(u32::try_from(parsed.per_page).unwrap_or(u32::MAX)),
        offset: (parsed.page - 1).saturating_mul(parsed.per_page),
        order: parsed.order,
        ..LogQuery::default()
    };
    if let Some(filter) = param(params, "filter").filter(|value| !value.is_empty()) {
        // `search.Provider.Exec` rejects overlong filters before parsing.
        if filter.len() > MAX_FILTER_LENGTH {
            return api_bad_request("max filter length limit reached".to_owned());
        }
        match compile_log_filter(&filter) {
            Ok(predicate) => query.predicate = predicate,
            // Go's `logsList` wraps the parse error with `BadRequestError("", err)`.
            Err(error) => return api_bad_request(error.go_message()),
        }
    }

    let (total, items) = match with_store(&app, |store| {
        if parsed.skip_total {
            // `skipTotal` leaves the count queries unexecuted: Go reports
            // `-1` for both counters.
            Ok((None, store.list(&query)?))
        } else {
            Ok((Some(store.count(&query)?), store.list(&query)?))
        }
    })
    .await
    {
        Ok(result) => result,
        Err(error) => return error.into_response(),
    };

    let (total_items, total_pages) = match total {
        Some(total) => {
            let total = u64::try_from(total).unwrap_or(0);
            let pages = total.div_ceil(u64::try_from(parsed.per_page).unwrap_or(1));
            (Value::from(total), Value::from(pages))
        }
        None => (Value::from(-1), Value::from(-1)),
    };

    Json(json!({
        "page": parsed.page,
        "perPage": parsed.per_page,
        "totalItems": total_items,
        "totalPages": total_pages,
        "items": items,
    }))
    .into_response()
}

/// PocketBase's `BadRequestError("", rawErr)`: generic 400 envelope with the raw
/// error kept for the request log's `details`.
fn api_bad_request(details: String) -> Response {
    ApiError::bad_request("")
        .with_raw_data(Value::String(details))
        .into_response()
}

async fn stats(State(app): State<Arc<App>>, request: Request) -> Response {
    let params = request.uri().query().unwrap_or_default();
    let mut query = LogQuery::default();
    if let Some(filter) = param(params, "filter").filter(|value| !value.is_empty()) {
        if filter.len() > MAX_FILTER_LENGTH {
            return api_bad_request("max filter length limit reached".to_owned());
        }
        match compile_log_filter(&filter) {
            Ok(predicate) => query.predicate = predicate,
            // Go's `logsStats` uses an explicit `Invalid filter format.` message.
            Err(error) => {
                return ApiError::bad_request("Invalid filter format.")
                    .with_raw_data(Value::String(error.go_message()))
                    .into_response();
            }
        }
    }
    match with_store(&app, |store| store.stats(&query)).await {
        Ok(stats) => Json(stats).into_response(),
        Err(_) => {
            tracing::warn!("log stats failed");
            ApiError::internal("Something went wrong while processing your request.")
                .into_response()
        }
    }
}

async fn truncate(State(app): State<Arc<App>>, _request: Request) -> Response {
    match with_store(&app, |store| store.truncate()).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => {
            tracing::warn!("log truncate failed");
            ApiError::internal("Something went wrong while processing your request.")
                .into_response()
        }
    }
}

/// Compiles a `?filter=` expression with the full PocketBase DSL.
///
/// Go's `search.FilterData(filter)` is rendered against the log field
/// resolver, so `&&`, `||`, parentheses and modifiers all behave like the
/// record filters. The compiled predicate is patched over `_logs` columns and
/// `json_extract(data, ...)` for `data.*` paths.
fn compile_log_filter(
    filter: &str,
) -> std::result::Result<Option<(String, Vec<serde_json::Value>)>, FilterError> {
    if filter.trim().is_empty() {
        return Ok(None);
    }
    let expression = ferrobase_filter::parse(filter)?;
    let mut resolver = LogFilterResolver;
    let compiled = expression.compile(&mut resolver)?;
    Ok(Some((compiled.sql, compiled.params)))
}

/// Resolver for the log filter fields (`id`, `created`, `level`, `message`,
/// `data` and `data.<path>`) accepted by PocketBase's `logFilterFields`.
struct LogFilterResolver;

impl Resolver for LogFilterResolver {
    fn resolve(&mut self, identifier: &str) -> std::result::Result<ResolvedField, FilterError> {
        match identifier {
            "id" | "created" | "level" | "message" => Ok(ResolvedField::column(identifier)),
            "data" => {
                Ok(ResolvedField::expression("`data`").with_null_fallback(NullFallback::Disabled))
            }
            _ if identifier.starts_with("data.") => {
                // Go renders log filters against `search.SimpleFieldResolver`,
                // whose diagnostics say `failed to resolve field "x"` (unlike
                // the record resolver's `unknown field`).
                let path =
                    log_json_path(identifier).ok_or_else(|| FilterError::UnresolvedField {
                        identifier: identifier.to_owned(),
                    })?;
                Ok(
                    ResolvedField::expression(format!("JSON_EXTRACT(`data`, '{path}')"))
                        .with_null_fallback(NullFallback::Disabled),
                )
            }
            _ => Err(FilterError::UnresolvedField {
                identifier: identifier.to_owned(),
            }),
        }
    }
}

/// Builds a SQLite JSON path from `data.a.b` (`$.a.b`, numeric parts become
/// `[n]`), matching Go's `SimpleFieldResolver`.
fn log_json_path(identifier: &str) -> Option<String> {
    let mut path = String::from("$");
    for (index, part) in identifier.split('.').enumerate() {
        if index == 0 {
            if part != "data" {
                return None;
            }
            continue;
        }
        if part.is_empty()
            || !part
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | ':'))
        {
            return None;
        }
        if part.chars().all(|c| c.is_ascii_digit()) {
            path.push('[');
            path.push_str(part);
            path.push(']');
        } else {
            path.push('.');
            path.push_str(part);
        }
    }
    Some(path)
}

async fn with_store<T>(
    app: &App,
    operation: impl FnOnce(&LogStore<'_>) -> ferrobase_jobs::Result<T>,
) -> Result<T, ApiError> {
    let result = app
        .aux_db()
        .with_conn_result(|connection| {
            let store = LogStore::new(connection);
            store.ensure_schema()?;
            operation(&store)
        })
        .await;
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => {
            tracing::warn!(%error, "logs database operation failed");
            Err(ApiError::internal(
                "Something went wrong while processing your request.",
            ))
        }
        Err(error) => {
            tracing::warn!(%error, "logs database unavailable");
            Err(ApiError::internal("Failed to open logs database."))
        }
    }
}

fn param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        // Go's `url.ParseQuery` keeps a bare key with an empty value.
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        if percent_decode(key) == name {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
    let value = value.replace('+', " ");
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2]))
        {
            out.push(high * 16 + low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use ferrobase_jobs::logs::{LogEntry, LogLevel};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn test_router() -> (axum::Router, Arc<App>, String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-logs-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_test', '', 'tokenkey_test', 'su@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .unwrap()
            .auth_token
            .secret
            .clone();
        let claims = ferrobase_auth::jwt::auth_claims("su_test", collection.id.clone());
        let token = ferrobase_auth::jwt::sign_for(
            claims,
            &format!("tokenkey_test{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();
        let app = Arc::new(app);
        (crate::router(Arc::clone(&app)), app, token)
    }

    /// Inserts `count` logs with increasing timestamps (oldest first).
    fn seed_logs(app: &App, count: usize) {
        let path = app.config().data_dir.join("auxiliary.db");
        let connection = rusqlite::Connection::open(path).unwrap();
        let store = LogStore::new(&connection);
        store.ensure_schema().unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let entries: Vec<LogEntry> = (0..count)
            .map(|index| {
                LogEntry::new(LogLevel::Info, format!("message {index}"))
                    .with_created(base + chrono::Duration::seconds(index as i64))
            })
            .collect();
        store.insert_batch(&entries).unwrap();
    }

    async fn get(
        router: &axum::Router,
        token: &str,
        uri: &str,
    ) -> (StatusCode, Value, Option<crate::error::ErrorLogData>) {
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(uri)
                    .header(axum::http::header::AUTHORIZATION, token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let log = response
            .extensions()
            .get::<crate::error::ErrorLogData>()
            .cloned();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value, log)
    }

    fn generic_400() -> Value {
        json!({
            "status": 400,
            "message": "Something went wrong while processing your request.",
            "data": {},
        })
    }

    #[tokio::test]
    async fn list_pagination_envelope_matches_go() {
        let (router, app, token) = test_router().await;
        seed_logs(&app, 3);

        let (status, body, _) = get(&router, &token, "/api/logs?perPage=2").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["page"], 1);
        assert_eq!(body["perPage"], 2);
        assert_eq!(body["totalItems"], 3);
        assert_eq!(body["totalPages"], 2);
        assert_eq!(body["items"].as_array().unwrap().len(), 2);
        assert_eq!(body["items"][0]["message"], "message 0");
    }

    #[tokio::test]
    async fn page_and_per_page_normalization_matches_go() {
        let (router, app, token) = test_router().await;
        seed_logs(&app, 3);

        for (query, page, per_page) in [
            ("perPage=0", 1, 30),
            ("perPage=-5", 1, 30),
            ("perPage=5000", 1, 1000),
            ("page=0&perPage=2", 1, 2),
            ("page=-3&perPage=2", 1, 2),
            ("page=%2B2&perPage=1", 2, 1),
        ] {
            let (status, body, _) = get(&router, &token, &format!("/api/logs?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}: {body}");
            assert_eq!(body["page"], page, "{query}");
            assert_eq!(body["perPage"], per_page, "{query}");
        }
    }

    #[tokio::test]
    async fn skip_total_reports_go_minus_one() {
        let (router, app, token) = test_router().await;
        seed_logs(&app, 3);

        for skip in ["1", "TRUE"] {
            let (status, body, _) = get(
                &router,
                &token,
                &format!("/api/logs?perPage=2&skipTotal={skip}"),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["totalItems"], -1, "skipTotal={skip}");
            assert_eq!(body["totalPages"], -1, "skipTotal={skip}");
            assert_eq!(body["items"].as_array().unwrap().len(), 2);
        }

        for skip in ["0", ""] {
            let (status, body, _) = get(
                &router,
                &token,
                &format!("/api/logs?perPage=2&skipTotal={skip}"),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["totalItems"], 3, "skipTotal={skip}");
            assert_eq!(body["totalPages"], 2, "skipTotal={skip}");
        }
    }

    #[tokio::test]
    async fn non_numeric_pagination_is_a_generic_400_with_the_raw_detail() {
        let (router, app, token) = test_router().await;
        seed_logs(&app, 1);

        for (query, detail) in [
            ("page=abc", "strconv.Atoi: parsing \"abc\": invalid syntax"),
            (
                "perPage=abc",
                "strconv.Atoi: parsing \"abc\": invalid syntax",
            ),
            (
                "skipTotal=abc",
                "strconv.ParseBool: parsing \"abc\": invalid syntax",
            ),
        ] {
            let (status, body, log) = get(&router, &token, &format!("/api/logs?{query}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(body, generic_400(), "{query}");
            assert_eq!(
                log.expect("400 responses are logged").details,
                json!(detail),
                "{query}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_sort_is_a_generic_400_with_the_go_message() {
        let (router, app, token) = test_router().await;
        seed_logs(&app, 1);

        for (query, detail) in [
            ("sort=nope", "invalid sort field \"nope\""),
            ("sort=,", "invalid sort field \"\""),
            ("sort=created,nope", "invalid sort field \"nope\""),
        ] {
            let (status, body, log) = get(&router, &token, &format!("/api/logs?{query}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(body, generic_400(), "{query}");
            assert_eq!(
                log.expect("400 responses are logged").details,
                json!(detail),
                "{query}"
            );
        }

        let too_many = ["level"; 9].join(",");
        let (status, body, log) = get(&router, &token, &format!("/api/logs?sort={too_many}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, generic_400());
        assert_eq!(
            log.unwrap().details,
            json!("max sort expressions limit reached")
        );
    }

    #[tokio::test]
    async fn sort_supports_every_go_log_field() {
        let (router, app, token) = test_router().await;
        seed_logs(&app, 3);

        for query in [
            "sort=created",
            "sort=-created",
            "sort=level",
            "sort=-level",
            "sort=id",
            "sort=-message",
            "sort=-created,level",
            "sort=+level",
            "sort=%20level%20",
            "sort=data",
            "sort=-%40rowid",
            "sort=%40random",
            "sort=-created,%40rowid",
        ] {
            let (status, body, _) = get(&router, &token, &format!("/api/logs?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}: {body}");
            assert_eq!(body["totalItems"], 3, "{query}");
        }

        let (status, body, _) = get(&router, &token, "/api/logs?sort=-created,level").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["items"][0]["message"], "message 2");

        // The admin UI requests `sort=-@rowid`.
        let (status, body, _) = get(&router, &token, "/api/logs?sort=-%40rowid").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"][0]["message"], "message 2");
    }

    #[tokio::test]
    async fn overlong_filters_are_rejected_like_go() {
        let (router, _app, token) = test_router().await;
        let filter = "a".repeat(3600);

        let (status, body, log) = get(&router, &token, &format!("/api/logs?filter={filter}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, generic_400());
        assert_eq!(
            log.unwrap().details,
            json!("max filter length limit reached")
        );
    }

    #[tokio::test]
    async fn stats_invalid_filter_keeps_the_go_envelope() {
        let (router, _app, token) = test_router().await;

        let (status, body, log) = get(&router, &token, "/api/logs/stats?filter=level%3E%3D").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "Invalid filter format.",
                "data": {},
            })
        );
        assert!(log.unwrap().details.is_string());
    }

    #[test]
    fn log_json_path_matches_go_simple_field_resolver() {
        assert_eq!(log_json_path("data.auth").as_deref(), Some("$.auth"));
        assert_eq!(
            log_json_path("data.request.headers.x_compat").as_deref(),
            Some("$.request.headers.x_compat")
        );
        assert_eq!(
            log_json_path("data.items.0.id").as_deref(),
            Some("$.items[0].id")
        );
        assert_eq!(log_json_path("data."), None);
        assert_eq!(log_json_path("other.auth"), None);
    }

    #[test]
    fn compiled_filter_reuses_the_record_dsl() {
        let (sql, params) = compile_log_filter("(level>=8)||(message~\"boom\")")
            .unwrap()
            .unwrap();
        assert!(sql.contains(" OR "), "unexpected SQL: {sql}");
        assert_eq!(params.len(), 2);
        assert_eq!(params[0], serde_json::json!(8));
        assert_eq!(params[1], serde_json::json!("%boom%"));

        let (sql, params) = compile_log_filter("data.auth='_superusers'")
            .unwrap()
            .unwrap();
        assert!(
            sql.contains("JSON_EXTRACT(`data`, '$.auth')"),
            "unexpected SQL: {sql}"
        );
        assert_eq!(params, vec![serde_json::json!("_superusers")]);
    }

    #[test]
    fn invalid_filters_are_errors() {
        assert!(compile_log_filter("level>=").is_err());
        assert!(compile_log_filter("data.auth=1").is_ok());
        assert!(compile_log_filter("nope.field=1").is_err());
        assert_eq!(compile_log_filter("   ").unwrap(), None);
    }

    /// Raw `details` strings captured from the Go oracle for a log filter
    /// failure. Go renders log filters against `search.SimpleFieldResolver`
    /// (`failed to resolve field`) and logs the raw `fexpr`/resolver error.
    #[tokio::test]
    async fn filter_failures_log_go_raw_details() {
        let (router, _app, token) = test_router().await;

        for (filter, expected) in [
            (
                "nope%3D1",
                "invalid left operand \"nope\" - failed to resolve field \"nope\"",
            ),
            (
                "level%3Dnope",
                "invalid right operand \"nope\" - failed to resolve field \"nope\"",
            ),
            ("level%3E%3E8", "invalid sign operator \">>\""),
            ("level%3E%3D", "invalid or incomplete filter expression"),
            (
                "%28level%3D1",
                "invalid formatted group - missing 1 closing bracket(s)",
            ),
            ("level%3D1%29", "unexpected character ')'"),
            ("level%3D1+%26+2", "invalid join operator \"&\""),
            (
                "%40nope%3D1",
                "invalid left operand \"@nope\" - failed to resolve field \"@nope\"",
            ),
            (
                "level%3D%22unterminated",
                "invalid quoted text \"\\\"unterminated\"",
            ),
        ] {
            let (status, body, log) =
                get(&router, &token, &format!("/api/logs?filter={filter}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{filter}");
            assert_eq!(body, generic_400(), "{filter}");
            assert_eq!(
                log.expect("error log data").details,
                json!(expected),
                "{filter}"
            );
        }
    }

    #[tokio::test]
    async fn missing_log_row_logs_sql_no_rows() {
        let (router, _app, token) = test_router().await;

        let (status, body, log) = get(&router, &token, "/api/logs/nope123").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({
                "status": 404,
                "message": "The requested resource wasn't found.",
                "data": {},
            })
        );
        assert_eq!(log.unwrap().details, json!("sql: no rows in result set"));
    }

    async fn send_method(
        router: &axum::Router,
        method: Method,
        token: Option<&str>,
        uri: &str,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        let response = router
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value)
    }

    /// C: Go registers only GET for `/api/logs/stats`; other methods are the
    /// router's generic 404 (before auth), and a DELETE must never truncate the
    /// logs. OPTIONS stays 204.
    #[tokio::test]
    async fn stats_only_answers_get_and_options() {
        let (router, app, token) = test_router().await;
        seed_logs(&app, 2);

        let (status, body, _) = get(&router, &token, "/api/logs/stats").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.as_array().expect("stats array").is_empty(), "{body}");

        let (status, body) = send_method(&router, Method::OPTIONS, None, "/api/logs/stats").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);

        for method in [Method::POST, Method::DELETE, Method::PUT, Method::PATCH] {
            for auth in [Some(token.as_str()), None] {
                let (status, body) =
                    send_method(&router, method.clone(), auth, "/api/logs/stats").await;
                assert_eq!(
                    status,
                    StatusCode::NOT_FOUND,
                    "{method:?} auth={auth:?}: {body}"
                );
                assert_eq!(
                    body["message"], "The requested resource wasn't found.",
                    "{method:?} auth={auth:?}: {body}"
                );
            }
        }

        // DELETE /api/logs/stats must not reach the truncate handler.
        let (status, body, _) = get(&router, &token, "/api/logs?perPage=1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 2, "{body}");
    }
}
