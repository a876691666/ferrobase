//! `/api/logs` (superuser) backed by PocketBase's auxiliary database.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_filter::{FilterError, NullFallback, ResolvedField, Resolver};
use ferrobase_jobs::logs::{LogOrder, LogQuery, LogStore};
use serde_json::json;

use crate::error::ApiError;

/// Dispatches `/api/logs` and `/api/logs/stats`.
pub(crate) async fn root(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    let path = request.uri().path().to_owned();
    if path.ends_with("/stats") {
        return stats(State(app), request).await;
    }
    match *request.method() {
        Method::GET => list(State(app), request).await,
        Method::DELETE => truncate(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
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

    match with_store(&app, |store| store.find(&id)) {
        Ok(Some(entry)) => Json(entry).into_response(),
        Ok(None) => ApiError::not_found().into_response(),
        Err(error) => error.into_response(),
    }
}

async fn list(State(app): State<Arc<App>>, request: Request) -> Response {
    let params = request.uri().query().unwrap_or_default();
    let page = param(params, "page")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    let per_page = param(params, "perPage")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(30)
        .clamp(1, 500);
    let order = match param(params, "sort").as_deref() {
        Some("created") => LogOrder::CreatedAsc,
        Some("-created") => LogOrder::CreatedDesc,
        Some("level") => LogOrder::LevelAsc,
        Some("-level") => LogOrder::LevelDesc,
        // Go's `search.Provider` has no default sort and keeps `rowid` order.
        _ => LogOrder::Natural,
    };

    let mut query = LogQuery {
        limit: Some(per_page),
        offset: (page - 1).saturating_mul(per_page),
        order,
        ..LogQuery::default()
    };
    if let Some(filter) = param(params, "filter") {
        match compile_log_filter(&filter) {
            Ok(predicate) => query.predicate = predicate,
            // Go's `logsList` wraps the parse error with `BadRequestError("", err)`.
            Err(_) => return ApiError::bad_request("").into_response(),
        }
    }
    let (total, items) = match with_store(&app, |store| {
        Ok((store.count(&query)?, store.list(&query)?))
    }) {
        Ok(result) => result,
        Err(error) => return error.into_response(),
    };
    let total = u64::try_from(total).unwrap_or(0);
    Json(json!({
        "page": page,
        "perPage": per_page,
        "totalItems": total,
        "totalPages": total.div_ceil(u64::from(per_page)),
        "items": items,
    }))
    .into_response()
}

async fn stats(State(app): State<Arc<App>>, request: Request) -> Response {
    let params = request.uri().query().unwrap_or_default();
    let mut query = LogQuery::default();
    if let Some(filter) = param(params, "filter") {
        match compile_log_filter(&filter) {
            Ok(predicate) => query.predicate = predicate,
            // Go's `logsStats` uses an explicit `Invalid filter format.` message.
            Err(_) => return ApiError::bad_request("Invalid filter format.").into_response(),
        }
    }
    match with_store(&app, |store| store.stats(&query)) {
        Ok(stats) => Json(stats).into_response(),
        Err(_) => {
            tracing::warn!("log stats failed");
            ApiError::internal("Something went wrong while processing your request.")
                .into_response()
        }
    }
}

async fn truncate(State(app): State<Arc<App>>, _request: Request) -> Response {
    match with_store(&app, |store| store.truncate()) {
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
                let path =
                    log_json_path(identifier).ok_or_else(|| FilterError::UnresolvedIdentifier {
                        identifier: identifier.to_owned(),
                        offset: 0,
                    })?;
                Ok(
                    ResolvedField::expression(format!("JSON_EXTRACT(`data`, '{path}')"))
                        .with_null_fallback(NullFallback::Disabled),
                )
            }
            _ => Err(FilterError::UnresolvedIdentifier {
                identifier: identifier.to_owned(),
                offset: 0,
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

fn with_store<T>(
    app: &App,
    operation: impl FnOnce(&LogStore<'_>) -> ferrobase_jobs::Result<T>,
) -> Result<T, ApiError> {
    let path = app.config().data_dir.join("auxiliary.db");
    let connection = rusqlite::Connection::open(&path)
        .map_err(|_| ApiError::internal("Failed to open logs database."))?;
    let store = LogStore::new(&connection);
    store
        .ensure_schema()
        .map_err(|_| ApiError::internal("Failed to initialize logs database."))?;
    operation(&store)
        .map_err(|_| ApiError::internal("Something went wrong while processing your request."))
}

fn param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        if key == name {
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
}
