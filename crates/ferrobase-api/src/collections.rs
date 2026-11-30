//! `/api/collections` CRUD endpoints (superuser only).

use std::sync::Arc;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_schema::{Collection, CollectionType};
use serde_json::{Value, json};

use crate::auth::require_superuser;
use crate::error::ApiError;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_PER_PAGE: usize = 30;
const MAX_PER_PAGE: usize = 500;

/// `/api/collections`
pub(crate) async fn root(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    match *request.method() {
        Method::GET => list(&app, request.uri().query().unwrap_or_default()),
        Method::POST => create(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// `/api/collections/{collection}`
pub(crate) async fn item(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    match *request.method() {
        Method::GET => view(&app, &name),
        Method::PATCH => update(State(app), name, request).await,
        Method::DELETE => delete(State(app), &name).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// `/api/collections/{collection}/truncate`
pub(crate) async fn truncate(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    if request.method() != Method::DELETE {
        return ApiError::not_found().into_response();
    }

    let Some(collection) = app.collection(&name) else {
        return ApiError::not_found().into_response();
    };
    if collection.collection_type == CollectionType::View {
        return ApiError::bad_request(
            "View collections cannot be truncated since they don't store their own records.",
        )
        .into_response();
    }

    match app.truncate_collection(&collection).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            tracing::warn!(%error, "truncate collection failed");
            ApiError::bad_request("Failed to truncate collection.").into_response()
        }
    }
}

fn list(app: &App, query: &str) -> Response {
    let mut page = 1usize;
    let mut per_page = DEFAULT_PER_PAGE;

    for (key, value) in form_urlencoded_pairs(query) {
        match key.as_str() {
            "page" => page = value.parse().unwrap_or(1).max(1),
            "perPage" => {
                per_page = value
                    .parse()
                    .unwrap_or(DEFAULT_PER_PAGE)
                    .clamp(1, MAX_PER_PAGE);
            }
            _ => {}
        }
    }

    let collections = app.collections();
    let total = collections.len();
    let total_pages = total.div_ceil(per_page);
    let start = (page - 1).saturating_mul(per_page).min(total);
    let end = (start + per_page).min(total);

    let items: Vec<Value> = collections[start..end]
        .iter()
        .map(Collection::to_api_value)
        .collect();

    Json(json!({
        "page": page,
        "perPage": per_page,
        "totalItems": total,
        "totalPages": total_pages,
        "items": items,
    }))
    .into_response()
}

fn view(app: &App, name: &str) -> Response {
    match app.collection(name) {
        Some(collection) => Json(collection.to_api_value()).into_response(),
        None => ApiError::not_found().into_response(),
    }
}

async fn create(State(app): State<Arc<App>>, request: Request) -> Response {
    let Some(value) = read_json(request).await else {
        return ApiError::bad_request(
            "Failed to load the submitted data due to invalid formatting.",
        )
        .into_response();
    };

    let mut collection = match Collection::from_api_value(value) {
        Ok(collection) => collection,
        Err(_) => {
            return ApiError::bad_request(
                "Failed to load the submitted data due to invalid formatting.",
            )
            .into_response();
        }
    };

    collection.prepare_for_save();

    if let Err(error) = collection.validate() {
        return collection_error("Failed to create collection.", error, app.as_ref())
            .into_response();
    }

    if app.collection(&collection.id).is_some() || app.collection(&collection.name).is_some() {
        return ApiError::bad_request("Failed to create collection.").into_response();
    }

    match app.save_collection(&mut collection, None).await {
        Ok(()) => {
            let value = app
                .collection(&collection.id)
                .map(|stored| stored.to_api_value())
                .unwrap_or_else(|| collection.to_api_value());
            Json(value).into_response()
        }
        Err(error) => {
            collection_error("Failed to create collection.", error, app.as_ref()).into_response()
        }
    }
}

async fn update(State(app): State<Arc<App>>, name: String, request: Request) -> Response {
    let Some(old) = app.collection(&name) else {
        return ApiError::not_found().into_response();
    };
    let Some(patch) = read_json(request).await else {
        return ApiError::bad_request(
            "Failed to load the submitted data due to invalid formatting.",
        )
        .into_response();
    };

    let mut base = old.to_api_value();
    merge_json(&mut base, patch);

    let mut collection = match Collection::from_api_value(base) {
        Ok(collection) => collection,
        Err(_) => {
            return ApiError::bad_request(
                "Failed to load the submitted data due to invalid formatting.",
            )
            .into_response();
        }
    };
    preserve_auth_secrets(&old, &mut collection);
    collection.prepare_for_save();

    if let Err(error) = collection.validate_update(&old) {
        return collection_error("Failed to update collection.", error, app.as_ref())
            .into_response();
    }

    // A rename must not collide with another collection.
    if collection.name != old.name && app.collection(&collection.name).is_some() {
        return ApiError::bad_request("Failed to update collection.").into_response();
    }

    match app.save_collection(&mut collection, Some(&old)).await {
        Ok(()) => {
            let value = app
                .collection(&collection.id)
                .map(|stored| stored.to_api_value())
                .unwrap_or_else(|| collection.to_api_value());
            Json(value).into_response()
        }
        Err(error) => {
            collection_error("Failed to update collection.", error, app.as_ref()).into_response()
        }
    }
}

async fn delete(State(app): State<Arc<App>>, name: &str) -> Response {
    let Some(collection) = app.collection(name) else {
        return ApiError::not_found().into_response();
    };

    if collection.system {
        return ApiError::bad_request("Failed to delete collection").into_response();
    }

    match app.delete_collection(&collection).await {
        Ok(()) => {
            if let Ok(storage) = ferrobase_files::Storage::local(&app.config().data_dir) {
                let _ = storage.delete_collection_dir(&collection.id);
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "delete collection failed");
            ApiError::bad_request("Failed to delete collection").into_response()
        }
    }
}

async fn read_json(request: Request) -> Option<Value> {
    let body = to_bytes(request.into_body(), MAX_BODY_BYTES).await.ok()?;
    serde_json::from_slice(&body).ok()
}

/// API responses redact auth secrets; a PATCH must not wipe the stored ones.
fn preserve_auth_secrets(old: &Collection, new: &mut Collection) {
    let (Ok(old), Ok(new)) = (old.options.as_auth(), new.options.as_auth_mut()) else {
        return;
    };
    new.auth_token.secret.clone_from(&old.auth_token.secret);
    new.password_reset_token
        .secret
        .clone_from(&old.password_reset_token.secret);
    new.email_change_token
        .secret
        .clone_from(&old.email_change_token.secret);
    new.verification_token
        .secret
        .clone_from(&old.verification_token.secret);
    new.file_token.secret.clone_from(&old.file_token.secret);

    if let (Some(new_providers), Some(old_providers)) =
        (&mut new.oauth2.providers, &old.oauth2.providers)
    {
        for provider in new_providers {
            if let Some(previous) = old_providers.iter().find(|item| item.name == provider.name) {
                provider.client_secret.clone_from(&previous.client_secret);
            }
        }
    }
}

fn collection_error(message: &str, error: impl std::fmt::Display, _app: &App) -> ApiError {
    tracing::debug!(%error, message);
    ApiError::bad_request(message)
}

fn merge_json(base: &mut Value, patch: Value) {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                if let Some(existing) = base_map.get_mut(&key) {
                    merge_json(existing, value);
                } else {
                    base_map.insert(key, value);
                }
            }
        }
        (base, patch) => *base = patch,
    }
}

fn form_urlencoded_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (decode(key), decode(value))
        })
        .collect()
}

fn decode(value: &str) -> String {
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

/// `GET /api/collections/meta/scaffolds` — default collection templates used by
/// the dashboard when creating a new collection.
pub(crate) async fn scaffolds(State(app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET {
        return ApiError::not_found().into_response();
    }
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }

    let mut base = ferrobase_schema::Collection::new_base("");
    base.id.clear();
    let mut auth = ferrobase_schema::Collection::new_auth("");
    auth.id.clear();
    let mut view = ferrobase_schema::Collection::new_view("");
    view.id.clear();

    let _ = app;
    Json(json!({
        "base": base.to_api_value(),
        "auth": auth.to_api_value(),
        "view": view.to_api_value(),
    }))
    .into_response()
}

/// `GET /api/collections/meta/oauth2-providers` — provider metadata used by the
/// dashboard's auth settings.
pub(crate) async fn oauth2_providers(State(_app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET {
        return ApiError::not_found().into_response();
    }
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    let providers: Value =
        serde_json::from_str(include_str!("oauth2_providers.json")).unwrap_or_else(|_| json!([]));
    Json(providers).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_preserves_redacted_auth_secrets() {
        let old = Collection::new_auth("members");
        let mut new = old.clone();
        if let Ok(options) = new.options.as_auth_mut() {
            options.auth_token.secret.clear();
            options.verification_token.secret.clear();
        }

        preserve_auth_secrets(&old, &mut new);

        let old = old.options.as_auth().unwrap();
        let new = new.options.as_auth().unwrap();
        assert_eq!(new.auth_token.secret, old.auth_token.secret);
        assert_eq!(new.verification_token.secret, old.verification_token.secret);
    }
}
