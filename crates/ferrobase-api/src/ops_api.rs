//! Superuser operations endpoints: cron list and backups.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_jobs::backup::BackupManager;
use serde_json::json;

use crate::error::ApiError;

/// `GET /api/crons`
pub(crate) async fn crons(State(_app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET {
        return ApiError::not_found().into_response();
    }
    Json(json!([
        {"id": "__pbDBOptimize__", "expression": "0 0 * * *"},
        {"id": "__pbMFACleanup__", "expression": "0 * * * *"},
        {"id": "__pbOTPCleanup__", "expression": "0 * * * *"},
        {"id": "__pbLogsCleanup__", "expression": "0 */6 * * *"},
    ]))
    .into_response()
}

/// `GET/POST /api/backups`
pub(crate) async fn backups(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    let manager =
        BackupManager::new(&app.config().data_dir).with_app_name(&app.settings().meta.app_name);

    match *request.method() {
        Method::GET => match manager.list() {
            Ok(items) => Json(items).into_response(),
            Err(error) => {
                tracing::warn!(%error, "list backups failed");
                ApiError::internal("Failed to list backups.").into_response()
            }
        },
        Method::POST => {
            let result = app
                .db()
                .with_conn(move |conn| {
                    manager
                        .create_with_snapshot(None, conn, None)
                        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
                })
                .await;
            match result {
                Ok(info) => Json(info).into_response(),
                Err(error) => {
                    tracing::warn!(%error, "create backup failed");
                    ApiError::internal("Failed to create backup.").into_response()
                }
            }
        }
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// `GET/DELETE /api/backups/{key}`
pub(crate) async fn backup_item(
    State(app): State<Arc<App>>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    let manager =
        BackupManager::new(&app.config().data_dir).with_app_name(&app.settings().meta.app_name);

    match *request.method() {
        Method::DELETE => match manager.delete(&key) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => {
                tracing::warn!(%error, "delete backup failed");
                ApiError::not_found().into_response()
            }
        },
        Method::GET | Method::HEAD => {
            let path = app.config().data_dir.join("backups").join(&key);
            let data = match tokio::fs::read(&path).await {
                Ok(data) => data,
                Err(_) => return ApiError::file_not_found().into_response(),
            };
            let body = if request.method() == Method::HEAD {
                Body::empty()
            } else {
                Body::from(data.clone())
            };
            let mut response = Response::new(body);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            );
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename=\"{key}\"")).unwrap(),
            );
            response.headers_mut().insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&data.len().to_string()).unwrap(),
            );
            response
        }
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}
