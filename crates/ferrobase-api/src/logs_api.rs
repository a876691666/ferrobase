//! `/api/logs` (superuser) backed by PocketBase's auxiliary database.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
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
        Some("level") => LogOrder::LevelAsc,
        Some("-level") => LogOrder::LevelDesc,
        _ => LogOrder::CreatedDesc,
    };

    let mut query = LogQuery {
        limit: Some(per_page),
        offset: (page - 1).saturating_mul(per_page),
        order,
        ..LogQuery::default()
    };
    if let Some(filter) = param(params, "filter") {
        apply_filter(&mut query, &filter);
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
        apply_filter(&mut query, &filter);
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

/// Translates the common admin-dashboard log filters onto [`LogQuery`].
///
/// The dashboard sends `level>=N`, `message~"..."`, `created>=...` and
/// `data.auth!='_superusers'`, combined with `&&`. Unknown clauses are ignored
/// rather than returning an error, matching PocketBase's tolerant filter API
/// for the controls we support.
fn apply_filter(query: &mut LogQuery, filter: &str) {
    for raw in filter.split("&&") {
        // Go's admin UI groups every clause in parentheses,
        // e.g. `(message~"x")&&(created <= "…")`; strip them before matching
        // the prefix.
        let mut clause = raw.trim();
        loop {
            let trimmed = clause
                .strip_prefix('(')
                .and_then(|value| value.strip_suffix(')'))
                .map(str::trim);
            match trimmed {
                Some(inner) if !inner.is_empty() => clause = inner,
                _ => break,
            }
        }
        if clause.is_empty() {
            continue;
        }
        // The dashboard writes `created <= "..."` and `level >= 8` with
        // spaces, while the bare matcher below expects `created<=`.
        let normalized = clause
            .replace(" <= ", "<=")
            .replace(" >= ", ">=")
            .replace(" < ", "<")
            .replace(" > ", ">")
            .replace(" = ", "=");
        let lower = normalized.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("level>=") {
            if let Ok(level) = value.trim().parse::<i32>() {
                query.min_level = Some(level);
            }
        } else if let Some(value) = lower.strip_prefix("level>") {
            if let Ok(level) = value.trim().parse::<i32>() {
                query.min_level = Some(level.saturating_add(1));
            }
        } else if let Some(value) = lower.strip_prefix("level<=") {
            if let Ok(level) = value.trim().parse::<i32>() {
                query.max_level = Some(level);
            }
        } else if let Some(value) = lower.strip_prefix("level<") {
            if let Ok(level) = value.trim().parse::<i32>() {
                query.max_level = Some(level.saturating_sub(1));
            }
        } else if let Some(value) = lower.strip_prefix("level=") {
            if let Ok(level) = value.trim().parse::<i32>() {
                query.level = Some(level);
            }
        } else if let Some(value) = normalized.strip_prefix("message~") {
            query.search = Some(unquote(value.trim()).to_owned());
        } else if let Some(value) = lower.strip_prefix("created>=") {
            if let Some(parsed) = ferrobase_jobs::datetime::parse_datetime(unquote(value.trim())) {
                query.created_from = Some(parsed);
            }
        } else if let Some(value) = lower.strip_prefix("created<=") {
            if let Some(parsed) = ferrobase_jobs::datetime::parse_datetime(unquote(value.trim())) {
                query.created_to = Some(parsed);
            }
        } else if let Some(value) = normalized.strip_prefix("data.auth!=") {
            query.auth_not = Some(unquote(value.trim()).to_owned());
        }
    }
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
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
    use ferrobase_jobs::logs::LogQuery;

    use super::apply_filter;

    #[test]
    fn parses_parenthesized_dashboard_filter() {
        let mut query = LogQuery::default();
        apply_filter(
            &mut query,
            "(data.auth!='_superusers')&&(message~\"probe marker\")&&(created <= \"2026-11-30 11:36:00.000Z\")",
        );
        assert_eq!(query.auth_not.as_deref(), Some("_superusers"));
        assert_eq!(query.search.as_deref(), Some("probe marker"));
        assert!(query.created_to.is_some());
        assert!(query.created_from.is_none());
    }

    #[test]
    fn parses_bare_level_and_created_clauses() {
        let mut query = LogQuery::default();
        apply_filter(
            &mut query,
            "level>=8&&level<10&&created>=\"2026-01-01 00:00:00.000Z\"",
        );
        assert_eq!(query.min_level, Some(8));
        assert_eq!(query.max_level, Some(9));
        assert!(query.created_from.is_some());
    }
}
