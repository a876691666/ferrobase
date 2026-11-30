//! `POST /api/batch` — PocketBase's transactional batch endpoint.
//!
//! Mirrors `apis/batch.go` (PocketBase v0.42.3):
//!
//! - the route itself has **no** auth middleware, so guests may call it; the
//!   individual record handlers enforce the collection rules against the base
//!   request auth state;
//! - only record CRUD actions are accepted
//!   (`POST`/`PUT` `.../records`, `PATCH`/`DELETE` `.../records/{id}`);
//! - the items run sequentially inside one database transaction; the first
//!   failure rolls the whole batch back and is reported under
//!   `data.requests.<index>.response`;
//! - a successful batch returns `200` with an array of
//!   `{"status": <code>, "body": <json>}` objects.
//!
//! Supported request encoding is JSON (`application/json`). PocketBase also
//! accepts `multipart/form-data` with `@jsonPayload` plus `requests.N.file`
//! parts for per-item file uploads; that is outside this milestone's subset
//! (see the module tests and the lane report).

use std::collections::BTreeMap;
use std::error::Error as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::auth::AuthContext;
use crate::error::ApiError;
use crate::records;

/// Fallback batch body limit (~128MB), matching `BatchConfig.MaxBodySize`.
const DEFAULT_MAX_BODY_SIZE: usize = 128 << 20;
/// Fallback transaction timeout, matching `apis/batch.go`.
const DEFAULT_TIMEOUT_SECS: u64 = 3;
/// Maximum accepted `url` length (`InternalRequest.Validate`).
const MAX_URL_LENGTH: usize = 2000;
/// Same message/status as `ErrRequestEntityTooLarge` after `Sentenize`.
const ENTITY_TOO_LARGE_MESSAGE: &str = "Request entity too large.";
const READ_BODY_ERROR_MESSAGE: &str = "Failed to read the submitted batch data.";
const INVALID_BATCH_MESSAGE: &str = "Invalid batch request data.";
const BATCH_FAILED_MESSAGE: &str = "Batch transaction failed.";
const BATCH_ITEM_FAILED_CODE: &str = "batch_request_failed";
const BATCH_ITEM_FAILED_MESSAGE: &str = "Batch request failed.";
const GENERIC_ERROR_MESSAGE: &str = "Something went wrong while processing your request.";

/// Dispatches `POST /api/batch` and PocketBase's 404 for other verbs.
pub(crate) async fn dispatch(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::POST => batch(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        // PocketBase's router reports a missing GET route as a missing file.
        Method::GET | Method::HEAD => ApiError::file_not_found().into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BatchForm {
    requests: Option<Vec<BatchRequest>>,
}

/// One `core.InternalRequest` item.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BatchRequest {
    method: Option<String>,
    url: Option<String>,
    body: Option<Map<String, Value>>,
    headers: Option<BTreeMap<String, String>>,
}

/// The concrete record action selected for an item.
#[derive(Debug)]
enum Target {
    Create {
        collection: String,
        query: String,
    },
    Update {
        collection: String,
        id: String,
        query: String,
    },
    Delete {
        collection: String,
        id: String,
        query: String,
    },
}

impl Target {
    fn uri(&self) -> String {
        match self {
            Self::Create { collection, query } => {
                format!("/api/collections/{collection}/records{query}")
            }
            Self::Update {
                collection,
                id,
                query,
            }
            | Self::Delete {
                collection,
                id,
                query,
            } => format!("/api/collections/{collection}/records/{id}{query}"),
        }
    }
}

async fn batch(State(app): State<Arc<App>>, request: Request) -> Response {
    let settings = app.settings();
    let config = &settings.batch;
    if !config.enabled || config.max_requests == 0 {
        return ApiError::forbidden("Batch requests are not allowed.").into_response();
    }

    let max_requests = config.max_requests as usize;
    let max_body_size = if config.max_body_size <= 0 {
        DEFAULT_MAX_BODY_SIZE
    } else {
        usize::try_from(config.max_body_size).unwrap_or(DEFAULT_MAX_BODY_SIZE)
    };
    let timeout_secs = if config.timeout <= 0 {
        DEFAULT_TIMEOUT_SECS
    } else {
        config.timeout as u64
    };

    let (parts, body) = request.into_parts();

    // `applyBodyLimit` optimistically rejects on the declared content length and
    // otherwise enforces the limit while reading.
    if let Some(length) = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        && length > max_body_size as u64
    {
        return entity_too_large();
    }

    let bytes = match to_bytes(body, max_body_size).await {
        Ok(bytes) => bytes,
        Err(error) => {
            if error
                .source()
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
            {
                return entity_too_large();
            }
            return read_body_error();
        }
    };

    let form: BatchForm = if bytes.is_empty() {
        // `BindBody` returns early for `ContentLength == 0`; the empty form is
        // then rejected by the `Required` validation below.
        BatchForm::default()
    } else {
        let content_type = parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !content_type.starts_with("application/json") {
            // PocketBase additionally accepts form/multipart bodies; the JSON
            // subset is the supported one here and other encodings fail the
            // same way as an unsupported content type in Go
            // (`ErrUnsupportedContentType`).
            return read_body_error();
        }

        match serde_json::from_slice(&bytes) {
            Ok(form) => form,
            Err(_) => return read_body_error(),
        }
    };
    let requests = match validate_requests(form, max_requests) {
        Ok(requests) => requests,
        Err(error) => return error.into_response(),
    };

    let auth = parts.extensions.get::<AuthContext>().cloned();
    let base_headers = parts.headers.clone();

    let transaction = match app.db().begin_transaction_scope().await {
        Ok(transaction) => transaction,
        Err(error) => {
            tracing::warn!(%error, "failed to start batch transaction");
            return ApiError::bad_request(BATCH_FAILED_MESSAGE).into_response();
        }
    };

    let processed = transaction.run(process(&app, auth, &base_headers, &requests));
    let outcome = tokio::time::timeout(Duration::from_secs(timeout_secs), processed).await;

    match outcome {
        Ok(Ok(results)) => match transaction.commit() {
            Ok(()) => Json(Value::Array(results)).into_response(),
            Err(error) => {
                tracing::warn!(%error, "failed to commit batch transaction");
                ApiError::bad_request(BATCH_FAILED_MESSAGE).into_response()
            }
        },
        Ok(Err(failure)) => {
            if let Err(error) = transaction.rollback() {
                tracing::warn!(%error, "failed to roll back batch transaction");
            }
            failure.into_response()
        }
        Err(_elapsed) => {
            if let Err(error) = transaction.rollback() {
                tracing::warn!(%error, "failed to roll back timed out batch transaction");
            }
            ApiError::bad_request(BATCH_FAILED_MESSAGE).into_response()
        }
    }
}

fn entity_too_large() -> Response {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        ENTITY_TOO_LARGE_MESSAGE,
        json!({}),
    )
    .into_response()
}

fn read_body_error() -> Response {
    ApiError::bad_request(READ_BODY_ERROR_MESSAGE).into_response()
}

fn required_item() -> Value {
    json!({"code": "validation_required", "message": "Cannot be blank."})
}

/// Reproduces `batchRequestsForm.validate()`: the slice is `Required` and its
/// length is capped, then every element is validated through its own
/// `Validate()` method (error paths keyed by index).
fn validate_requests(form: BatchForm, max_requests: usize) -> Result<Vec<BatchRequest>, ApiError> {
    let Some(requests) = form.requests else {
        return Err(invalid_batch(json!({
            "requests": required_item(),
        })));
    };
    if requests.is_empty() {
        return Err(invalid_batch(json!({
            "requests": required_item(),
        })));
    }
    if requests.len() > max_requests {
        return Err(invalid_batch(json!({
            "requests": {
                "code": "validation_length_too_long",
                "message": format!("The length must be no more than {max_requests}."),
                "params": {"max": max_requests, "min": 0},
            },
        })));
    }

    let mut item_errors = Map::new();
    for (index, item) in requests.iter().enumerate() {
        let mut field_errors = Map::new();

        let method = item.method.as_deref().unwrap_or_default();
        if method.is_empty() {
            field_errors.insert("method".to_owned(), required_item());
        } else if !matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
            field_errors.insert(
                "method".to_owned(),
                json!({"code": "validation_in_invalid", "message": "Must be a valid value."}),
            );
        }

        let url = item.url.as_deref().unwrap_or_default();
        if url.is_empty() {
            field_errors.insert("url".to_owned(), required_item());
        } else if url.len() > MAX_URL_LENGTH {
            field_errors.insert(
                "url".to_owned(),
                json!({
                    "code": "validation_length_too_long",
                    "message": "The length must be no more than 2000.",
                    "params": {"max": 2000, "min": 0},
                }),
            );
        }

        if !field_errors.is_empty() {
            item_errors.insert(index.to_string(), Value::Object(field_errors));
        }
    }

    if item_errors.is_empty() {
        return Ok(requests);
    }
    Err(invalid_batch(json!({ "requests": item_errors })))
}

fn invalid_batch(data: Value) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, INVALID_BATCH_MESSAGE, data)
}

/// Reports the first failing item, matching `BatchResponseError`.
struct Failure {
    index: usize,
    response: Value,
}

impl Failure {
    fn unknown_action(index: usize) -> Self {
        Self {
            index,
            response: json!({
                "status": StatusCode::BAD_REQUEST.as_u16(),
                "message": GENERIC_ERROR_MESSAGE,
                "data": {},
            }),
        }
    }

    fn missing_collection(index: usize) -> Self {
        Self {
            index,
            response: json!({
                "status": StatusCode::NOT_FOUND.as_u16(),
                "message": "Missing collection context.",
                "data": {},
            }),
        }
    }

    fn from_response(index: usize, status: StatusCode, body: Value) -> Self {
        let response = match &body {
            Value::Object(object)
                if object.contains_key("status") && object.contains_key("message") =>
            {
                body
            }
            _ => json!({
                "status": status.as_u16(),
                "message": GENERIC_ERROR_MESSAGE,
                "data": {},
            }),
        };
        Self { index, response }
    }

    fn body(&self) -> Value {
        let mut requests = Map::new();
        requests.insert(
            self.index.to_string(),
            json!({
                "code": BATCH_ITEM_FAILED_CODE,
                "message": BATCH_ITEM_FAILED_MESSAGE,
                "response": self.response,
            }),
        );
        json!({
            "status": StatusCode::BAD_REQUEST.as_u16(),
            "message": BATCH_FAILED_MESSAGE,
            "data": { "requests": Value::Object(requests) },
        })
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, Json(self.body())).into_response()
    }
}

async fn process(
    app: &Arc<App>,
    auth: Option<AuthContext>,
    base_headers: &HeaderMap,
    requests: &[BatchRequest],
) -> Result<Vec<Value>, Failure> {
    let mut results = Vec::with_capacity(requests.len());

    for (index, item) in requests.iter().enumerate() {
        let target = match resolve_target(app, item).await {
            Ok(target) => target,
            Err(ResolveFailure::UnknownAction) => return Err(Failure::unknown_action(index)),
            Err(ResolveFailure::MissingCollection) => {
                return Err(Failure::missing_collection(index));
            }
        };

        let headers = item_headers(base_headers, item);
        let empty = Map::new();
        let payload = item.body.as_ref().unwrap_or(&empty);
        let payload = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());

        let mut parts = Request::new(()).into_parts().0;
        // PocketBase normalizes the upsert item to PATCH/POST before invoking
        // the record handler.
        parts.method = match target {
            Target::Create { .. } => Method::POST,
            Target::Update { .. } => Method::PATCH,
            Target::Delete { .. } => Method::DELETE,
        };
        parts.uri = match target.uri().parse::<Uri>() {
            Ok(uri) => uri,
            Err(_) => return Err(Failure::unknown_action(index)),
        };
        parts.headers = headers;
        if let Some(auth) = auth.clone() {
            parts.extensions.insert(auth);
        }
        let request = Request::from_parts(parts, Body::from(payload));

        let response = match target {
            Target::Create { collection, .. } => {
                records::root(State(Arc::clone(app)), Path(collection), request).await
            }
            Target::Update { collection, id, .. } | Target::Delete { collection, id, .. } => {
                records::item(State(Arc::clone(app)), Path((collection, id)), request).await
            }
        };

        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };

        if status.is_client_error() || status.is_server_error() {
            return Err(Failure::from_response(index, status, body));
        }

        let mut result = Map::new();
        result.insert("body".to_owned(), body);
        result.insert("status".to_owned(), json!(status.as_u16()));
        results.push(Value::Object(result));
    }

    Ok(results)
}

/// Why an item could not be mapped to a record action.
enum ResolveFailure {
    /// No supported action matches the method/url pair.
    UnknownAction,
    /// The action shape is valid but the collection does not exist.
    ///
    /// PocketBase's batch handlers resolve the collection themselves and
    /// report `Missing collection context.` (unlike the REST routes, whose
    /// body-limit middleware reports `Missing or invalid collection context.`).
    MissingCollection,
}

enum ActionShape {
    Create,
    Upsert,
    Update { id: String },
    Delete { id: String },
}

/// Selects the item action; `PUT .../records` upserts after probing the
/// submitted `body.id` (PocketBase `FindRecordById`).
async fn resolve_target(app: &App, item: &BatchRequest) -> Result<Target, ResolveFailure> {
    let method = item.method.as_deref().unwrap_or_default();
    let url = item.url.as_deref().unwrap_or_default();

    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path, format!("?{query}")),
        None => (url, String::new()),
    };
    let rest = path
        .strip_prefix("/api/collections/")
        .ok_or(ResolveFailure::UnknownAction)?;
    let (collection, tail) = rest.split_once('/').ok_or(ResolveFailure::UnknownAction)?;
    if collection.is_empty() || collection.contains('?') {
        return Err(ResolveFailure::UnknownAction);
    }

    let shape = match method {
        "POST" if tail == "records" => ActionShape::Create,
        "PUT" if tail == "records" => ActionShape::Upsert,
        "PATCH" | "DELETE" => {
            let id = tail
                .strip_prefix("records/")
                .ok_or(ResolveFailure::UnknownAction)?;
            if id.is_empty() || id.contains('/') || id.contains('?') {
                return Err(ResolveFailure::UnknownAction);
            }
            if method == "PATCH" {
                ActionShape::Update { id: id.to_owned() }
            } else {
                ActionShape::Delete { id: id.to_owned() }
            }
        }
        _ => return Err(ResolveFailure::UnknownAction),
    };

    let Some(schema) = app.collection(collection) else {
        return Err(ResolveFailure::MissingCollection);
    };

    match shape {
        ActionShape::Create => Ok(Target::Create {
            collection: collection.to_owned(),
            query,
        }),
        ActionShape::Update { id } => Ok(Target::Update {
            collection: collection.to_owned(),
            id,
            query,
        }),
        ActionShape::Delete { id } => Ok(Target::Delete {
            collection: collection.to_owned(),
            id,
            query,
        }),
        ActionShape::Upsert => {
            let id = item
                .body
                .as_ref()
                .and_then(|body| body.get("id"))
                .map(value_to_string)
                .unwrap_or_default();

            if !id.is_empty() && records::record_exists(app, &schema, &id).await {
                return Ok(Target::Update {
                    collection: collection.to_owned(),
                    id,
                    query,
                });
            }

            Ok(Target::Create {
                collection: collection.to_owned(),
                query,
            })
        }
    }
}

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        // `spf13/cast.ToString` formats floats without a trailing `.0`.
        Value::Number(value) => value
            .as_i64()
            .map(|value| value.to_string())
            .or_else(|| value.as_f64().map(|value| value.to_string()))
            .unwrap_or_default(),
        Value::Bool(value) => value.to_string(),
        _ => String::new(),
    }
}

/// Clones the base headers and applies the item headers (authorization is
/// ignored: auth state always comes from the base request).
fn item_headers(base: &HeaderMap, item: &BatchRequest) -> HeaderMap {
    let mut headers = base.clone();
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::TRANSFER_ENCODING);
    headers.remove(header::CONTENT_TYPE);

    if let Some(overrides) = &item.headers {
        for (name, value) in overrides {
            if name.eq_ignore_ascii_case("authorization") {
                continue;
            }
            let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) else {
                continue;
            };
            headers.insert(name, value);
        }
    }

    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers
}
#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use ferrobase_auth::jwt;
    use ferrobase_schema::{Collection, Field};
    use http_body_util::BodyExt;
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TestServer {
        app: Arc<App>,
        router: axum::Router,
    }

    fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let id = next_id();
        std::env::temp_dir().join(format!(
            "ferrobase-api-batch-{name}-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    async fn create_collection(app: &App, name: &str, public: bool) {
        let mut collection = Collection::new_base(name);
        collection.add_field(Field::text("title").with_required(true));
        if public {
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.create_rule = Some(String::new());
            collection.update_rule = Some(String::new());
            collection.delete_rule = Some(String::new());
        }
        app.save_collection(&mut collection, None)
            .await
            .expect("save collection");
    }

    async fn test_server() -> TestServer {
        let dir = temp_dir("server");
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");

        create_collection(&app, "batch_public", true).await;
        create_collection(&app, "batch_private", false).await;

        let mut settings = (*app.settings()).clone();
        settings.batch.enabled = true;
        settings.batch.max_requests = 50;
        app.save_settings(settings).await.expect("enable batch");

        let app = Arc::new(app);
        let router = crate::router::router(Arc::clone(&app));
        TestServer { app, router }
    }

    async fn set_batch_settings(
        server: &TestServer,
        f: impl FnOnce(&mut ferrobase_core::settings::BatchConfig),
    ) {
        let mut settings = (*server.app.settings()).clone();
        f(&mut settings.batch);
        server
            .app
            .save_settings(settings)
            .await
            .expect("save batch settings");
    }

    async fn superuser_token(app: &App) -> String {
        const TOKEN_KEY: &str = "batchtokenkey";
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_batch', '', ?1, 'su_batch@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [TOKEN_KEY],
                )?;
                Ok(())
            })
            .await
            .expect("seed superuser");

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_batch", collection.id.clone());
        jwt::sign_for(
            claims,
            &format!("{TOKEN_KEY}{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign superuser token")
    }

    async fn seed_record(app: &App, collection: &str, id: &str, title: &str) {
        let sql = format!("INSERT INTO {collection} (`id`, `title`) VALUES (?1, ?2)");
        let id = id.to_owned();
        let title = title.to_owned();
        app.db()
            .with_write(move |conn| conn.execute(&sql, [id, title]))
            .await
            .expect("seed record");
    }

    async fn count_records(app: &App, collection: &str, title: Option<&str>) -> i64 {
        let sql = match title {
            Some(_) => format!("SELECT COUNT(*) FROM {collection} WHERE title = ?1"),
            None => format!("SELECT COUNT(*) FROM {collection}"),
        };
        let title = title.map(str::to_owned);
        app.db()
            .with_conn(move |conn| match title {
                Some(title) => conn.query_row(&sql, [title], |row| row.get(0)),
                None => conn.query_row(&sql, [], |row| row.get(0)),
            })
            .await
            .expect("count records")
    }

    async fn post_batch(
        server: &TestServer,
        body: Value,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        send_batch(server, Method::POST, body.to_string(), token).await
    }

    async fn send_batch(
        server: &TestServer,
        method: Method,
        body: String,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder()
            .method(method)
            .uri("/api/batch")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
        let response = server
            .router
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .expect("batch request");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    fn create_request(collection: &str, title: &str) -> Value {
        json!({
            "method": "POST",
            "url": format!("/api/collections/{collection}/records"),
            "body": {"title": title},
        })
    }

    #[tokio::test]
    async fn disabled_returns_forbidden() {
        let server = test_server().await;
        set_batch_settings(&server, |batch| batch.enabled = false).await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_public", "x")]}),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body,
            json!({"status": 403, "message": "Batch requests are not allowed.", "data": {}})
        );
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn max_requests_exceeded() {
        let server = test_server().await;
        set_batch_settings(&server, |batch| batch.max_requests = 2).await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    create_request("batch_public", "a"),
                    create_request("batch_public", "b"),
                    create_request("batch_public", "c"),
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        assert_eq!(
            body["data"]["requests"]["code"],
            "validation_length_too_long"
        );
        assert_eq!(
            body["data"]["requests"]["message"],
            "The length must be no more than 2."
        );
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn empty_requests_is_validation_error() {
        let server = test_server().await;

        let (status, body) = post_batch(&server, json!({"requests": []}), None).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        assert_eq!(body["data"]["requests"]["code"], "validation_required");
        assert_eq!(body["data"]["requests"]["message"], "Cannot be blank.");
    }

    #[tokio::test]
    async fn invalid_items_report_indexed_field_errors() {
        let server = test_server().await;
        let long_url = format!("/api/collections/batch_public/records/{}", "a".repeat(2001));

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    {},
                    {"method": "GET", "url": "/valid"},
                    {"method": "invalid", "url": "/valid"},
                    {"method": "POST", "url": long_url},
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid batch request data.");
        let requests = &body["data"]["requests"];
        assert_eq!(requests["0"]["method"]["code"], "validation_required");
        assert_eq!(requests["0"]["url"]["code"], "validation_required");
        assert!(requests.get("1").is_none());
        assert_eq!(requests["2"]["method"]["code"], "validation_in_invalid");
        assert_eq!(requests["3"]["url"]["code"], "validation_length_too_long");
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn successful_multi_item_batch() {
        let server = test_server().await;
        seed_record(&server.app, "batch_public", "seedupdate00001", "before").await;
        seed_record(&server.app, "batch_public", "seeddelete00001", "delete-me").await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    create_request("batch_public", "batch1"),
                    create_request("batch_public", "batch2"),
                    {
                        "method": "PATCH",
                        "url": "/api/collections/batch_public/records/seedupdate00001",
                        "body": {"title": "batch3"}
                    },
                    {
                        "method": "DELETE",
                        "url": "/api/collections/batch_public/records/seeddelete00001"
                    }
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body.as_array().expect("array");
        assert_eq!(results.len(), 4);
        assert_eq!(results[0]["status"], 200);
        assert_eq!(results[0]["body"]["title"], "batch1");
        assert_eq!(results[1]["status"], 200);
        assert_eq!(results[1]["body"]["title"], "batch2");
        assert_eq!(results[2]["status"], 200);
        assert_eq!(results[2]["body"]["title"], "batch3");
        assert_eq!(results[3]["status"], 204);
        assert_eq!(results[3]["body"], Value::Null);

        assert_eq!(
            count_records(&server.app, "batch_public", Some("batch1")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("batch2")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("batch3")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("before")).await,
            0
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("delete-me")).await,
            0
        );
    }

    #[tokio::test]
    async fn failing_item_rolls_back_whole_batch() {
        let server = test_server().await;
        seed_record(&server.app, "batch_public", "rollback0000001", "keep-me").await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    create_request("batch_public", "should_rollback"),
                    {
                        "method": "DELETE",
                        "url": "/api/collections/batch_public/records/rollback0000001"
                    },
                    create_request("batch_public", ""),
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Batch transaction failed.");
        assert!(body["data"]["requests"].get("0").is_none());
        assert!(body["data"]["requests"].get("1").is_none());
        assert_eq!(
            body["data"]["requests"]["2"]["code"],
            "batch_request_failed"
        );
        assert_eq!(
            body["data"]["requests"]["2"]["message"],
            "Batch request failed."
        );
        let inner = &body["data"]["requests"]["2"]["response"];
        assert_eq!(inner["status"], 400);
        assert_eq!(inner["message"], "Failed to create record.");
        assert_eq!(inner["data"]["title"]["code"], "validation_required");

        assert_eq!(
            count_records(&server.app, "batch_public", Some("should_rollback")).await,
            0
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("keep-me")).await,
            1
        );
    }

    #[tokio::test]
    async fn unknown_action_is_a_failed_item() {
        let server = test_server().await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    {"method": "GET", "url": "/api/health"},
                    {"method": "POST", "url": "/api/batch"},
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Batch transaction failed.");
        assert_eq!(
            body["data"]["requests"]["0"]["response"]["message"],
            "Something went wrong while processing your request."
        );
        assert_eq!(body["data"]["requests"]["0"]["response"]["data"], json!({}));
        assert!(body["data"]["requests"].get("1").is_none());
    }

    #[tokio::test]
    async fn guest_is_forbidden_on_private_collection() {
        let server = test_server().await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_private", "guest")]}),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"]["requests"]["0"]["response"]["status"], 403);
        assert_eq!(
            body["data"]["requests"]["0"]["response"]["message"],
            "Only superusers can perform this action."
        );
        assert_eq!(count_records(&server.app, "batch_private", None).await, 0);
    }

    #[tokio::test]
    async fn item_authorization_header_is_ignored() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;

        let mut request = create_request("batch_private", "guest-with-item-token");
        request["headers"] = json!({"Authorization": token});

        let (status, body) = post_batch(&server, json!({"requests": [request]}), None).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"]["requests"]["0"]["response"]["status"], 403);
        assert_eq!(count_records(&server.app, "batch_private", None).await, 0);
    }

    #[tokio::test]
    async fn superuser_can_write_private_collection() {
        let server = test_server().await;
        let token = superuser_token(&server.app).await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_private", "superuser")]}),
            Some(&token),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["status"], 200);
        assert_eq!(body[0]["body"]["title"], "superuser");
        assert_eq!(
            count_records(&server.app, "batch_private", Some("superuser")).await,
            1
        );
    }

    #[tokio::test]
    async fn put_upserts_create_then_update() {
        let server = test_server().await;
        seed_record(&server.app, "batch_public", "upsertseed00001", "before").await;

        let (status, body) = post_batch(
            &server,
            json!({
                "requests": [
                    {
                        "method": "PUT",
                        "url": "/api/collections/batch_public/records",
                        "body": {"id": "upsertseed00001", "title": "after"}
                    },
                    {
                        "method": "PUT",
                        "url": "/api/collections/batch_public/records?fields=*",
                        "body": {"title": "created-via-upsert"}
                    }
                ]
            }),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["body"]["id"], "upsertseed00001");
        assert_eq!(body[0]["body"]["title"], "after");
        assert_eq!(body[1]["status"], 200);
        assert_eq!(body[1]["body"]["title"], "created-via-upsert");
        assert_eq!(
            count_records(&server.app, "batch_public", Some("after")).await,
            1
        );
        assert_eq!(
            count_records(&server.app, "batch_public", Some("created-via-upsert")).await,
            1
        );
    }

    #[tokio::test]
    async fn body_size_limit_returns_413() {
        let server = test_server().await;
        set_batch_settings(&server, |batch| batch.max_body_size = 10).await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("batch_public", "too-big")]}),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            body,
            json!({"status": 413, "message": "Request entity too large.", "data": {}})
        );
        assert_eq!(count_records(&server.app, "batch_public", None).await, 0);
    }

    #[tokio::test]
    async fn non_post_method_is_404() {
        let server = test_server().await;

        let (status, body) = send_batch(&server, Method::GET, String::new(), None).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "File not found.");
    }

    #[tokio::test]
    async fn unknown_collection_reports_missing_collection_context() {
        let server = test_server().await;

        let (status, body) = post_batch(
            &server,
            json!({"requests": [create_request("does_not_exist", "x")]}),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let inner = &body["data"]["requests"]["0"]["response"];
        assert_eq!(inner["status"], 404);
        assert_eq!(inner["message"], "Missing collection context.");
        assert_eq!(inner["data"], json!({}));
    }
}
