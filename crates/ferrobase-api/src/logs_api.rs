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
    let query = request.uri().query().unwrap_or_default();
    let page = param(query, "page")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    let per_page = param(query, "perPage")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(30)
        .clamp(1, 500);
    let order = match param(query, "sort").as_deref() {
        Some("created") => LogOrder::CreatedAsc,
        Some("level") => LogOrder::LevelAsc,
        Some("-level") => LogOrder::LevelDesc,
        _ => LogOrder::CreatedDesc,
    };

    let query = LogQuery {
        limit: Some(per_page),
        offset: (page - 1).saturating_mul(per_page),
        order,
        ..LogQuery::default()
    };
    let (total, items) = match with_store(&app, |store| {
        Ok((store.count(&LogQuery::default())?, store.list(&query)?))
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

async fn stats(State(app): State<Arc<App>>, _request: Request) -> Response {
    match with_store(&app, |store| store.stats(&LogQuery::default())) {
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
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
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
