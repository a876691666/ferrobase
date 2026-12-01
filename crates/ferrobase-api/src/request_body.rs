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
//! The collection handlers bind typed Go structs, so they need the raw
//! `e.Request.Form` map and Go's JSON decoder rules instead: [`read_form_pairs`]
//! returns the ordered `(key, value)` pairs (`ParseForm`/`ParseMultipartForm`,
//! including the URL query merge) and [`parse_json_bind_value`] /
//! [`parse_json_payload_value`] reproduce `encoding/json` v2 (duplicate member
//! names are an error) with the outer `BindBody` streaming decoder and the
//! inner `json.Unmarshal` completeness rules respectively.
//!
//! Form values are kept as strings (with repeated keys becoming arrays), which
//! matches Go's struct binder: auth form structs are populated from the raw
//! `url.Values` strings (numbers are converted per field), unlike the record
//! body, which Go decodes into `map[string]any` and then coerces per field.

use std::fmt;

use axum::body::to_bytes;
use axum::extract::multipart::{Field, MultipartError};
use axum::extract::{FromRequest, Multipart, Request};
use axum::http::header::CONTENT_TYPE;
use serde::Deserialize;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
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

/// Returns the raw `Content-Type` header value.
///
/// Go's `BindBody` dispatches with case-sensitive `strings.HasPrefix` checks on
/// the header value, so this deliberately does **not** lowercase (unlike
/// [`content_type`], which the record/auth handlers use).
pub(crate) fn bind_content_type(request: &Request) -> String {
    request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

/// Returns `true` when Go's `BindBody` would return before parsing anything
/// (`Request.ContentLength == 0`).
///
/// The size hint is exact for requests with a known length (including the
/// empty-body case the test helpers send); a chunked body without an exact
/// hint is treated as a real body and decoded.
pub(crate) fn has_empty_bind_body(request: &Request) -> bool {
    use http_body::Body;
    request.body().size_hint().exact() == Some(0)
}

/// Decodes a form body into the ordered `(key, value)` pairs Go exposes through
/// `e.Request.Form`.
///
/// `ParseForm`/`ParseMultipartForm` merge the URL query into `Form` as well,
/// but in opposite orders: urlencoded bodies put the POST values first and
/// append the query, while multipart bodies start with the query and append
/// the multipart values. The order matters because Go's struct binder uses
/// `values[0]` for scalar fields.
pub(crate) async fn read_form_pairs(request: Request) -> Result<Vec<(String, String)>, ()> {
    let query = request.uri().query().unwrap_or_default().to_owned();
    let multipart = is_multipart(&request);
    let (body_pairs, query_pairs) = if multipart {
        (
            read_multipart_field_pairs(request).await?,
            parse_urlencoded_pairs_go(query.as_bytes())?,
        )
    } else {
        let body = to_bytes(request.into_body(), MAX_AUTH_BODY_BYTES)
            .await
            .map_err(|_| ())?;
        (
            parse_urlencoded_pairs_go(&body)?,
            parse_urlencoded_pairs_go(query.as_bytes())?,
        )
    };

    let mut pairs = Vec::with_capacity(body_pairs.len() + query_pairs.len());
    if multipart {
        pairs.extend(query_pairs);
        pairs.extend(body_pairs);
    } else {
        pairs.extend(body_pairs);
        pairs.extend(query_pairs);
    }
    Ok(pairs)
}

/// Reads the text fields of a `multipart/form-data` body.
///
/// Go's `multipart.Reader.ReadForm` routes any part with a non-empty
/// `FileName()` into `MultipartForm.File`; only the remaining text values end
/// up in `Form`. Parts without a name are skipped.
async fn read_multipart_field_pairs(request: Request) -> Result<Vec<(String, String)>, ()> {
    let mut multipart = Multipart::from_request(request, &())
        .await
        .map_err(|_| ())?;
    let mut pairs = Vec::new();
    while let Some(field) = multipart.next_field().await.map_err(|_| ())? {
        let Some(name) = field.name().map(str::to_owned) else {
            continue;
        };
        if field
            .file_name()
            .is_some_and(|filename| !filename.is_empty())
        {
            continue;
        }
        pairs.push((name, field.text().await.map_err(|_| ())?));
    }
    Ok(pairs)
}

/// Parses an `application/x-www-form-urlencoded` body like Go's
/// `url.ParseQuery`:
///
/// * `&` separates pairs (empty segments are skipped),
/// * a raw `;` inside a segment is the "invalid semicolon separator" error,
/// * `=` separates the key from the value (first `=` only),
/// * `%XX` must be a valid escape and `+` is a space.
fn parse_urlencoded_pairs_go(body: &[u8]) -> Result<Vec<(String, String)>, ()> {
    let mut pairs = Vec::new();
    for segment in body.split(|byte| *byte == b'&') {
        if segment.is_empty() {
            continue;
        }
        if segment.contains(&b';') {
            return Err(());
        }
        let (raw_key, raw_value) = match segment.iter().position(|byte| *byte == b'=') {
            Some(index) => (&segment[..index], &segment[index + 1..]),
            None => (segment, &body[..0]),
        };
        pairs.push((
            decode_query_component(raw_key)?,
            decode_query_component(raw_value)?,
        ));
    }
    Ok(pairs)
}

/// Go's `url.QueryUnescape`: `+` becomes a space and every `%` must start a
/// two-digit hex escape.
fn decode_query_component(raw: &[u8]) -> Result<String, ()> {
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'%' {
            if index + 2 >= raw.len()
                || !raw[index + 1].is_ascii_hexdigit()
                || !raw[index + 2].is_ascii_hexdigit()
            {
                return Err(());
            }
            index += 3;
        } else {
            index += 1;
        }
    }

    let mut decoded = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        match raw[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' => {
                decoded.push(hex_digit(raw[index + 1]) * 16 + hex_digit(raw[index + 2]));
                index += 3;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    Ok(String::from_utf8_lossy(&decoded).into_owned())
}

fn hex_digit(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        _ => byte - b'A' + 10,
    }
}

/// Decodes the outer `BindBody` JSON payload.
///
/// Go streams one value out of the request body (`json.UnmarshalDecode`), so
/// trailing bytes after the first complete value are ignored. `encoding/json`
/// v2 rejects duplicate object member names, which serde_json would silently
/// collapse (last value wins); [`BindJson`] restores the Go error.
pub(crate) fn parse_json_bind_value(body: &[u8]) -> Result<Value, ()> {
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    let BindJson(value) = BindJson::deserialize(&mut deserializer).map_err(|_| ())?;
    Ok(value)
}

/// Decodes a serialized `@jsonPayload` value.
///
/// `router.UnmarshalRequestData` uses `json.Unmarshal`, which also rejects
/// trailing bytes (unlike the outer streaming decoder).
pub(crate) fn parse_json_payload_value(raw: &[u8]) -> Result<Value, ()> {
    let mut deserializer = serde_json::Deserializer::from_slice(raw);
    let BindJson(value) = BindJson::deserialize(&mut deserializer).map_err(|_| ())?;
    deserializer.end().map_err(|_| ())?;
    Ok(value)
}

/// `serde_json::Value` with Go's duplicate-member-name rejection.
struct BindJson(Value);

impl<'de> Deserialize<'de> for BindJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(BindJsonVisitor).map(BindJson)
    }
}

struct BindJsonVisitor;

impl<'de> Visitor<'de> for BindJsonVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value without duplicate object member names")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Value, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        BindJson::deserialize(deserializer).map(|value| value.0)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(BindJson(value)) = sequence.next_element::<BindJson>()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut object = Map::new();
        while let Some((key, BindJson(value))) = map.next_entry::<String, BindJson>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom("duplicate object member name"));
            }
            object.insert(key, value);
        }
        Ok(Value::Object(object))
    }
}
