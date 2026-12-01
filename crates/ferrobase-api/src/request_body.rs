//! PocketBase request-body decoding shared by record and auth handlers.
//!
//! PocketBase's `RequestEvent.BindBody` (`tools/router/event.go`) accepts three
//! content types:
//!
//! * `application/json` (and the JSON fallback for missing/unknown types),
//! * `multipart/form-data` (fields **and** file parts),
//! * `application/x-www-form-urlencoded` (`Request.ParseForm`).
//!
//! The record handlers in [`crate::records`] need the uploaded file parts, so
//! they keep their own multipart reader and only reuse
//! [`parse_urlencoded_pairs`] here. The auth handlers only need plain fields,
//! so [`read_object`] decodes all three shapes into one JSON object.
//!
//! Form values are kept as strings (with repeated keys becoming arrays), which
//! matches Go's struct binder: auth form structs are populated from the raw
//! `url.Values` strings (numbers are converted per field), unlike the record
//! body, which Go decodes into `map[string]any` and then coerces per field.

use axum::body::to_bytes;
use axum::extract::multipart::{Field, MultipartError};
use axum::extract::{FromRequest, Multipart, Request};
use axum::http::header::CONTENT_TYPE;
use serde_json::{Map, Value};

/// Maximum request body accepted by the auth handlers.
pub(crate) const MAX_AUTH_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Returns the lowercased request `Content-Type` (empty when missing).
pub(crate) fn content_type(request: &Request) -> String {
    request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Returns `true` for `application/x-www-form-urlencoded` requests.
pub(crate) fn is_urlencoded(request: &Request) -> bool {
    content_type(request).starts_with("application/x-www-form-urlencoded")
}

/// Returns `true` for `multipart/form-data` requests.
pub(crate) fn is_multipart(request: &Request) -> bool {
    content_type(request).starts_with("multipart/form-data")
}

/// Decodes a `application/x-www-form-urlencoded` body into its raw `(key,
/// value)` pairs, preserving order and repeated keys.
pub(crate) fn parse_urlencoded_pairs(body: &[u8]) -> Vec<(String, String)> {
    url::form_urlencoded::parse(body)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

/// Decodes the request body into a single JSON object.
///
/// JSON is used as-is; `application/x-www-form-urlencoded` and
/// `multipart/form-data` bodies are flattened (repeated keys become arrays,
/// like Go's map binder). File parts of a multipart auth body are ignored
/// because none of PocketBase's auth forms has a file field.
pub(crate) async fn read_object(request: Request) -> Option<Map<String, Value>> {
    let urlencoded = is_urlencoded(&request);
    if is_multipart(&request) {
        let mut multipart = Multipart::from_request(request, &()).await.ok()?;
        let mut data = Map::new();
        while let Some(field) = multipart.next_field().await.ok()? {
            let Some(name) = field.name().map(str::to_owned) else {
                continue;
            };
            if field.file_name().is_some() {
                continue;
            }
            let text = field.text().await.ok()?;
            insert_or_append(&mut data, &name, Value::String(text));
        }
        return Some(data);
    }

    let body = to_bytes(request.into_body(), MAX_AUTH_BODY_BYTES)
        .await
        .ok()?;
    if urlencoded {
        let mut data = Map::new();
        for (name, text) in parse_urlencoded_pairs(&body) {
            insert_or_append(&mut data, &name, Value::String(text));
        }
        return Some(data);
    }

    // Go's `BindBody` returns early when `Request.ContentLength == 0`, leaving
    // the destination struct at its zero value. An empty object reproduces
    // that: every field keeps its Go zero value, so the form's own validation
    // runs instead of a loading error (e.g. the required `query`/`email`/
    // `filesystem` errors).
    if body.is_empty() {
        return Some(Map::new());
    }

    let value: Value = serde_json::from_slice(&body).ok()?;
    match value {
        // `json.Unmarshal("null", &struct)` is a no-op, so the zero value is
        // what the handler validates.
        Value::Null => Some(Map::new()),
        Value::Object(map) => Some(map),
        // Any other JSON kind fails to unmarshal into the form struct.
        _ => None,
    }
}

/// Case-insensitive field lookup, matching Go's `json.MatchCaseInsensitiveNames`
/// and the form binder's struct-tag matching.
pub(crate) fn field<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    if let Some(value) = object.get(name) {
        return Some(value);
    }
    object
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// Reads one multipart field body into a single owned buffer.
///
/// This performs the same operation as `axum::extract::multipart::Field::bytes`
/// (multer's per-chunk size checking and error values are preserved) but it
/// collects the chunks straight into the `Vec<u8>` that
/// [`ferrobase_files::Upload`] owns. `Field::bytes` builds an intermediate
/// `BytesMut`/`Bytes` that callers then had to `to_vec()`, so a 1 MiB file part
/// was copied twice (plus the intermediate allocation); reading the chunks
/// directly copies it once.
pub(crate) async fn read_multipart_field_bytes(
    field: &mut Field<'_>,
) -> Result<Vec<u8>, MultipartError> {
    let mut data = Vec::new();
    while let Some(chunk) = field.chunk().await? {
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// Appends `value` under `name`, turning repeated keys into a JSON array (Go's
/// `map[string]any` binder behavior for `url.Values`).
pub(crate) fn insert_or_append(data: &mut Map<String, Value>, name: &str, value: Value) {
    match data.get_mut(name) {
        Some(Value::Array(values)) => values.push(value),
        Some(existing) => {
            let previous = existing.take();
            *existing = Value::Array(vec![previous, value]);
        }
        None => {
            data.insert(name.to_owned(), value);
        }
    }
}
