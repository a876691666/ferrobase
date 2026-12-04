//! `/api/settings` endpoints (superuser only).

use std::sync::Arc;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrobase_core::{App, Settings, SettingsListRequestEvent, SettingsUpdateRequestEvent};
use serde_json::{Value, json};

use crate::auth::require_superuser;
use crate::collections::{finish_response_chain, trigger_response_chain};
use crate::error::ApiError;
use crate::record_hooks::short_circuit;
use crate::{record_hooks, records};

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Dispatches GET/PATCH/OPTIONS.
pub(crate) async fn dispatch(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::GET => get(State(app), request).await,
        Method::PATCH => patch(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

async fn get(State(app): State<Arc<App>>, request: Request) -> Response {
    let auth = match require_superuser(&request) {
        Ok(auth) => auth.clone(),
        Err(error) => return error.into_response(),
    };

    let hook = &app.hooks().on_settings_list_request;
    if hook.is_empty() {
        return Json(redacted(app.settings().as_ref())).into_response();
    }

    // PocketBase clones the settings before the hook and serializes the clone,
    // so a handler that replaces the snapshot changes the response. The
    // serialization is the chain's terminal handler: a handler that never
    // calls `next()` gets PocketBase's empty `200 OK`.
    let request_info = records::RequestInfo::from_http(&request, records::REQUEST_CONTEXT_DEFAULT);
    let mut event = SettingsListRequestEvent::new(
        app.settings(),
        record_hooks::actor_from_auth(Some(&auth)),
        record_hooks::request_context(Some(&auth), Some(&request_info)),
    )
    .with_request(request_info.hook_request.clone());
    event.app = app.handle();
    let result = trigger_response_chain(hook, &mut event, move |event| {
        Box::pin(async move {
            if let Some(response) = short_circuit(&mut event.outcome()) {
                return response;
            }
            // Read the snapshot at `next()` time, so a handler that replaced it
            // before calling `next()` changes the response.
            Json(redacted(event.settings.as_ref())).into_response()
        })
    })
    .await;
    finish_response_chain(&mut event, result, "settings list")
}

/// PocketBase's `BindBody` failure message (`settingsSet`).
const LOAD_ERROR: &str = "An error occurred while loading the submitted data.";

async fn patch(State(app): State<Arc<App>>, request: Request) -> Response {
    let auth = match require_superuser(&request) {
        Ok(auth) => auth.clone(),
        Err(error) => return error.into_response(),
    };
    // Capture the request metadata before the body is consumed, and only when
    // the hook is bound (the unbound path keeps its exact current behaviour).
    let hook_bound = !app.hooks().on_settings_update_request.is_empty();
    let mut request_info = hook_bound
        .then(|| records::RequestInfo::from_http(&request, records::REQUEST_CONTEXT_DEFAULT));
    // PocketBase handlers can `BindBody` on `e.Request`; Ferrobase snapshots the
    // request before the body is consumed and attaches the bytes below.
    let mut hook_request = hook_bound.then(|| crate::request_context::from_request(&request, None));

    // Go checks `Request.ContentLength == 0` *before* looking at the content
    // type, so an empty body is a successful no-op even for `text/plain`.
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let body = match to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => return ApiError::bad_request(LOAD_ERROR).into_response(),
    };
    hook_request = hook_request.map(|context| context.with_body(body.to_vec()));

    let patch = if body.is_empty() {
        None
    } else {
        // Go only accepts a JSON body here; `text/plain` or a missing
        // `Content-Type` fails with the generic loading error and logs the
        // binder's `Unsupported Content-Type.` detail.
        if !content_type.starts_with("application/json") {
            return ApiError::bad_request(LOAD_ERROR)
                .with_raw_data(json!("Unsupported Content-Type."))
                .into_response();
        }
        match serde_json::from_slice::<Value>(&body) {
            // Go's `e.BindBody(&event.NewSettings)` sets the pointer to nil for
            // a JSON `null`, then `App.Save(nil)` panics and the router
            // recovery answers a generic 500. Reproduced for parity, including
            // the `[PANIC RECOVER]` prefix Go logs as `details` (the rest of
            // Go's value is the stack trace of that process, so it is not
            // reproducible byte-for-byte).
            Ok(Value::Null) => {
                return ApiError::internal("")
                    .with_raw_data(json!(PANIC_RECOVER_DETAIL))
                    .into_response();
            }
            Ok(Value::Object(map)) => Some(Value::Object(map)),
            // Arrays/scalars cannot be bound to the settings struct; Go logs
            // the binder's raw type error.
            Ok(value) => {
                return ApiError::bad_request(LOAD_ERROR)
                    .with_raw_data(json!(settings_bind_error(&value)))
                    .into_response();
            }
            // Malformed JSON uses the Go json/v2 `jsontext` diagnostics; the
            // response contract is the generic loading error, but the raw
            // diagnostic is what Go stores in the request log's `details`.
            Err(error) => {
                let detail = if error.classify() == serde_json::error::Category::Eof {
                    match first_json_byte(&body) {
                        // Go checks the top-level token type before it needs
                        // the rest of an array, so a truncated `[` is a type
                        // error rather than an EOF diagnostic.
                        Some(b'[') => {
                            "json: cannot unmarshal JSON array into Go core.Settings".to_owned()
                        }
                        _ => jsontext_eof_detail(&body),
                    }
                } else {
                    // Only truncated input was captured from the oracle. Keep
                    // the generic contract for the remaining syntax errors
                    // instead of inventing a diagnostic Go may word
                    // differently.
                    return ApiError::bad_request(LOAD_ERROR).into_response();
                };
                return ApiError::bad_request(LOAD_ERROR)
                    .with_raw_data(json!(detail))
                    .into_response();
            }
        }
    };

    if let Some(info) = request_info.as_mut()
        && let Some(Value::Object(map)) = &patch
    {
        info.body = Some(map.clone());
    }

    let mut base = match serde_json::to_value(app.settings().as_ref()) {
        Ok(value) => value,
        Err(_) => {
            return ApiError::internal("Failed to clone app settings.").into_response();
        }
    };
    if let Some(patch) = patch {
        merge_json(&mut base, patch);
    }

    let settings: Settings = match serde_json::from_value(base) {
        Ok(settings) => settings,
        Err(_) => {
            return ApiError::bad_request(LOAD_ERROR).into_response();
        }
    };

    // PocketBase's `OnSettingsUpdateRequest` runs after the patch was bound and
    // merged into a full snapshot, and before `Settings.Validate`/`Save`; the
    // snapshot a handler leaves in `event.new` is the one that is validated and
    // stored. Validate/save/serialize is the chain's terminal handler, so a
    // handler that never calls `next()` persists nothing and answers
    // PocketBase's empty `200 OK`. A handler error aborts before anything is
    // persisted.
    let hook = &app.hooks().on_settings_update_request;
    if hook.is_empty() {
        return finish_settings_update(&app, settings).await;
    }

    let app_handle = Arc::clone(&app);
    let mut event = SettingsUpdateRequestEvent::new(
        app.settings(),
        Arc::new(settings),
        record_hooks::actor_from_auth(Some(&auth)),
        record_hooks::request_context(Some(&auth), request_info.as_ref()),
    )
    .with_request(hook_request.map(Arc::new));
    event.app = app.handle();
    let result = trigger_response_chain(hook, &mut event, move |event| {
        let app = Arc::clone(&app_handle);
        Box::pin(async move {
            if let Some(response) = short_circuit(&mut event.outcome()) {
                return response;
            }
            // Read the snapshot at `next()` time, so a handler that replaced it
            // before calling `next()` is the one validated and persisted.
            let settings = (*event.new).clone();
            finish_settings_update(&app, settings).await
        })
    })
    .await;
    finish_response_chain(&mut event, result, "settings update")
}

/// The default work of `PATCH /api/settings` (PocketBase's `settingsSet`
/// `e.Next()` callback): validate the new snapshot, persist it and serialize
/// the stored settings.
async fn finish_settings_update(app: &App, settings: Settings) -> Response {
    // PocketBase's `Settings.Validate` runs inside `App.Save`; surface every
    // nested field error in `data` (`{"backups":{"s3":{"bucket":{...}}}}`).
    if let Err(invalid) = settings.validate() {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while saving the new settings.",
            nested_validation_data(&invalid),
        )
        // Go logs the raw `validation.Errors` tree: the same nesting with the
        // unsentenized messages as leaves.
        .with_raw_data(nested_raw_validation_data(&invalid))
        .into_response();
    }

    if app.save_settings(settings).await.is_err() {
        return ApiError::bad_request("An error occurred while saving the new settings.")
            .into_response();
    }

    Json(redacted(app.settings().as_ref())).into_response()
}

/// The stable prefix of the recover value Go's panic middleware wraps in
/// `InternalServerError` (`apis/middlewares.go`).
///
/// Go appends a 2 KiB `runtime.Stack(all=true)` snapshot: goroutine ids,
/// program counters, goroutine states and build paths. That snapshot differs
/// between two runs of the same Go binary, so it is process diagnostics, not
/// part of the observable contract (the status, message and this prefix are).
/// Ferrobase deliberately stops here instead of fabricating a Go stack. A Rust
/// backtrace is not possible on this path either: the request never panics in
/// Ferrobase (the Go-compatible 500 is synthesized below), and the release
/// profile builds with `panic = "abort"`, so there is no unwinding recovery
/// layer that could attach one without changing the process crash policy.
const PANIC_RECOVER_DETAIL: &str =
    "[PANIC RECOVER] runtime error: invalid memory address or nil pointer dereference";

/// Returns the first non-whitespace byte of a JSON body.
fn first_json_byte(body: &[u8]) -> Option<u8> {
    body.iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
}

/// Renders Go's `jsontext.SyntacticError` for a truncated body:
/// `jsontext: unexpected EOF within "/meta" after offset 8`.
fn jsontext_eof_detail(body: &[u8]) -> String {
    let pointer = eof_pointer(body);
    let mut detail = String::from("jsontext: unexpected EOF");
    if !pointer.is_empty() {
        detail.push_str(" within \"");
        detail.push_str(&pointer);
        detail.push('"');
    }
    detail.push_str(" after offset ");
    detail.push_str(&body.len().to_string());
    detail
}

/// Best-effort replay of Go's JSON pointer for the value that was being read
/// when the body ended. Only the trailing (incomplete) path segment matters:
/// completed members are popped as the scanner returns.
fn eof_pointer(body: &[u8]) -> String {
    let mut index = 0;
    match scan_json_value(body, &mut index, "") {
        Err(pointer) => pointer,
        Ok(()) => String::new(),
    }
}

/// Scans a JSON value, returning `Err(pointer)` when the input ends inside it.
fn scan_json_value(body: &[u8], index: &mut usize, path: &str) -> Result<(), String> {
    skip_json_ws(body, index);
    let Some(&byte) = body.get(*index) else {
        return Err(path.to_owned());
    };
    match byte {
        b'{' => scan_json_object(body, index, path),
        b'[' => scan_json_array(body, index, path),
        b'"' => scan_json_string(body, index, path),
        b't' => scan_json_literal(body, index, b"true", path),
        b'f' => scan_json_literal(body, index, b"false", path),
        b'n' => scan_json_literal(body, index, b"null", path),
        b'-' | b'0'..=b'9' => {
            scan_json_number(body, index);
            Ok(())
        }
        // A genuinely invalid character is not an EOF diagnostic; the caller
        // only uses this scan for the EOF branch.
        _ => Ok(()),
    }
}

fn scan_json_object(body: &[u8], index: &mut usize, path: &str) -> Result<(), String> {
    *index += 1; // '{'
    loop {
        skip_json_ws(body, index);
        if *index >= body.len() {
            return Err(path.to_owned());
        }
        match body[*index] {
            b'}' => {
                *index += 1;
                return Ok(());
            }
            b'"' => {
                let key_start = *index;
                scan_json_string(body, index, path)?;
                let key = decode_json_key(&body[key_start..*index]);
                let child = json_child_path(path, &key);
                skip_json_ws(body, index);
                if *index >= body.len() {
                    return Err(child);
                }
                if body[*index] != b':' {
                    return Ok(());
                }
                *index += 1;
                scan_json_value(body, index, &child)?;
            }
            _ => return Ok(()),
        }
        skip_json_ws(body, index);
        if *index >= body.len() {
            return Err(path.to_owned());
        }
        match body[*index] {
            b',' => {
                *index += 1;
            }
            b'}' => {
                *index += 1;
                return Ok(());
            }
            _ => return Ok(()),
        }
    }
}

fn scan_json_array(body: &[u8], index: &mut usize, path: &str) -> Result<(), String> {
    *index += 1; // '['
    let mut element = 0usize;
    loop {
        skip_json_ws(body, index);
        if *index >= body.len() {
            return Err(path.to_owned());
        }
        if body[*index] == b']' {
            *index += 1;
            return Ok(());
        }
        let child = json_child_path(path, &element.to_string());
        scan_json_value(body, index, &child)?;
        skip_json_ws(body, index);
        if *index >= body.len() {
            return Err(path.to_owned());
        }
        match body[*index] {
            b',' => {
                element += 1;
                *index += 1;
            }
            b']' => {
                *index += 1;
                return Ok(());
            }
            _ => return Ok(()),
        }
    }
}

fn scan_json_string(body: &[u8], index: &mut usize, path: &str) -> Result<(), String> {
    *index += 1; // opening quote
    while *index < body.len() {
        match body[*index] {
            b'\\' => *index += 2,
            b'"' => {
                *index += 1;
                return Ok(());
            }
            _ => *index += 1,
        }
    }
    Err(path.to_owned())
}

fn scan_json_literal(
    body: &[u8],
    index: &mut usize,
    literal: &[u8],
    path: &str,
) -> Result<(), String> {
    let remaining = &body[*index..];
    if remaining.len() >= literal.len() {
        if remaining.starts_with(literal) {
            *index += literal.len();
            return Ok(());
        }
        return Ok(());
    }
    if literal.starts_with(remaining) {
        return Err(path.to_owned());
    }
    Ok(())
}

fn scan_json_number(body: &[u8], index: &mut usize) {
    while let Some(&byte) = body.get(*index) {
        if matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
            *index += 1;
        } else {
            break;
        }
    }
}

fn skip_json_ws(body: &[u8], index: &mut usize) {
    while body
        .get(*index)
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        *index += 1;
    }
}

/// Appends a JSON object member to an RFC 6901 pointer (`~` → `~0`,
/// `/` → `~1`).
fn json_child_path(path: &str, member: &str) -> String {
    let escaped = member.replace('~', "~0").replace('/', "~1");
    if path.is_empty() {
        format!("/{escaped}")
    } else {
        format!("{path}/{escaped}")
    }
}

/// Decodes the object key slice (including its quotes) enough to build the
/// diagnostic pointer.
fn decode_json_key(raw: &[u8]) -> String {
    let inner = raw
        .strip_prefix(b"\"")
        .and_then(|rest| rest.strip_suffix(b"\""))
        .unwrap_or(raw);
    let mut out = String::with_capacity(inner.len());
    let mut iter = inner.iter().copied();
    while let Some(byte) = iter.next() {
        match byte {
            b'\\' => match iter.next() {
                Some(b'"') => out.push('"'),
                Some(b'\\') => out.push('\\'),
                Some(b'/') => out.push('/'),
                Some(b'b') => out.push('\u{8}'),
                Some(b'f') => out.push('\u{c}'),
                Some(b'n') => out.push('\n'),
                Some(b'r') => out.push('\r'),
                Some(b't') => out.push('\t'),
                Some(b'u') => {
                    let digits: String = iter.by_ref().take(4).map(char::from).collect();
                    if let Ok(code) = u32::from_str_radix(&digits, 16)
                        && let Some(ch) = char::from_u32(code)
                    {
                        out.push(ch);
                    }
                }
                Some(other) => out.push(char::from(other)),
                None => break,
            },
            byte => out.push(char::from(byte)),
        }
    }
    out
}

/// Go's `encoding/json` bind error for a JSON value that cannot be stored in
/// the `core.Settings` struct (`PATCH /api/settings` with an array/string/...).
fn settings_bind_error(value: &Value) -> String {
    let kind = match value {
        Value::Array(_) => "array",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "bool",
        Value::Object(_) => "object",
        Value::Null => "null",
    };
    format!("json: cannot unmarshal JSON {kind} into Go core.Settings")
}

/// Folds PocketBase's flat validation field paths into its nested `data`
/// envelope (`["backups", "s3", "bucket"]` →
/// `{"backups":{"s3":{"bucket":{"code":...,"message":...}}}}`).
fn nested_validation_data(errors: &[ferrobase_core::SettingsValidationError]) -> Value {
    let mut root = serde_json::Map::new();
    for error in errors {
        let mut leaf = json!({
            "code": error.code,
            "message": error.message,
        });
        if let Some(params) = &error.params
            && let Some(leaf) = leaf.as_object_mut()
        {
            leaf.insert("params".to_owned(), Value::Object(params.clone()));
        }
        insert_nested(&mut root, &error.path, leaf);
    }
    Value::Object(root)
}

/// Builds the `details` tree Go stores on the request log row: the same nesting
/// with the raw (unsentenized) validation messages as string leaves.
fn nested_raw_validation_data(errors: &[ferrobase_core::SettingsValidationError]) -> Value {
    let mut root = serde_json::Map::new();
    for error in errors {
        insert_nested(
            &mut root,
            &error.path,
            Value::String(error.raw_message.clone()),
        );
    }
    Value::Object(root)
}

fn insert_nested(root: &mut serde_json::Map<String, Value>, path: &[String], leaf: Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut node = root;
    for segment in parents {
        let entry = node
            .entry(segment.clone())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(serde_json::Map::new());
        }
        node = entry.as_object_mut().expect("object was just ensured");
    }
    node.insert(last.clone(), leaf);
}

/// Serializes settings the way PocketBase's `Settings.MarshalJSON` does:
/// sensitive values are omitted.
fn redacted(settings: &Settings) -> Value {
    let mut value = serde_json::to_value(settings).unwrap_or_else(|_| json!({}));

    if let Some(smtp) = value.get_mut("smtp").and_then(Value::as_object_mut) {
        smtp.remove("password");
    }
    for path in [("s3", "secret"), ("backups", "secret")] {
        let (parent, key) = path;
        if let Some(object) = value.get_mut(parent).and_then(Value::as_object_mut) {
            if let Some(s3) = object.get_mut("s3").and_then(Value::as_object_mut) {
                s3.remove(key);
            } else if parent == "s3" {
                object.remove(key);
            }
        }
    }

    value
}

/// Merges a PATCH document into the current settings the way Go's
/// `json.Unmarshal` into the cloned `Settings` struct does:
///
/// - unknown keys are ignored (Go drops fields without a JSON tag),
/// - `null` resets the target to its Go zero value (structs are zeroed field by
///   field, slices become `[]`, scalars become `""`/`0`/`false`),
/// - objects merge recursively, arrays and scalars replace the old value.
fn merge_json(base: &mut Value, patch: Value) {
    let Value::Object(patch_map) = patch else {
        return;
    };
    let Value::Object(base_map) = base else {
        return;
    };
    for (key, value) in patch_map {
        match base_map.get_mut(&key) {
            Some(existing) => merge_field(existing, value),
            // A field missing from the serialized base (e.g. an empty S3
            // `secret`, which is `omitempty`) is simply inserted.
            None => {
                base_map.insert(key, value);
            }
        }
    }
}

fn merge_field(base: &mut Value, patch: Value) {
    match patch {
        Value::Null => *base = zero_value(base),
        Value::Object(map) if base.is_object() => {
            let base_map = base.as_object_mut().expect("object was just checked");
            for (key, value) in map {
                match base_map.get_mut(&key) {
                    Some(existing) => merge_field(existing, value),
                    None => {
                        base_map.insert(key, value);
                    }
                }
            }
        }
        Value::Array(items) if base.is_array() => {
            let base_items = base.as_array().cloned().unwrap_or_default();
            let merged = items
                .into_iter()
                .enumerate()
                .map(|(index, item)| match item {
                    Value::Null => base_items.get(index).map_or_else(
                        // Go zeroes an out-of-range element from the element
                        // type; empty strings cover the scalar slices here.
                        || Value::String(String::new()),
                        zero_value,
                    ),
                    other => other,
                })
                .collect();
            *base = Value::Array(merged);
        }
        other => *base = other,
    }
}

/// Go's zero value for the JSON shape of `value`.
fn zero_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), zero_value(value)))
                .collect(),
        ),
        Value::Array(_) => Value::Array(Vec::new()),
        Value::String(_) => Value::String(String::new()),
        Value::Number(_) => Value::from(0),
        Value::Bool(_) => Value::from(false),
        Value::Null => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use ferrobase_auth::jwt;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn test_router() -> (axum::Router, Arc<App>, String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-settings-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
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
        let claims = jwt::auth_claims("su_test", collection.id.clone());
        let token = jwt::sign_for(
            claims,
            &format!("tokenkey_test{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();

        let app = Arc::new(app);
        (router(Arc::clone(&app)), app, token)
    }

    #[tokio::test]
    async fn guest_settings_get_is_401() {
        let (router, _app, _token) = test_router().await;
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/settings")
                    .body(Body::empty())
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
    async fn superuser_can_get_redacted_settings() {
        let (router, _app, token) = test_router().await;
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["meta"]["appName"], "Acme");
        assert!(value["smtp"].get("password").is_none());
        assert!(value["s3"].get("secret").is_none());
    }

    #[tokio::test]
    async fn patch_updates_and_persists_settings() {
        let (router, app, token) = test_router().await;
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("PATCH")
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"meta":{"appName":"Ferrobase"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(app.settings().meta.app_name, "Ferrobase");

        let loaded = Settings::load(app.db(), &app.config().settings_encryption())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.meta.app_name, "Ferrobase");
    }

    #[tokio::test]
    async fn invalid_token_is_401() {
        let (router, _app, _token) = test_router().await;
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, "not-a-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert!(
            String::from_utf8_lossy(&bytes)
                .contains("The request requires valid record authorization token.")
        );
    }

    // ---------------------------------------------------------------
    // `settings.backups.cron` validation
    // ---------------------------------------------------------------

    async fn patch_settings(router: &axum::Router, token: &str, body: &str) -> (StatusCode, Value) {
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("PATCH")
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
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

    #[tokio::test]
    async fn invalid_backup_cron_matches_go_validation_envelope() {
        let (router, app, token) = test_router().await;

        let (status, body) =
            patch_settings(&router, &token, r#"{"backups":{"cron":"invalid"}}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 400,
                "message": "An error occurred while saving the new settings.",
                "data": {
                    "backups": {
                        "cron": {
                            "code": "validation_invalid_cron",
                            "message": "Invalid cron expression - must be a valid macro or to have exactly 5 space separated segments."
                        }
                    }
                }
            })
        );

        // The failed PATCH must not change the in-memory or persisted settings.
        assert_eq!(app.settings().backups.cron, "");
        let loaded = Settings::load(app.db(), &ferrobase_core::SettingsEncryption::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.backups.cron, "");
        assert!(app.cron().get("__pbAutoBackup__").is_none());
    }

    #[tokio::test]
    async fn invalid_cron_segment_message_matches_go() {
        let (router, app, token) = test_router().await;

        // A parseable segment count but an out-of-range value uses Go's
        // segment error text (sentenized by the envelope).
        let (status, body) =
            patch_settings(&router, &token, r#"{"backups":{"cron":"99 * * * *"}}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["backups"]["cron"],
            serde_json::json!({
                "code": "validation_invalid_cron",
                "message": "Invalid segment value - must be between the min and max of the segment.",
            })
        );
        assert_eq!(app.settings().backups.cron, "");
    }

    #[tokio::test]
    async fn invalid_cron_keeps_the_existing_schedule_and_valid_cron_reactivates_it() {
        let (router, app, token) = test_router().await;

        // A valid expression registers `__pbAutoBackup__`.
        let (status, _) =
            patch_settings(&router, &token, r#"{"backups":{"cron":"*/10 * * * *"}}"#).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(app.settings().backups.cron, "*/10 * * * *");
        let job = app.cron().get("__pbAutoBackup__").expect("autobackup job");
        assert_eq!(job.expression(), "*/10 * * * *");

        // The rejected PATCH leaves both the scheduler and the snapshot alone.
        let (status, _) = patch_settings(&router, &token, r#"{"backups":{"cron":"nope"}}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(app.settings().backups.cron, "*/10 * * * *");
        let job = app.cron().get("__pbAutoBackup__").expect("autobackup job");
        assert_eq!(job.expression(), "*/10 * * * *");

        let loaded = Settings::load(app.db(), &ferrobase_core::SettingsEncryption::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.backups.cron, "*/10 * * * *");
    }

    // ---------------------------------------------------------------
    // Full `Settings.Validate` parity (Go oracle v0.42.3 fixtures)
    // ---------------------------------------------------------------

    /// PATCHes a raw body and returns `(status, body, log details)`.
    async fn patch_with_details(
        router: &axum::Router,
        token: &str,
        content_type: Option<&str>,
        body: &str,
    ) -> (StatusCode, Value, Value) {
        let mut builder = HttpRequest::builder()
            .method("PATCH")
            .uri("/api/settings")
            .header(header::AUTHORIZATION, token);
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let response = router
            .clone()
            .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap();
        let details = response
            .extensions()
            .get::<crate::error::ErrorLogData>()
            .map(|log| log.details.clone())
            .unwrap_or(Value::Null);
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value, details)
    }

    fn save_envelope(data: Value) -> Value {
        serde_json::json!({
            "status": 400,
            "message": "An error occurred while saving the new settings.",
            "data": data,
        })
    }

    #[tokio::test]
    async fn invalid_superuser_ip_is_rejected_before_it_can_lock_out_superusers() {
        let (router, app, token) = test_router().await;

        let (status, body, details) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"superuserIPs":["bad"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            save_envelope(serde_json::json!({
                "superuserIPs": {
                    "0": {
                        "code": "validation_invlaid_ip_or_subnet",
                        "message": "Invalid IP or CIDR subnet.",
                    }
                }
            }))
        );
        // The raw log detail is Go's unsentenized message.
        assert_eq!(
            details,
            serde_json::json!({"superuserIPs": {"0": "invalid IP or CIDR subnet"}})
        );

        // Neither the in-memory snapshot nor the persisted row changed.
        assert!(app.settings().superuser_ips.is_empty());
        let loaded = Settings::load(app.db(), &ferrobase_core::SettingsEncryption::default())
            .await
            .unwrap()
            .unwrap();
        assert!(loaded.superuser_ips.is_empty());

        // The next superuser request is still authorized (no 403 lockout).
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn meta_validation_envelope_matches_go() {
        let (router, _app, token) = test_router().await;

        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"meta":{"appName":"","appURL":"foo/bar","accentColor":"red","senderName":"","senderAddress":"nope"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            save_envelope(serde_json::json!({
                "meta": {
                    "accentColor": {
                        "code": "validation_length_invalid",
                        "message": "The length must be exactly 7.",
                        "params": {"min": 7, "max": 7},
                    },
                    "appName": {
                        "code": "validation_required",
                        "message": "Cannot be blank.",
                    },
                    "appURL": {
                        "code": "validation_is_url",
                        "message": "Must be a valid URL.",
                    },
                    "senderName": {
                        "code": "validation_required",
                        "message": "Cannot be blank.",
                    },
                    "senderAddress": {
                        "code": "validation_is_email",
                        "message": "Must be a valid email address.",
                    }
                }
            }))
        );

        // A valid PATCH accepted by the oracle (`accentColor` is blank-tolerant,
        // `appURL` may be a bare host) is still accepted.
        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"meta":{"appName":"Acme","appURL":"example.com","accentColor":"","senderName":"Support","senderAddress":"support@example.com"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["meta"]["appURL"], "example.com");
    }

    #[tokio::test]
    async fn logs_validation_envelope_matches_go() {
        let (router, _app, token) = test_router().await;

        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"logs":{"maxDays":-1,"maxDataSize":-1,"minLevel":9007199254740992}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            save_envelope(serde_json::json!({
                "logs": {
                    "maxDataSize": {
                        "code": "validation_min_greater_equal_than_required",
                        "message": "Must be no less than 0.",
                        "params": {"threshold": 0},
                    },
                    "maxDays": {
                        "code": "validation_min_greater_equal_than_required",
                        "message": "Must be no less than 0.",
                        "params": {"threshold": 0},
                    },
                    "minLevel": {
                        "code": "validation_max_less_equal_than_required",
                        "message": "Must be no greater than 9007199254740991.",
                        "params": {"threshold": 9007199254740991_i64},
                    }
                }
            }))
        );
    }

    #[tokio::test]
    async fn smtp_validation_envelope_matches_go() {
        let (router, _app, token) = test_router().await;

        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"smtp":{"enabled":true,"host":"","port":0,"authMethod":"CRAM-MD5","localName":"bad host"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            save_envelope(serde_json::json!({
                "smtp": {
                    "host": {"code": "validation_required", "message": "Cannot be blank."},
                    "port": {"code": "validation_required", "message": "Cannot be blank."},
                    "authMethod": {"code": "validation_in_invalid", "message": "Must be a valid value."},
                    "localName": {"code": "validation_is_host", "message": "Must be a valid IP address or DNS name."},
                }
            }))
        );

        // Go stores the port as a plain `int`: 70000 is accepted while
        // disabled, and a negative port fails Min(0).
        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"smtp":{"port":70000}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["smtp"]["port"], 70000);

        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"smtp":{"port":-1}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["smtp"]["port"],
            serde_json::json!({
                "code": "validation_min_greater_equal_than_required",
                "message": "Must be no less than 0.",
                "params": {"threshold": 0},
            })
        );
    }

    #[tokio::test]
    async fn batch_validation_envelope_matches_go() {
        let (router, _app, token) = test_router().await;

        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"batch":{"enabled":true,"maxRequests":0,"timeout":0,"maxBodySize":-1}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            save_envelope(serde_json::json!({
                "batch": {
                    "maxRequests": {"code": "validation_required", "message": "Cannot be blank."},
                    "timeout": {"code": "validation_required", "message": "Cannot be blank."},
                    "maxBodySize": {
                        "code": "validation_min_greater_equal_than_required",
                        "message": "Must be no less than 0.",
                        "params": {"threshold": 0},
                    }
                }
            }))
        );
    }

    #[tokio::test]
    async fn rate_limits_validation_envelope_matches_go() {
        let (router, _app, token) = test_router().await;

        // Duplicate labels conflict; Go reports the offending index.
        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"rateLimits":{"rules":[{"label":"/api/","duration":1,"maxRequests":1},{"label":"/api/","duration":2,"maxRequests":2}]}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["rateLimits"]["rules"]["1"]["label"],
            serde_json::json!({
                "code": "validation_conflicting_rate_limit_rule",
                "message": "Rate limit rule configuration with label /api/ already exists or conflicts with another rule.",
                "params": {"label": "/api/"},
            })
        );

        // Per-rule field errors plus excluded IP validation.
        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"rateLimits":{"rules":[{"label":"bad label!","duration":0,"maxRequests":0,"audience":"bad"}],"excludedIPs":["bad"]}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["rateLimits"]["rules"]["0"],
            serde_json::json!({
                "label": {"code": "validation_match_invalid", "message": "Must be in a valid format."},
                "duration": {"code": "validation_required", "message": "Cannot be blank."},
                "maxRequests": {"code": "validation_required", "message": "Cannot be blank."},
                "audience": {"code": "validation_in_invalid", "message": "Must be a valid value."},
            })
        );
        assert_eq!(
            body["data"]["rateLimits"]["excludedIPs"]["0"],
            serde_json::json!({
                "code": "validation_invlaid_ip_or_subnet",
                "message": "Invalid IP or CIDR subnet.",
            })
        );
    }

    #[tokio::test]
    async fn null_fields_reset_to_go_zero_values() {
        let (router, app, token) = test_router().await;

        // `{"meta":null}` zeroes the whole struct, so its required fields fail.
        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"meta":null}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let meta = &body["data"]["meta"];
        for field in ["appName", "appURL", "senderName", "senderAddress"] {
            assert_eq!(
                meta[field]["code"], "validation_required",
                "meta.{field}: {body}"
            );
        }
        assert!(meta.get("accentColor").is_none(), "blank color is valid");

        // `{"smtp":null}` zeroes the struct (port 0, blank host) and is valid
        // while disabled, matching the oracle.
        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"smtp":null}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["smtp"]["port"], 0);
        assert_eq!(body["smtp"]["host"], "");
        assert_eq!(app.settings().smtp.port, 0);

        // A `null` array is normalised to `[]` (Go's nil slice).
        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"superuserIPs":null,"rateLimits":{"excludedIPs":null}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["superuserIPs"], serde_json::json!([]));
        assert_eq!(body["rateLimits"]["excludedIPs"], serde_json::json!([]));

        // `[null]` becomes `[""]`, which fails Required at index 0.
        let (status, body, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"superuserIPs":[null]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["superuserIPs"]["0"]["code"],
            "validation_required"
        );
    }

    #[tokio::test]
    async fn request_body_handling_matches_go() {
        let (router, _app, token) = test_router().await;

        // Empty body (any content type) is a no-op save.
        for content_type in [Some("application/json"), Some("text/plain"), None] {
            let (status, body, _) = patch_with_details(&router, &token, content_type, "").await;
            assert_eq!(status, StatusCode::OK, "{content_type:?}: {body}");
            assert_eq!(body["meta"]["appName"], "Acme");
        }

        // `{}` is a no-op too.
        let (status, _, _) =
            patch_with_details(&router, &token, Some("application/json"), "{}").await;
        assert_eq!(status, StatusCode::OK);

        // Non-JSON content type with a body -> generic loading error. Go's binder
        // logs the raw `Unsupported Content-Type.` detail.
        for content_type in [Some("text/plain"), None] {
            let (status, body, details) =
                patch_with_details(&router, &token, content_type, r#"{"meta":{"appName":"X"}}"#)
                    .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body,
                serde_json::json!({
                    "status": 400,
                    "message": "An error occurred while loading the submitted data.",
                    "data": {},
                })
            );
            assert_eq!(details, serde_json::json!("Unsupported Content-Type."));
        }

        // Malformed JSON and non-object documents fail with the same envelope.
        // Go logs its JSON binder's raw type error for arrays/scalars.
        for (body, detail) in [
            (
                "[]",
                "json: cannot unmarshal JSON array into Go core.Settings",
            ),
            (
                "\"text\"",
                "json: cannot unmarshal JSON string into Go core.Settings",
            ),
            (
                "42",
                "json: cannot unmarshal JSON number into Go core.Settings",
            ),
        ] {
            let (status, value, details) =
                patch_with_details(&router, &token, Some("application/json"), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {value}");
            assert_eq!(
                value["message"],
                "An error occurred while loading the submitted data."
            );
            assert_eq!(details, serde_json::json!(detail), "{body}");
        }

        // Truncated JSON keeps the generic envelope but logs the Go json/v2
        // `jsontext` diagnostic, including its JSON pointer and byte offset.
        for (payload, detail) in [
            (
                r#"{"meta":"#,
                r#"jsontext: unexpected EOF within "/meta" after offset 8"#,
            ),
            ("{", "jsontext: unexpected EOF after offset 1"),
            (
                r#"{"meta":{"appName":"#,
                r#"jsontext: unexpected EOF within "/meta/appName" after offset 19"#,
            ),
            (
                "[",
                "json: cannot unmarshal JSON array into Go core.Settings",
            ),
        ] {
            let (status, value, details) =
                patch_with_details(&router, &token, Some("application/json"), payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}: {value}");
            assert_eq!(
                details,
                serde_json::json!(detail),
                "raw jsontext detail for {payload}"
            );
        }

        // Syntax errors that the oracle audit did not capture keep the generic
        // contract without inventing a diagnostic.
        let (status, value, details) =
            patch_with_details(&router, &token, Some("application/json"), "{not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(details, Value::Null);

        // A JSON `null` body makes Go panic inside `App.Save(nil)`; the router
        // recovery answers a generic 500 and logs the panic prefix.
        let (status, body, details) =
            patch_with_details(&router, &token, Some("application/json"), "null").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 500,
                "message": "Something went wrong while processing your request.",
                "data": {},
            })
        );
        assert_eq!(
            details,
            serde_json::json!(
                "[PANIC RECOVER] runtime error: invalid memory address or nil pointer dereference"
            )
        );
    }

    #[tokio::test]
    async fn validation_failure_does_not_persist_any_field() {
        let (router, app, token) = test_router().await;

        // `meta.appName` is valid but `logs.maxDays` is not: nothing is saved.
        let (status, _, _) = patch_with_details(
            &router,
            &token,
            Some("application/json"),
            r#"{"meta":{"appName":"Changed"},"logs":{"maxDays":-1}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(app.settings().meta.app_name, "Acme");
        assert_eq!(app.settings().logs.max_days, 5);

        let loaded = Settings::load(app.db(), &ferrobase_core::SettingsEncryption::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.meta.app_name, "Acme");
        assert_eq!(loaded.logs.max_days, 5);
    }
}
