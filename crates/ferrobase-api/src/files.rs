//! File serving and short-lived file tokens.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_files::mime;
use ferrobase_files::{ThumbSize, is_servable_thumb_size};
use ferrobase_schema::{FieldType, quote_identifier};
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};

use crate::auth::{AuthContext, load_token_key};
use crate::error::ApiError;
use crate::records::query_one;

/// `POST /api/files/token`
pub(crate) async fn token(State(app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::POST {
        return ApiError::not_found().into_response();
    }

    let Some(auth) = request.extensions().get::<AuthContext>().cloned() else {
        return ApiError::unauthorized("The request requires valid record authorization token.")
            .into_response();
    };
    let Some(collection) = app.collection(&auth.record.collection_id) else {
        return ApiError::not_found().into_response();
    };
    let Ok(options) = collection.options.as_auth() else {
        return ApiError::bad_request("The collection is not an auth collection.").into_response();
    };

    let ttl = if options.file_token.duration > 0 {
        options.file_token.duration as u64
    } else {
        180
    };
    let token_key = match load_token_key(&app, &collection, &auth.record.id).await {
        Ok(token_key) => token_key,
        Err(_) => return ApiError::internal("Failed to create file token.").into_response(),
    };
    let signer = ferrobase_auth::file_token::sign_file_token(
        &auth.record.id,
        &collection.id,
        &token_key,
        &options.file_token.secret,
        std::time::Duration::from_secs(ttl),
        ferrobase_auth::now_unix(),
    );

    match signer {
        Ok(token) => Json(json!({ "token": token })).into_response(),
        Err(_) => ApiError::internal("Failed to create file token.").into_response(),
    }
}

/// `GET /api/files/{collection}/{record}/{filename}`
pub(crate) async fn serve(
    State(app): State<Arc<App>>,
    Path((collection_name, record_id, filename)): Path<(String, String, String)>,
    request: Request,
) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return ApiError::not_found().into_response();
    }

    let Some(collection) = app.collection(&collection_name) else {
        return ApiError::not_found().into_response();
    };
    let table = quote_identifier(&collection.name);
    let sql = format!("SELECT * FROM {table} WHERE id = ?1");
    let id = record_id.clone();
    let collection_for_query = Arc::new(collection.clone());
    let record = app
        .db()
        .with_conn(move |conn| query_one(conn, &sql, &[SqlValue::Text(id)], &collection_for_query))
        .await;

    let record = match record {
        Ok(Some(record)) => record,
        Ok(None) => return ApiError::file_not_found().into_response(),
        Err(error) => {
            tracing::warn!(%error, "file record lookup failed");
            return ApiError::file_not_found().into_response();
        }
    };

    let Some(field) = collection.fields.iter().find(|field| {
        field.field_type == FieldType::File && file_field_contains(field, &record, &filename)
    }) else {
        return ApiError::file_not_found().into_response();
    };

    let protected = field
        .as_file()
        .map(|options| options.protected)
        .unwrap_or(false);
    if protected {
        let token = query_param(&request, "token");
        let token_key = record
            .get("tokenKey")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let authorized = token
            .as_deref()
            .and_then(|token| {
                collection.options.as_auth().ok().and_then(|options| {
                    ferrobase_auth::file_token::verify_file_token(
                        token,
                        token_key,
                        &options.file_token.secret,
                        ferrobase_auth::now_unix(),
                    )
                    .ok()
                })
            })
            .is_some_and(|claims| {
                ferrobase_auth::file_token::file_token_authorizes(
                    &claims,
                    &record_id,
                    &collection.id,
                )
            });
        if !authorized {
            return ApiError::forbidden("The request requires a valid file token.").into_response();
        }
    }

    let storage = match app.async_storage() {
        Ok(storage) => storage,
        Err(error) => {
            tracing::warn!(%error, "file storage open failed");
            // Go's `NewFilesystem` failure is a 500, not a missing file.
            return ApiError::internal("Filesystem initialization failure.").into_response();
        }
    };

    let allowed_thumbs = field
        .as_file()
        .ok()
        .and_then(|options| options.thumbs)
        .unwrap_or_default();
    let thumb = query_param(&request, "thumb")
        .filter(|value| is_servable_thumb_size(value, &allowed_thumbs));

    // PocketBase creates a thumb lazily in the *same* filesystem (S3 included)
    // and then serves the stored thumb; fall back to the original on any error.
    let mut file = None;
    if let Some(size) = thumb
        .as_deref()
        .and_then(|value| ThumbSize::parse(value).ok())
    {
        let generated = storage
            .ensure_thumb(
                collection.id.clone(),
                record_id.clone(),
                filename.clone(),
                size,
                Default::default(),
            )
            .await;
        if matches!(generated, Ok(Some(_)))
            && let Ok(thumbnail) = storage
                .read_thumb(
                    collection.id.clone(),
                    record_id.clone(),
                    filename.clone(),
                    size,
                )
                .await
        {
            file = Some(thumbnail);
        }
    }
    let file = match file {
        Some(file) => file,
        None => match storage
            .read(collection.id.clone(), record_id.clone(), filename.clone())
            .await
        {
            Ok(file) => file,
            Err(_) => return ApiError::file_not_found().into_response(),
        },
    };

    let content_type = mime::serve_content_type(&filename, &file.content_type);
    let force_download = query_param(&request, "download").is_some();
    let disposition = mime::content_disposition(&filename, force_download, &content_type);

    if let Some(modified) = file.modified {
        if let Some(since) = request
            .headers()
            .get(header::IF_MODIFIED_SINCE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| chrono::DateTime::parse_from_rfc2822(value).ok())
        {
            let modified: chrono::DateTime<chrono::Utc> = modified.into();
            if modified <= since.with_timezone(&chrono::Utc) {
                let mut response = Response::new(Body::empty());
                *response.status_mut() = StatusCode::NOT_MODIFIED;
                return response;
            }
        }
    }

    let mut start = 0usize;
    let mut end = file.data.len();
    let mut partial = false;
    if let Some(range) = request
        .headers()
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes="))
    {
        let range = range.split(',').next().unwrap_or_default().trim();
        if let Some((from, to)) = range.split_once('-') {
            let parsed_from = from.trim().parse::<usize>().ok();
            let parsed_to = to.trim().parse::<usize>().ok();
            match (parsed_from, parsed_to) {
                (Some(from), None) if from < file.data.len() => {
                    start = from;
                    partial = true;
                }
                (Some(from), Some(to)) if from <= to && from < file.data.len() => {
                    start = from;
                    end = (to + 1).min(file.data.len());
                    partial = true;
                }
                (None, Some(suffix)) if suffix > 0 => {
                    start = file.data.len().saturating_sub(suffix);
                    partial = true;
                }
                _ => {
                    let mut response = Response::new(Body::empty());
                    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                    let _ = response.headers_mut().insert(
                        header::CONTENT_RANGE,
                        HeaderValue::from_str(&format!("bytes */{}", file.data.len())).unwrap(),
                    );
                    return response;
                }
            }
        }
    }

    let data = file.data[start..end].to_vec();
    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        Body::from(data.clone())
    };

    let mut response = Response::new(body);
    if partial {
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!(
                "bytes {start}-{}/{total}",
                end.saturating_sub(1),
                total = file.data.len()
            ))
            .unwrap(),
        );
    }
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    if let Ok(value) = HeaderValue::from_str(mime::SERVED_CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, value);
    }
    if let Ok(value) = HeaderValue::from_str(mime::SERVED_CONTENT_SECURITY_POLICY) {
        headers.insert(
            header::HeaderName::from_static("content-security-policy"),
            value,
        );
    }
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&data.len().to_string()).unwrap(),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(modified) = file.modified {
        let modified: chrono::DateTime<chrono::Utc> = modified.into();
        if let Ok(value) =
            HeaderValue::from_str(&modified.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
        {
            headers.insert(header::LAST_MODIFIED, value);
        }
    }
    headers.remove("x-frame-options");
    response
}

fn file_field_contains(
    field: &ferrobase_schema::Field,
    record: &serde_json::Map<String, Value>,
    filename: &str,
) -> bool {
    match record.get(&field.name) {
        Some(Value::String(value)) => value == filename,
        Some(Value::Array(values)) => values.iter().any(|value| value.as_str() == Some(filename)),
        _ => false,
    }
}

fn query_param(request: &Request, name: &str) -> Option<String> {
    let query = request.uri().query()?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        if key == name {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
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
        out.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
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
