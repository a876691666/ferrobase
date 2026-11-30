//! `/api/collections/{collection}/records` CRUD with PocketBase rules.

use std::sync::Arc;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_filter::{SimpleResolver, parse};
use ferrobase_schema::{Collection, Field, FieldType, quote_identifier};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::auth::AuthContext;
use crate::error::ApiError;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_PER_PAGE: usize = 30;
const MAX_PER_PAGE: usize = 500;

/// `/api/collections/{collection}/records`
pub(crate) async fn root(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    request: Request,
) -> Response {
    let Some(collection) = app.collection(&collection) else {
        return ApiError::not_found().into_response();
    };

    match *request.method() {
        Method::GET => list(State(app), collection, request).await,
        Method::POST => create(State(app), collection, request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// `/api/collections/{collection}/records/{id}`
pub(crate) async fn item(
    State(app): State<Arc<App>>,
    Path((collection, id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let Some(collection) = app.collection(&collection) else {
        return ApiError::not_found().into_response();
    };

    match *request.method() {
        Method::GET => view(State(app), collection, id, request).await,
        Method::PATCH => update(State(app), collection, id, request).await,
        Method::DELETE => delete(State(app), collection, id, request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

async fn list(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    request: Request,
) -> Response {
    let auth = auth_context(&request);
    if let Err(error) = require_rule(&collection, collection.list_rule.as_deref(), auth.as_ref()) {
        return error.into_response();
    }

    let query = request.uri().query().unwrap_or_default();
    let params = query_pairs(query);
    let page: usize = param(&params, "page")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    let per_page: usize = param(&params, "perPage")
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_PER_PAGE)
        .clamp(1, MAX_PER_PAGE);

    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<SqlValue> = Vec::new();

    if !is_superuser(auth.as_ref())
        && let Some(rule) = collection
            .list_rule
            .as_deref()
            .filter(|rule| !rule.is_empty())
    {
        match compile_rule(&collection, rule, auth.as_ref()) {
            Ok((sql, mut params)) => {
                clauses.push(format!("({sql})"));
                values.append(&mut params);
            }
            Err(error) => return ApiError::bad_request(error).into_response(),
        }
    }

    if let Some(filter) = param(&params, "filter").filter(|value| !value.is_empty()) {
        match compile_expression(&collection, filter, auth.as_ref()) {
            Ok((sql, mut params)) => {
                clauses.push(format!("({sql})"));
                values.append(&mut params);
            }
            Err(error) => return ApiError::bad_request(error).into_response(),
        }
    }

    let table = quote_identifier(&collection.name);
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };

    let expand_spec = param(&params, "expand").cloned();
    let sort = record_sort(&collection, param(&params, "sort").map(String::as_str));
    let offset = (page - 1).saturating_mul(per_page);
    let select_sql = format!(
        "SELECT * FROM {table}{where_sql} ORDER BY {sort} LIMIT {per_page} OFFSET {offset}"
    );
    let count_sql = format!("SELECT COUNT(*) FROM {table}{where_sql}");

    let page_values = values.clone();
    let collection_for_query = Arc::clone(&collection);
    let result = app
        .db()
        .with_conn(move |conn| {
            let total: i64 =
                conn.query_row(&count_sql, params_from_iter(values.iter()), |row| {
                    row.get(0)
                })?;
            let items = query_records(conn, &select_sql, &page_values, &collection_for_query)?;
            Ok((total, items))
        })
        .await;

    match result {
        Ok((total, items)) => {
            let total = usize::try_from(total).unwrap_or(0);
            let mut items: Vec<Value> = items
                .into_iter()
                .map(|mut item| {
                    if let Value::Object(map) = &mut item {
                        map.insert("collectionId".to_owned(), json!(collection.id));
                        map.insert("collectionName".to_owned(), json!(collection.name));
                    }
                    item
                })
                .collect();
            if let Some(spec) = expand_spec.as_deref() {
                for item in &mut items {
                    if let Value::Object(map) = item {
                        expand_record(&app, &collection, map, spec).await;
                    }
                }
            }
            Json(json!({
                "page": page,
                "perPage": per_page,
                "totalItems": total,
                "totalPages": total.div_ceil(per_page),
                "items": items,
            }))
            .into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "list records failed");
            ApiError::internal("Something went wrong while processing your request.")
                .into_response()
        }
    }
}

async fn view(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    id: String,
    request: Request,
) -> Response {
    let auth = auth_context(&request);
    if collection.view_rule.is_none() && !is_superuser(auth.as_ref()) {
        return only_superusers().into_response();
    }

    let expand_spec = query_param(&request, "expand");
    let table = quote_identifier(&collection.name);
    let (where_sql, values) = if is_superuser(auth.as_ref()) {
        ("id = ?1".to_owned(), vec![SqlValue::Text(id)])
    } else {
        match rule_clause(&collection, collection.view_rule.as_deref(), auth.as_ref()) {
            Ok((sql, params)) => {
                if sql.is_empty() {
                    ("id = ?1".to_owned(), vec![SqlValue::Text(id)])
                } else {
                    (format!("id = ?1 AND ({sql})"), {
                        let mut values = vec![SqlValue::Text(id)];
                        values.extend(params);
                        values
                    })
                }
            }
            Err(error) => return ApiError::bad_request(error).into_response(),
        }
    };

    let sql = format!("SELECT * FROM {table} WHERE {where_sql}");
    let collection_for_query = Arc::clone(&collection);
    let result = app
        .db()
        .with_conn(move |conn| query_one(conn, &sql, &values, &collection_for_query))
        .await;

    match result {
        Ok(Some(mut record)) => {
            record.insert("collectionId".to_owned(), json!(collection.id));
            record.insert("collectionName".to_owned(), json!(collection.name));
            if let Some(spec) = expand_spec.as_deref() {
                expand_record(&app, &collection, &mut record, spec).await;
            }
            Json(Value::Object(record)).into_response()
        }
        Ok(None) => ApiError::not_found().into_response(),
        Err(error) => {
            tracing::warn!(%error, "view record failed");
            ApiError::internal("Something went wrong while processing your request.")
                .into_response()
        }
    }
}

async fn create(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    request: Request,
) -> Response {
    let auth = auth_context(&request);
    if collection.create_rule.is_none() && !is_superuser(auth.as_ref()) {
        return only_superusers().into_response();
    }
    if collection
        .create_rule
        .as_deref()
        .is_some_and(|rule| !rule.is_empty())
        && auth.is_none()
    {
        return ApiError::forbidden("Only superusers can perform this action.").into_response();
    }

    let expand_spec = query_param(&request, "expand");
    let (mut data, uploads) = match read_record_body(request, &collection).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };

    sanitize_input(&mut data);
    prepare_auth_values(&collection, &mut data, true);
    if !data.contains_key("id") {
        data.insert("id".to_owned(), json!(generate_id(&collection)));
    }
    let record_id = data
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let saved_files = match apply_uploads(&app, &collection, &record_id, &mut data, uploads).await {
        Ok(saved) => saved,
        Err(error) => return error.into_response(),
    };
    let now = now_timestamp();
    if collection.field("created").is_some() {
        data.insert("created".to_owned(), json!(now));
    }
    if collection.field("updated").is_some() {
        data.insert("updated".to_owned(), json!(now));
    }

    if let Err(errors) = collection.validate_record_values(&data) {
        cleanup_uploads(&app, &collection, &record_id, &saved_files).await;
        return validation_errors(errors, "Failed to create record.").into_response();
    }
    let constraint_errors = validate_storage_constraints(&app, &collection, &data, None).await;
    if !constraint_errors.is_empty() {
        cleanup_uploads(&app, &collection, &record_id, &saved_files).await;
        return validation_errors(constraint_errors, "Failed to create record.").into_response();
    }

    let sql = insert_sql(&collection, &data);
    let values = sql_values(&collection, &data);
    let collection_for_query = Arc::clone(&collection);
    let result = app
        .db()
        .with_write(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            query_one_by_id(
                conn,
                &collection_for_query,
                data.get("id").and_then(Value::as_str).unwrap_or_default(),
            )
        })
        .await;

    match result {
        Ok(Some(mut record)) => {
            record.insert("collectionId".to_owned(), json!(collection.id));
            record.insert("collectionName".to_owned(), json!(collection.name));
            if let Some(spec) = expand_spec.as_deref() {
                expand_record(&app, &collection, &mut record, spec).await;
            }
            broadcast_record(
                &app,
                &collection,
                &record,
                ferrobase_realtime::RecordAction::Create,
            )
            .await;
            Json(Value::Object(record)).into_response()
        }
        Ok(None) => ApiError::internal("Something went wrong while processing your request.")
            .into_response(),
        Err(error) => {
            tracing::warn!(%error, "create record failed");
            cleanup_uploads(&app, &collection, &record_id, &saved_files).await;
            ApiError::bad_request("Failed to create record.").into_response()
        }
    }
}

async fn update(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    id: String,
    request: Request,
) -> Response {
    let auth = auth_context(&request);
    if collection.update_rule.is_none() && !is_superuser(auth.as_ref()) {
        return only_superusers().into_response();
    }

    let expand_spec = query_param(&request, "expand");
    let (patch, uploads) = match read_record_body(request, &collection).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };

    let table = quote_identifier(&collection.name);
    let select_sql = format!("SELECT * FROM {table} WHERE id = ?1");
    let id_for_query = id.clone();
    let collection_for_query = Arc::clone(&collection);
    let existing = app
        .db()
        .with_conn(move |conn| {
            query_one(
                conn,
                &select_sql,
                &[SqlValue::Text(id_for_query)],
                &collection_for_query,
            )
        })
        .await;

    let existing = match existing {
        Ok(Some(record)) => record,
        Ok(None) => return ApiError::not_found().into_response(),
        Err(error) => {
            tracing::warn!(%error, "load record failed");
            return ApiError::internal("Something went wrong while processing your request.")
                .into_response();
        }
    };

    if !is_superuser(auth.as_ref())
        && let Some(rule) = collection
            .update_rule
            .as_deref()
            .filter(|rule| !rule.is_empty())
    {
        match record_satisfies_rule(&app, &collection, &id, rule, auth.as_ref()).await {
            Ok(true) => {}
            Ok(false) => return ApiError::not_found().into_response(),
            Err(error) => return ApiError::bad_request(error).into_response(),
        }
    }

    let existing_files = record_file_names(&collection, &existing);
    let mut merged = existing;
    for (key, value) in patch {
        merged.insert(key, value);
    }
    sanitize_input(&mut merged);
    prepare_auth_values(&collection, &mut merged, false);
    merged.insert("id".to_owned(), json!(id));
    if collection.field("updated").is_some() {
        merged.insert("updated".to_owned(), json!(now_timestamp()));
    }
    let saved_files = match apply_uploads(&app, &collection, &id, &mut merged, uploads).await {
        Ok(saved) => saved,
        Err(error) => return error.into_response(),
    };

    if let Err(errors) = collection.validate_record_values(&merged) {
        return validation_errors(errors, "Failed to update record.").into_response();
    }
    let constraint_errors =
        validate_storage_constraints(&app, &collection, &merged, Some(&id)).await;
    if !constraint_errors.is_empty() {
        return validation_errors(constraint_errors, "Failed to update record.").into_response();
    }

    let (sql, values) = update_sql(&collection, &merged, &id);
    let collection_for_query = Arc::clone(&collection);
    let id_for_query = id.clone();
    let result = app
        .db()
        .with_write(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            query_one_by_id(conn, &collection_for_query, &id_for_query)
        })
        .await;

    match result {
        Ok(Some(mut record)) => {
            record.insert("collectionId".to_owned(), json!(collection.id));
            record.insert("collectionName".to_owned(), json!(collection.name));
            cleanup_replaced_files(&app, &collection, &id, &existing_files, &record).await;
            if let Some(spec) = expand_spec.as_deref() {
                expand_record(&app, &collection, &mut record, spec).await;
            }
            broadcast_record(
                &app,
                &collection,
                &record,
                ferrobase_realtime::RecordAction::Update,
            )
            .await;
            Json(Value::Object(record)).into_response()
        }
        Ok(None) => ApiError::not_found().into_response(),
        Err(error) => {
            tracing::warn!(%error, "update record failed");
            cleanup_uploads(&app, &collection, &id, &saved_files).await;
            ApiError::bad_request("Failed to update record.").into_response()
        }
    }
}

/// Creates a record bypassing the collection CRUD rules and without file
/// uploads.
///
/// This is the Rust counterpart of PocketBase's `processInternalRequest` call
/// to `POST /api/collections/{collection}/records` (used by the OAuth2 flow):
/// field validation errors keep the regular `Failed to create record.` envelope
/// and the realtime `create` event is broadcast.
pub(crate) async fn create_record_internal(
    app: &App,
    collection: &Collection,
    mut data: Map<String, Value>,
) -> Result<Map<String, Value>, ApiError> {
    sanitize_input(&mut data);
    prepare_auth_values(collection, &mut data, true);
    if !data.contains_key("id") {
        data.insert("id".to_owned(), json!(generate_id(collection)));
    }
    let record_id = data
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let now = now_timestamp();
    if collection.field("created").is_some() {
        data.insert("created".to_owned(), json!(now));
    }
    if collection.field("updated").is_some() {
        data.insert("updated".to_owned(), json!(now));
    }

    if let Err(errors) = collection.validate_record_values(&data) {
        return Err(validation_errors(errors, "Failed to create record."));
    }
    let constraint_errors = validate_storage_constraints(app, collection, &data, None).await;
    if !constraint_errors.is_empty() {
        return Err(validation_errors(
            constraint_errors,
            "Failed to create record.",
        ));
    }

    let sql = insert_sql(collection, &data);
    let values = sql_values(collection, &data);
    let collection_for_query = Arc::new(collection.clone());
    let id_for_query = record_id.clone();
    let result = app
        .db()
        .with_write(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            query_one_by_id(conn, &collection_for_query, &id_for_query)
        })
        .await;

    match result {
        Ok(Some(mut record)) => {
            record.insert("collectionId".to_owned(), json!(collection.id));
            record.insert("collectionName".to_owned(), json!(collection.name));
            broadcast_record(
                app,
                collection,
                &record,
                ferrobase_realtime::RecordAction::Create,
            )
            .await;
            Ok(record)
        }
        Ok(None) => Err(ApiError::internal(
            "Something went wrong while processing your request.",
        )),
        Err(error) => {
            tracing::warn!(%error, "internal record create failed");
            Err(ApiError::bad_request("Failed to create record."))
        }
    }
}

/// Reads the hidden `password`/`tokenKey` columns of an auth record.
async fn load_raw_auth_columns(
    app: &App,
    collection: &Collection,
    id: &str,
) -> Result<Option<(String, String)>, ApiError> {
    let table = quote_identifier(&collection.name);
    let sql = format!("SELECT password, tokenKey FROM {table} WHERE id = ?1");
    let id = id.to_owned();
    app.db()
        .with_conn(move |conn| {
            conn.query_row(&sql, [id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "internal record auth columns load failed");
            ApiError::internal("Something went wrong while processing your request.")
        })
}

/// Applies a partial update bypassing the collection CRUD rules and without
/// file uploads (the OAuth2 flow's record update path).
pub(crate) async fn update_record_internal(
    app: &App,
    collection: &Collection,
    id: &str,
    patch: Map<String, Value>,
) -> Result<Map<String, Value>, ApiError> {
    let table = quote_identifier(&collection.name);
    let select_sql = format!("SELECT * FROM {table} WHERE id = ?1");
    let id_for_query = id.to_owned();
    let collection_for_query = Arc::new(collection.clone());
    let existing = app
        .db()
        .with_conn(move |conn| {
            query_one(
                conn,
                &select_sql,
                &[SqlValue::Text(id_for_query)],
                &collection_for_query,
            )
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "internal record load failed");
            ApiError::internal("Something went wrong while processing your request.")
        })?;

    let Some(mut existing) = existing else {
        return Err(ApiError::not_found());
    };

    // `query_one` hides the `password` and `tokenKey` columns of auth
    // collections. Restore them for the validation pass so that a partial
    // update does not fail the required-password check (the existing values are
    // kept as-is unless the patch replaces them).
    if collection.collection_type == ferrobase_schema::CollectionType::Auth
        && let Ok(Some(raw)) = load_raw_auth_columns(app, collection, id).await
    {
        existing
            .entry("password".to_owned())
            .or_insert_with(|| json!(raw.0));
        existing
            .entry("tokenKey".to_owned())
            .or_insert_with(|| json!(raw.1));
    }

    let mut merged = existing;
    for (key, value) in patch {
        merged.insert(key, value);
    }
    sanitize_input(&mut merged);
    prepare_auth_values(collection, &mut merged, false);
    merged.insert("id".to_owned(), json!(id));
    if collection.field("updated").is_some() {
        merged.insert("updated".to_owned(), json!(now_timestamp()));
    }

    if let Err(errors) = collection.validate_record_values(&merged) {
        return Err(validation_errors(errors, "Failed to update record."));
    }
    let constraint_errors = validate_storage_constraints(app, collection, &merged, Some(id)).await;
    if !constraint_errors.is_empty() {
        return Err(validation_errors(
            constraint_errors,
            "Failed to update record.",
        ));
    }

    let (sql, values) = update_sql(collection, &merged, id);
    let collection_for_query = Arc::new(collection.clone());
    let id_for_query = id.to_owned();
    let result = app
        .db()
        .with_write(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            query_one_by_id(conn, &collection_for_query, &id_for_query)
        })
        .await;

    match result {
        Ok(Some(mut record)) => {
            record.insert("collectionId".to_owned(), json!(collection.id));
            record.insert("collectionName".to_owned(), json!(collection.name));
            broadcast_record(
                app,
                collection,
                &record,
                ferrobase_realtime::RecordAction::Update,
            )
            .await;
            Ok(record)
        }
        Ok(None) => Err(ApiError::not_found()),
        Err(error) => {
            tracing::warn!(%error, "internal record update failed");
            Err(ApiError::bad_request("Failed to update record."))
        }
    }
}

/// Reports whether a record exists, used by the batch `PUT .../records` upsert
/// action to mirror PocketBase's `FindRecordById` probe.
///
/// Database errors are reported as "not found" because Go treats any lookup
/// error as the create branch.
pub(crate) async fn record_exists(app: &App, collection: &Collection, id: &str) -> bool {
    let table = quote_identifier(&collection.name);
    let sql = format!("SELECT 1 FROM {table} WHERE id = ?1 LIMIT 1");
    let id = id.to_owned();
    app.db()
        .with_conn(move |conn| {
            conn.query_row(&sql, [id], |_| Ok(()))
                .map(|_| true)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(false),
                    other => Err(other),
                })
        })
        .await
        .unwrap_or(false)
}

async fn delete(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    id: String,
    request: Request,
) -> Response {
    let auth = auth_context(&request);
    if collection.delete_rule.is_none() && !is_superuser(auth.as_ref()) {
        return only_superusers().into_response();
    }

    if !is_superuser(auth.as_ref())
        && let Some(rule) = collection
            .delete_rule
            .as_deref()
            .filter(|rule| !rule.is_empty())
    {
        match record_satisfies_rule(&app, &collection, &id, rule, auth.as_ref()).await {
            Ok(true) => {}
            Ok(false) => return ApiError::not_found().into_response(),
            Err(error) => return ApiError::bad_request(error).into_response(),
        }
    }

    let table = quote_identifier(&collection.name);
    let select_sql = format!("SELECT * FROM {table} WHERE id = ?1");
    let id_for_query = id.clone();
    let collection_for_query = Arc::clone(&collection);
    let existing = app
        .db()
        .with_conn(move |conn| {
            query_one(
                conn,
                &select_sql,
                &[SqlValue::Text(id_for_query)],
                &collection_for_query,
            )
        })
        .await;
    let existing = match existing {
        Ok(Some(record)) => record,
        Ok(None) => return ApiError::not_found().into_response(),
        Err(error) => {
            tracing::warn!(%error, "load record for delete failed");
            return ApiError::internal("Something went wrong while processing your request.")
                .into_response();
        }
    };

    let sql = format!("DELETE FROM {table} WHERE id = ?1");
    let id_for_delete = id.clone();
    let result = app
        .db()
        .with_write(move |conn| conn.execute(&sql, [SqlValue::Text(id_for_delete)]))
        .await;

    match result {
        Ok(0) => ApiError::not_found().into_response(),
        Ok(_) => {
            cleanup_record_files(&app, &collection, &id).await;
            broadcast_record(
                &app,
                &collection,
                &existing,
                ferrobase_realtime::RecordAction::Delete,
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "delete record failed");
            ApiError::bad_request("Failed to delete record.").into_response()
        }
    }
}

fn require_rule(
    collection: &Collection,
    rule: Option<&str>,
    auth: Option<&AuthContext>,
) -> Result<(), ApiError> {
    if is_superuser(auth) {
        return Ok(());
    }
    if rule.is_none() {
        return Err(only_superusers());
    }
    let _ = collection;
    Ok(())
}

fn only_superusers() -> ApiError {
    ApiError::forbidden("Only superusers can perform this action.")
}

pub(crate) async fn record_satisfies_rule(
    app: &App,
    collection: &Collection,
    id: &str,
    rule: &str,
    auth: Option<&AuthContext>,
) -> Result<bool, String> {
    let table = quote_identifier(&collection.name);
    let (rule_sql, mut values) = compile_expression(collection, rule, auth)?;
    let sql = format!("SELECT COUNT(*) FROM {table} WHERE id = ?1 AND ({rule_sql})");
    let mut all = vec![SqlValue::Text(id.to_owned())];
    all.append(&mut values);
    app.db()
        .with_conn(move |conn| {
            conn.query_row(&sql, params_from_iter(all.iter()), |row| {
                row.get::<_, i64>(0)
            })
        })
        .await
        .map(|count| count > 0)
        .map_err(|err| err.to_string())
}

fn compile_rule(
    collection: &Collection,
    rule: &str,
    auth: Option<&AuthContext>,
) -> Result<(String, Vec<SqlValue>), String> {
    compile_expression(collection, rule, auth)
}

fn compile_expression(
    collection: &Collection,
    expression: &str,
    auth: Option<&AuthContext>,
) -> Result<(String, Vec<SqlValue>), String> {
    let expr = parse(expression).map_err(|err| err.to_string())?;
    let mut resolver = SimpleResolver::new();
    for field in &collection.fields {
        if field.field_type == FieldType::Json
            || matches!(
                field.field_type,
                FieldType::Select | FieldType::Relation | FieldType::File
            ) && is_multi_field(field)
        {
            resolver =
                resolver.with_multi_column(field.name.clone(), quote_identifier(&field.name));
        } else {
            resolver = resolver.with_column(field.name.clone(), quote_identifier(&field.name));
        }
    }
    resolver = resolver
        .bind_macro(
            "@request.auth.id",
            auth.map(|a| a.record.id.as_str()).unwrap_or_default(),
        )
        .bind_macro(
            "@request.auth.collectionId",
            auth.map(|a| a.record.collection_id.as_str())
                .unwrap_or_default(),
        )
        .bind_macro("@now", now_timestamp());

    let (sql, params) = expr.to_sql(&mut resolver).map_err(|err| err.to_string())?;
    Ok((sql, params.into_iter().map(json_to_sql).collect()))
}

fn rule_clause(
    collection: &Collection,
    rule: Option<&str>,
    auth: Option<&AuthContext>,
) -> Result<(String, Vec<SqlValue>), String> {
    match rule {
        None => Ok((String::new(), Vec::new())),
        Some("") => Ok((String::new(), Vec::new())),
        Some(rule) => compile_expression(collection, rule, auth),
    }
}

fn auth_context(request: &Request) -> Option<AuthContext> {
    request.extensions().get::<AuthContext>().cloned()
}

fn is_superuser(auth: Option<&AuthContext>) -> bool {
    auth.is_some_and(|auth| auth.record.is_superuser())
}

fn query_records(
    conn: &Connection,
    sql: &str,
    values: &[SqlValue],
    collection: &Collection,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
        row_to_record(collection, row)
    })?;
    let mut records = Vec::new();
    for row in rows {
        records.push(Value::Object(row?));
    }
    Ok(records)
}

pub(crate) fn query_one(
    conn: &Connection,
    sql: &str,
    values: &[SqlValue],
    collection: &Collection,
) -> rusqlite::Result<Option<Map<String, Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params_from_iter(values.iter()))?;
    rows.next()?
        .map(|row| row_to_record(collection, row))
        .transpose()
}

pub(crate) fn query_one_by_id(
    conn: &Connection,
    collection: &Collection,
    id: &str,
) -> rusqlite::Result<Option<Map<String, Value>>> {
    let sql = format!(
        "SELECT * FROM {} WHERE id = ?1",
        quote_identifier(&collection.name)
    );
    query_one(conn, &sql, &[SqlValue::Text(id.to_owned())], collection)
}

pub(crate) fn row_to_record(
    collection: &Collection,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Map<String, Value>> {
    let mut record = Map::new();
    let columns = row.as_ref().column_count();
    for index in 0..columns {
        let name = row.as_ref().column_name(index)?.to_owned();
        if matches!(
            collection.collection_type,
            ferrobase_schema::CollectionType::Auth
        ) && matches!(name.as_str(), "password" | "tokenKey")
        {
            continue;
        }
        let value = match row.get_ref(index)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(value) => {
                if collection
                    .field(&name)
                    .is_some_and(|f| f.field_type == FieldType::Bool)
                {
                    Value::Bool(value != 0)
                } else {
                    json!(value)
                }
            }
            ValueRef::Real(value) => json!(value),
            ValueRef::Text(bytes) => {
                let text = String::from_utf8_lossy(bytes).into_owned();
                let parse_json = collection.field(&name).is_some_and(|f| {
                    f.field_type == FieldType::Json
                        || matches!(
                            f.field_type,
                            FieldType::Select | FieldType::Relation | FieldType::File
                        ) && is_multi_field(f)
                });
                if parse_json {
                    serde_json::from_str(&text).unwrap_or(Value::String(text))
                } else {
                    Value::String(text)
                }
            }
            ValueRef::Blob(_) => Value::Null,
        };
        record.insert(name, value);
    }
    Ok(record)
}

fn is_multi_field(field: &Field) -> bool {
    match field.field_type {
        FieldType::Select => field
            .as_select()
            .is_ok_and(|options| options.max_select > 1),
        FieldType::Relation => field
            .as_relation()
            .is_ok_and(|options| options.max_select > 1),
        FieldType::File => field.as_file().is_ok_and(|options| options.max_select > 1),
        _ => false,
    }
}

fn insert_fields<'a>(collection: &'a Collection, data: &Map<String, Value>) -> Vec<&'a Field> {
    collection
        .fields
        .iter()
        .filter(|field| data.contains_key(&field.name))
        .collect()
}

fn insert_sql(collection: &Collection, data: &Map<String, Value>) -> String {
    let fields = insert_fields(collection, data);
    let columns: Vec<String> = fields
        .iter()
        .map(|field| quote_identifier(&field.name))
        .collect();
    let placeholders: Vec<String> = (1..=columns.len())
        .map(|index| format!("?{index}"))
        .collect();
    format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote_identifier(&collection.name),
        columns.join(", "),
        placeholders.join(", ")
    )
}

fn update_sql(
    collection: &Collection,
    data: &Map<String, Value>,
    id: &str,
) -> (String, Vec<SqlValue>) {
    let mut columns = Vec::new();
    let mut values = Vec::new();
    for field in &collection.fields {
        if field.name == "id" || !data.contains_key(&field.name) {
            continue;
        }
        columns.push(format!(
            "{} = ?{}",
            quote_identifier(&field.name),
            values.len() + 1
        ));
        values.push(json_to_sql(
            data.get(&field.name).cloned().unwrap_or(Value::Null),
        ));
    }
    if columns.is_empty() {
        return (
            format!(
                "UPDATE {} SET id = id WHERE id = ?1",
                quote_identifier(&collection.name)
            ),
            vec![SqlValue::Text(id.to_owned())],
        );
    }
    values.push(SqlValue::Text(id.to_owned()));
    let sql = format!(
        "UPDATE {} SET {} WHERE id = ?{}",
        quote_identifier(&collection.name),
        columns.join(", "),
        values.len()
    );
    (sql, values)
}

fn sql_values(collection: &Collection, data: &Map<String, Value>) -> Vec<SqlValue> {
    insert_fields(collection, data)
        .iter()
        .map(|field| json_to_sql(data.get(&field.name).cloned().unwrap_or(Value::Null)))
        .collect()
}

fn json_to_sql(value: Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => SqlValue::Integer(i64::from(value)),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                SqlValue::Integer(int)
            } else {
                SqlValue::Real(number.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(value) => SqlValue::Text(value),
        Value::Array(_) | Value::Object(_) => SqlValue::Text(value.to_string()),
    }
}

async fn validate_storage_constraints(
    app: &App,
    collection: &Collection,
    data: &Map<String, Value>,
    exclude_id: Option<&str>,
) -> Vec<ferrobase_schema::ValidationError> {
    let unique_fields = collection.unique_field_names();
    let mut relations: Vec<(String, String)> = Vec::new();
    for field in &collection.fields {
        if field.field_type != FieldType::Relation {
            continue;
        }
        if let Ok(options) = field.as_relation() {
            if let Some(target) = app.collection(&options.collection_id) {
                relations.push((field.name.clone(), target.name.clone()));
            }
        }
    }
    if unique_fields.is_empty() && relations.is_empty() {
        return Vec::new();
    }

    let table = quote_identifier(&collection.name);
    let data = data.clone();
    let exclude_id = exclude_id.map(str::to_owned);
    app.db()
        .with_conn(move |conn| {
            let mut errors = Vec::new();

            for field in unique_fields {
                let Some(value) = data.get(&field) else {
                    continue;
                };
                if value.is_null() || value.as_str() == Some("") {
                    continue;
                }
                let mut sql = format!(
                    "SELECT COUNT(*) FROM {table} WHERE {} = ?1",
                    quote_identifier(&field)
                );
                let mut values = vec![json_to_sql(value.clone())];
                if let Some(id) = &exclude_id {
                    sql.push_str(" AND id != ?2");
                    values.push(SqlValue::Text(id.clone()));
                }
                let count: i64 =
                    conn.query_row(&sql, params_from_iter(values.iter()), |row| row.get(0))?;
                if count > 0 {
                    errors.push(
                        ferrobase_schema::ValidationError::new(
                            "validation_not_unique",
                            "Value must be unique.",
                        )
                        .at(field),
                    );
                }
            }

            for (field, target_table) in relations {
                let Some(value) = data.get(&field) else {
                    continue;
                };
                let ids: Vec<String> = match value {
                    Value::String(id) if !id.is_empty() => vec![id.clone()],
                    Value::Array(items) => items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .filter(|id| !id.is_empty())
                        .collect(),
                    _ => Vec::new(),
                };
                if ids.is_empty() {
                    continue;
                }
                let exists = ferrobase_schema::relation_ids_exist(conn, &target_table, &ids)
                    .unwrap_or(false);
                if !exists {
                    errors.push(
                        ferrobase_schema::ValidationError::new(
                            "validation_invalid_relation",
                            "Invalid relation value.",
                        )
                        .at(field),
                    );
                }
            }

            Ok(errors)
        })
        .await
        .unwrap_or_default()
}

fn record_file_names(collection: &Collection, record: &Map<String, Value>) -> Vec<String> {
    let mut names = Vec::new();
    for field in &collection.fields {
        if field.field_type != FieldType::File {
            continue;
        }
        match record.get(&field.name) {
            Some(Value::String(name)) if !name.is_empty() => names.push(name.clone()),
            Some(Value::Array(values)) => {
                for value in values {
                    if let Some(name) = value.as_str().filter(|name| !name.is_empty()) {
                        names.push(name.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    names
}

async fn cleanup_record_files(app: &App, collection: &Collection, record_id: &str) {
    if let Ok(storage) = ferrobase_files::Storage::local(&app.config().data_dir) {
        let _ = storage.delete_record_dir(&collection.id, record_id);
    }
}

async fn cleanup_replaced_files(
    app: &App,
    collection: &Collection,
    record_id: &str,
    before: &[String],
    after: &Map<String, Value>,
) {
    let after = record_file_names(collection, after);
    let removed: Vec<&String> = before.iter().filter(|name| !after.contains(name)).collect();
    if removed.is_empty() {
        return;
    }
    if let Ok(storage) = ferrobase_files::Storage::local(&app.config().data_dir) {
        for name in removed {
            let _ = storage.delete(&collection.id, record_id, name);
        }
    }
}

fn prepare_auth_values(collection: &Collection, data: &mut Map<String, Value>, creating: bool) {
    if collection.collection_type != ferrobase_schema::CollectionType::Auth {
        data.remove("passwordConfirm");
        return;
    }
    data.remove("passwordConfirm");

    if creating
        && data
            .get("tokenKey")
            .and_then(Value::as_str)
            .map(str::is_empty)
            .unwrap_or(true)
    {
        data.insert("tokenKey".to_owned(), json!(random_auth_token()));
    }

    let password = data
        .get("password")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match password {
        Some(password) if !password.is_empty() => {
            if let Ok(hash) = ferrobase_auth::password::hash_password(&password) {
                data.insert("password".to_owned(), Value::String(hash));
            }
        }
        Some(_) => {
            data.remove("password");
        }
        None => {}
    }
}

fn random_auth_token() -> String {
    ferrobase_auth::random::random_string_with_alphabet(
        50,
        "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
    )
    .unwrap_or_default()
}

fn sanitize_input(data: &mut Map<String, Value>) {
    data.remove("collectionId");
    data.remove("collectionName");
    data.remove("created");
    data.remove("updated");
    data.remove("expand");
}

pub(crate) fn generate_id(_collection: &Collection) -> String {
    use ferrobase_auth::random::random_string_with_alphabet;
    let mut id = random_string_with_alphabet(15, "abcdefghijklmnopqrstuvwxyz0123456789")
        .unwrap_or_else(|_| "abcdefghijklmno".to_owned());
    id.truncate(15);
    while id.len() < 15 {
        id.push('0');
    }
    id
}

pub(crate) fn now_timestamp() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%d %H:%M:%S%.3fZ")
        .to_string()
}

fn query_param(request: &Request, name: &str) -> Option<String> {
    let query = request.uri().query()?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if decode(key) == name {
            return Some(decode(value));
        }
    }
    None
}

fn param<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a String> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn query_pairs(query: &str) -> Vec<(String, String)> {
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

fn record_sort(collection: &Collection, sort: Option<&str>) -> String {
    let Some(sort) = sort else {
        return if collection.field("created").is_some() {
            "created DESC".to_owned()
        } else {
            "id DESC".to_owned()
        };
    };
    let (desc, name) = if let Some(name) = sort.strip_prefix('-') {
        (true, name)
    } else if let Some(name) = sort.strip_prefix('+') {
        (false, name)
    } else {
        (false, sort)
    };
    if name.is_empty() || collection.field(name).is_none() {
        return "id DESC".to_owned();
    }
    format!(
        "{} {}",
        quote_identifier(name),
        if desc { "DESC" } else { "ASC" }
    )
}

fn validation_errors(errors: Vec<ferrobase_schema::ValidationError>, message: &str) -> ApiError {
    let mut data = Map::new();
    for error in errors {
        if !error.path.is_empty() {
            data.insert(
                error.path.clone(),
                json!({"code": error.code, "message": error.message}),
            );
        }
    }
    ApiError::new(StatusCode::BAD_REQUEST, message, Value::Object(data))
}

async fn broadcast_record(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    action: ferrobase_realtime::RecordAction,
) {
    let Ok(message) =
        ferrobase_realtime::Message::record("", action, Value::Object(record.clone()))
    else {
        return;
    };
    let prefixes = ferrobase_realtime::topic::record_broadcast_prefixes(
        &collection.id,
        &collection.name,
        record.get("id").and_then(Value::as_str).unwrap_or_default(),
    );
    let broker = app.realtime_broker();

    for prefix in prefixes {
        for client in broker.clients().values() {
            if !client_can_view(app, collection, record, client).await {
                continue;
            }
            for subscription in client
                .subscriptions_matching(&[prefix.as_str()])
                .into_keys()
            {
                let _ = client.send(ferrobase_realtime::Message {
                    name: subscription,
                    data: message.data.clone(),
                });
            }
        }
    }
}

async fn client_can_view(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    client: &ferrobase_realtime::Client,
) -> bool {
    if client
        .metadata("fbSuperuser")
        .and_then(|value| value.as_bool())
        == Some(true)
    {
        return true;
    }
    let auth_context = client.auth_id().map(|id| AuthContext {
        record: crate::auth::AuthRecord {
            id,
            collection_id: client
                .metadata("fbAuthCollection")
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default(),
            collection_name: String::new(),
        },
        token: String::new(),
    });
    match collection.view_rule.as_deref() {
        None => false,
        Some("") => true,
        Some(rule) => {
            let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
            record_satisfies_rule(app, collection, id, rule, auth_context.as_ref())
                .await
                .unwrap_or(false)
        }
    }
}

pub(crate) async fn expand_record(
    app: &App,
    collection: &Collection,
    record: &mut Map<String, Value>,
    spec: &str,
) {
    let mut expanded = Map::new();
    for item in spec.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let mut parts = item.split('.');
        let Some(field_name) = parts.next() else {
            continue;
        };
        let Some(field) = collection.field(field_name) else {
            continue;
        };
        if field.field_type != FieldType::Relation {
            continue;
        }
        let Ok(options) = field.as_relation() else {
            continue;
        };
        let Some(target) = app.collection(&options.collection_id) else {
            continue;
        };
        let multiple = options.max_select > 1;
        let value = record.get(field_name).cloned().unwrap_or(Value::Null);
        let ids: Vec<String> = match value {
            Value::String(id) if !id.is_empty() => vec![id],
            Value::Array(values) => values
                .into_iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .filter(|id| !id.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        if ids.is_empty() {
            continue;
        }

        let target_for_query = Arc::clone(&target);
        let ids_for_query = ids.clone();
        let rows = app
            .db()
            .with_conn(move |conn| -> rusqlite::Result<Vec<Map<String, Value>>> {
                let placeholders = (1..=ids_for_query.len())
                    .map(|index| format!("?{index}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT * FROM {} WHERE id IN ({placeholders})",
                    quote_identifier(&target_for_query.name)
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(ids_for_query.iter()), |row| {
                    row_to_record(&target_for_query, row)
                })?;
                rows.collect()
            })
            .await
            .unwrap_or_default();

        let mut by_id: std::collections::HashMap<String, Map<String, Value>> = rows
            .into_iter()
            .filter_map(|mut row| {
                let id = row.get("id").and_then(Value::as_str).map(str::to_owned)?;
                row.insert("collectionId".to_owned(), json!(target.id));
                row.insert("collectionName".to_owned(), json!(target.name));
                Some((id, row))
            })
            .collect();

        let nested = parts.collect::<Vec<_>>().join(".");
        let mut children = Vec::new();
        for id in &ids {
            if let Some(mut child) = by_id.remove(id) {
                if !nested.is_empty() {
                    let target_arc = Arc::clone(&target);
                    Box::pin(expand_record(app, &target_arc, &mut child, &nested)).await;
                }
                children.push(Value::Object(child));
            }
        }

        if multiple {
            expanded.insert(field_name.to_owned(), Value::Array(children));
        } else if let Some(child) = children.into_iter().next() {
            expanded.insert(field_name.to_owned(), child);
        }
    }
    if !expanded.is_empty() {
        record.insert("expand".to_owned(), Value::Object(expanded));
    }
}

struct UploadPart {
    field: String,
    upload: ferrobase_files::Upload,
}

async fn read_record_body(
    request: Request,
    collection: &Collection,
) -> Result<(Map<String, Value>, Vec<UploadPart>), ApiError> {
    let is_multipart = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .to_ascii_lowercase()
                .starts_with("multipart/form-data")
        });
    if !is_multipart {
        let body = to_bytes(request.into_body(), MAX_BODY_BYTES)
            .await
            .map_err(|_| {
                ApiError::bad_request(
                    "Failed to load the submitted data due to invalid formatting.",
                )
            })?;
        let value: Value = serde_json::from_slice(&body).map_err(|_| {
            ApiError::bad_request("Failed to load the submitted data due to invalid formatting.")
        })?;
        let object = value.as_object().cloned().ok_or_else(|| {
            ApiError::bad_request("Failed to load the submitted data due to invalid formatting.")
        })?;
        return Ok((object, Vec::new()));
    }

    let mut multipart = Multipart::from_request(request, &()).await.map_err(|_| {
        ApiError::bad_request("Failed to load the submitted data due to invalid formatting.")
    })?;
    let mut data = Map::new();
    let mut uploads = Vec::new();

    while let Some(field) = multipart.next_field().await.map_err(|_| {
        ApiError::bad_request("Failed to load the submitted data due to invalid formatting.")
    })? {
        let Some(name) = field.name().map(str::to_owned) else {
            continue;
        };
        if let Some(filename) = field.file_name().map(str::to_owned) {
            let content_type = field.content_type().map(str::to_owned);
            let bytes = field.bytes().await.map_err(|_| {
                ApiError::bad_request(
                    "Failed to load the submitted data due to invalid formatting.",
                )
            })?;
            let upload = ferrobase_files::Upload::new(bytes.to_vec(), filename);
            let upload = if let Some(content_type) = content_type {
                upload.with_content_type(content_type)
            } else {
                upload
            };
            uploads.push(UploadPart {
                field: name,
                upload,
            });
            continue;
        }
        let text = field.text().await.map_err(|_| {
            ApiError::bad_request("Failed to load the submitted data due to invalid formatting.")
        })?;
        let value = multipart_value(collection, &name, &text);
        insert_or_append(&mut data, &name, value);
    }

    Ok((data, uploads))
}

fn multipart_value(collection: &Collection, name: &str, text: &str) -> Value {
    let field = collection.field(name);
    if let Some(field) = field {
        if field.field_type == FieldType::Number {
            if let Ok(value) = text.parse::<i64>() {
                return json!(value);
            }
            if let Ok(value) = text.parse::<f64>() {
                return json!(value);
            }
        }
        if field.field_type == FieldType::Bool {
            return json!(text == "true" || text == "1");
        }
        if field.field_type == FieldType::Json || is_multi_field(field) {
            if let Ok(value) = serde_json::from_str::<Value>(text) {
                return value;
            }
        }
    }
    Value::String(text.to_owned())
}

fn insert_or_append(data: &mut Map<String, Value>, name: &str, value: Value) {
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

async fn apply_uploads(
    app: &App,
    collection: &Collection,
    record_id: &str,
    data: &mut Map<String, Value>,
    uploads: Vec<UploadPart>,
) -> Result<Vec<(String, String)>, ApiError> {
    if uploads.is_empty() {
        return Ok(Vec::new());
    }
    let storage = ferrobase_files::Storage::local(&app.config().data_dir)
        .map_err(|_| ApiError::internal("Failed to save file."))?;
    let mut saved: Vec<(String, String)> = Vec::new();

    for part in uploads {
        let Some(field) = collection.field(&part.field) else {
            continue;
        };
        if field.field_type != FieldType::File {
            continue;
        }
        let Ok(options) = field.as_file() else {
            continue;
        };
        let max_size = if options.max_size > 0 {
            options.max_size
        } else {
            ferrobase_files::DEFAULT_MAX_FILE_SIZE
        };
        let save_options = ferrobase_files::SaveOptions {
            max_size: Some(max_size),
            allowed_mime_types: options.mime_types.clone().unwrap_or_default(),
        };
        let stored = match storage.save(&collection.id, record_id, part.upload, &save_options) {
            Ok(stored) => stored,
            Err(error) => {
                cleanup_uploads(app, collection, record_id, &saved).await;
                tracing::warn!(%error, "file upload rejected");
                return Err(ApiError::bad_request("Failed to upload file."));
            }
        };

        let multiple = options.max_select > 1;
        if multiple {
            let mut values = match data.remove(&part.field) {
                Some(Value::Array(values)) => values,
                Some(Value::String(value)) if !value.is_empty() => vec![Value::String(value)],
                _ => Vec::new(),
            };
            values.push(Value::String(stored.name.clone()));
            data.insert(part.field.clone(), Value::Array(values));
        } else {
            data.insert(part.field.clone(), Value::String(stored.name.clone()));
        }
        saved.push((part.field, stored.name));
    }

    Ok(saved)
}

async fn cleanup_uploads(
    app: &App,
    collection: &Collection,
    record_id: &str,
    saved: &[(String, String)],
) {
    if saved.is_empty() {
        return;
    }
    let Ok(storage) = ferrobase_files::Storage::local(&app.config().data_dir) else {
        return;
    };
    for (_, name) in saved {
        let _ = storage.delete(&collection.id, record_id, name);
    }
}
