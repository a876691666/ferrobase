//! `/api/collections` CRUD endpoints (superuser only).

use std::sync::Arc;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_schema::{Collection, CollectionType, ValidationError};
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
        return ApiError::not_found_row().into_response();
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
    let mut sort: Vec<(String, bool)> = Vec::new();

    for (key, value) in form_urlencoded_pairs(query) {
        match key.as_str() {
            "page" => page = value.parse().unwrap_or(1).max(1),
            "perPage" => {
                per_page = value
                    .parse()
                    .unwrap_or(DEFAULT_PER_PAGE)
                    .clamp(1, MAX_PER_PAGE);
            }
            "sort" => match parse_collection_sort(&value) {
                Some(parsed) => sort = parsed,
                None => return ApiError::bad_request("").into_response(),
            },
            _ => {}
        }
    }

    let mut collections = app.collections().as_ref().clone();
    if !sort.is_empty() {
        collections.sort_by(|left, right| {
            for (field, descending) in &sort {
                let ordering =
                    collection_sort_key(left, field).cmp(&collection_sort_key(right, field));
                if ordering != std::cmp::Ordering::Equal {
                    return if *descending {
                        ordering.reverse()
                    } else {
                        ordering
                    };
                }
            }
            std::cmp::Ordering::Equal
        });
    }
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

/// Parses Go's collection-list sort syntax (`name`, `-created,type`, ...).
///
/// Go's `collectionsList` uses a `SimpleFieldResolver` restricted to
/// `id`, `created`, `updated`, `name`, `system`, `type`; any other field aborts
/// the request with a 400.
fn parse_collection_sort(raw: &str) -> Option<Vec<(String, bool)>> {
    let mut fields = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (name, descending) = match part.strip_prefix('-') {
            Some(rest) => (rest, true),
            None => (part.strip_prefix('+').unwrap_or(part), false),
        };
        if name.is_empty()
            || !matches!(
                name,
                "id" | "created" | "updated" | "name" | "system" | "type"
            )
        {
            return None;
        }
        fields.push((name.to_owned(), descending));
    }
    Some(fields)
}

/// Returns the text SQLite orders by for one collection sort field.
fn collection_sort_key(collection: &Collection, field: &str) -> String {
    match field {
        "id" => collection.id.clone(),
        "created" => collection.created.clone(),
        "updated" => collection.updated.clone(),
        "system" => {
            if collection.system {
                "1".to_owned()
            } else {
                "0".to_owned()
            }
        }
        "type" => collection.collection_type.to_string(),
        _ => collection.name.clone(),
    }
}

fn view(app: &App, name: &str) -> Response {
    match app.collection(name) {
        Some(collection) => Json(collection.to_api_value()).into_response(),
        // Go's `FindCollectionByNameOrId` returned `sql.ErrNoRows`, which the
        // request log records as the raw 404 detail.
        None => ApiError::not_found_row().into_response(),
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
    let view_field_errors = derive_view_fields_for_save(app.as_ref(), &mut collection).await;

    let mut validation_errors = match collection.validate() {
        Ok(()) => Vec::new(),
        Err(error) => error.validation_errors(),
    };
    validation_errors.extend(view_field_errors);
    validation_errors.extend(rule_validation_errors(app.as_ref(), &collection));
    if let Some(error) = name_uniqueness_error(app.as_ref(), &collection, None) {
        validation_errors.push(error);
    }
    if !validation_errors.is_empty() {
        return collection_validation_error("Failed to create collection.", validation_errors)
            .into_response();
    }

    if app.collection(&collection.id).is_some() {
        // Go's `validators.UniqueId` reports the duplicate primary key as a
        // regular `data.id` validation error (the collection name check is a
        // separate `data.name` error earlier in the envelope).
        return collection_validation_error(
            "Failed to create collection.",
            vec![
                ValidationError::new(
                    "validation_invalid_or_existing_id",
                    "The model id is invalid or already exists.",
                )
                .at("id"),
            ],
        )
        .into_response();
    }
    if app.collection(&collection.name).is_some() {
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
        return ApiError::not_found_row().into_response();
    };
    let Some(patch) = read_json(request).await else {
        return ApiError::bad_request(
            "Failed to load the submitted data due to invalid formatting.",
        )
        .into_response();
    };

    // Go binds the payload on top of the loaded collection. A body `id` that
    // differs from the stored id makes `Save` re-fetch the collection by the
    // new id: an existing collection yields a `data.id` "Values don't match."
    // validation error, while an unknown id surfaces as a 404 (the save hook's
    // lookup returns `sql.ErrNoRows`).
    if let Some(value) = patch.get("id") {
        match value {
            Value::String(submitted) if submitted == &old.id => {}
            Value::String(submitted) => {
                if app.collection(submitted).is_some() {
                    return collection_validation_error(
                        "Failed to update collection.",
                        vec![
                            ValidationError::new(
                                "validation_values_mismatch",
                                "Values don't match.",
                            )
                            .at("id"),
                        ],
                    )
                    .into_response();
                }
                return ApiError::not_found().into_response();
            }
            Value::Null => return ApiError::not_found().into_response(),
            // Binding a non-string into the model's `id` fails before save.
            _ => {
                return ApiError::bad_request(
                    "Failed to load the submitted data due to invalid formatting.",
                )
                .into_response();
            }
        }
    }

    let mut base = old.to_api_value();
    merge_json(&mut base, patch.clone());

    let mut collection = match Collection::from_api_value(base) {
        Ok(collection) => collection,
        Err(_) => {
            return ApiError::bad_request(
                "Failed to load the submitted data due to invalid formatting.",
            )
            .into_response();
        }
    };
    preserve_auth_secrets(&old, &mut collection, &patch);
    collection.prepare_for_save();
    let view_field_errors = derive_view_fields_for_save(app.as_ref(), &mut collection).await;

    let mut validation_errors = match collection.validate_update(&old) {
        Ok(()) => Vec::new(),
        Err(error) => error.validation_errors(),
    };
    validation_errors.extend(view_field_errors);
    validation_errors.extend(rule_validation_errors(app.as_ref(), &collection));
    if let Some(error) = name_uniqueness_error(app.as_ref(), &collection, Some(&old.id)) {
        validation_errors.push(error);
    }
    if !validation_errors.is_empty() {
        return collection_validation_error("Failed to update collection.", validation_errors)
            .into_response();
    }

    // A rename must not collide with another collection (defensive: the
    // validation above already turns it into a `data.name` error).
    if collection.name != old.name && app.collection(&collection.name).is_some() {
        return ApiError::bad_request("Failed to update collection.").into_response();
    }

    match app.save_collection(&mut collection, Some(&old)).await {
        Ok(()) => {
            // Go's `OnCollectionUpdate` hook detaches every live client of an
            // auth collection whose `authToken.secret` changed (all existing
            // JWTs are signed with that secret, so they are invalid anyway).
            //
            // Compare **after** the save: `save_collection` applies PocketBase's
            // collection save hooks, and an `authRule` change rotates the secret
            // there. Comparing the pre-save options misses that rotation and
            // leaves the live realtime clients authenticated (finding F5).
            let auth_secret_rotated = auth_token_secret(&old) != auth_token_secret(&collection);
            if auth_secret_rotated {
                crate::records::unset_clients_auth_for_collection(&app, &collection);
            }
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

/// Returns the collection's auth-token signing secret (empty for non-auth
/// collections).
fn auth_token_secret(collection: &Collection) -> &str {
    collection
        .options
        .as_auth()
        .map(|options| options.auth_token.secret.as_str())
        .unwrap_or_default()
}

async fn delete(State(app): State<Arc<App>>, name: &str) -> Response {
    let Some(collection) = app.collection(name) else {
        return ApiError::not_found_row().into_response();
    };

    if collection.system {
        return ApiError::bad_request("Failed to delete collection").into_response();
    }

    match app.delete_collection(&collection).await {
        Ok(()) => {
            // Go's `OnCollectionAfterDeleteSuccess` hook detaches the live
            // clients authenticated against a deleted auth collection.
            crate::records::unset_clients_auth_for_collection(&app, &collection);
            if let Ok(storage) = app.async_storage() {
                let _ = storage.delete_collection_dir(collection.id.clone()).await;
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

/// API responses redact auth secrets; a PATCH that omits them must not wipe the
/// stored ones, while a PATCH that explicitly submits a new secret must persist
/// it (Go binds the payload on top of the loaded collection, so an omitted
/// field keeps its value and a submitted one replaces it).
fn preserve_auth_secrets(old: &Collection, new: &mut Collection, patch: &Value) {
    let (Ok(old), Ok(new)) = (old.options.as_auth(), new.options.as_auth_mut()) else {
        return;
    };

    if !submitted_secret(patch, "authToken") {
        new.auth_token.secret.clone_from(&old.auth_token.secret);
    }
    if !submitted_secret(patch, "passwordResetToken") {
        new.password_reset_token
            .secret
            .clone_from(&old.password_reset_token.secret);
    }
    if !submitted_secret(patch, "emailChangeToken") {
        new.email_change_token
            .secret
            .clone_from(&old.email_change_token.secret);
    }
    if !submitted_secret(patch, "verificationToken") {
        new.verification_token
            .secret
            .clone_from(&old.verification_token.secret);
    }
    if !submitted_secret(patch, "fileToken") {
        new.file_token.secret.clone_from(&old.file_token.secret);
    }

    if let (Some(new_providers), Some(old_providers)) =
        (&mut new.oauth2.providers, &old.oauth2.providers)
    {
        for provider in new_providers {
            // Submitting a provider without `clientSecret` keeps the stored
            // one; an explicitly submitted secret (non-empty) wins.
            if provider.client_secret.is_empty()
                && let Some(previous) = old_providers.iter().find(|item| item.name == provider.name)
            {
                provider.client_secret.clone_from(&previous.client_secret);
            }
        }
    }
}

/// Derives and installs a view collection's fields from its `viewQuery`, the
/// way Go's `collectionValidator.run` does before validating the collection.
///
/// Explicitly submitted fields are always replaced (Go does the same). A failed
/// derivation reports `viewQuery` (and, when nothing could be derived, the
/// `fields` requirement) instead of persisting a bogus schema.
async fn derive_view_fields_for_save(
    app: &App,
    collection: &mut Collection,
) -> Vec<ValidationError> {
    if !collection.is_view() {
        return Vec::new();
    }

    let query = collection.view_query().to_owned();
    if query.trim().is_empty() {
        // The static validation emits `viewQuery: Cannot be blank.`; views are
        // exempt from its empty-fields check, so mirror Go's derived-fields
        // requirement here.
        collection.fields.clear();
        return vec![ValidationError::required("fields")];
    }

    // Go's `collectionValidator` derives the fields first (keeping the
    // partially derived list on a missing `id`), then runs `DryRunView` for the
    // 10-record id sample check.
    let collections = app.collections();
    let derive_query = query.clone();
    let derived = app
        .db()
        .with_write(move |conn| {
            Ok(ferrobase_core::view_fields::derive_view_fields(
                conn,
                collections.as_slice(),
                &derive_query,
            ))
        })
        .await;

    let derived = match derived {
        Ok(Ok(derived)) => derived,
        Ok(Err(message)) => {
            collection.fields.clear();
            return invalid_view_query_errors(&message);
        }
        Err(error) => {
            collection.fields.clear();
            return invalid_view_query_errors(&error.to_string());
        }
    };

    collection.fields = derived.fields;
    if derived.missing_id {
        return vec![
            ValidationError::new(
                "validation_missing_primary_key",
                "Missing or invalid \"id\" PK field.",
            )
            .at("fields"),
            invalid_view_query_error(ferrobase_core::view_fields::MISSING_ID_COLUMN),
        ];
    }

    // Go's `checkViewQuery` DryRunView validation (empty/duplicated ids).
    match crate::view_query::dry_run(app, &query, 10).await {
        Ok(_) => Vec::new(),
        Err(message) => vec![invalid_view_query_error(&message)],
    }
}

fn invalid_view_query_errors(message: &str) -> Vec<ValidationError> {
    vec![
        ValidationError::required("fields"),
        invalid_view_query_error(message),
    ]
}

fn invalid_view_query_error(message: &str) -> ValidationError {
    ValidationError::new(
        "validation_invalid_view_query",
        format!("Invalid query - {}", sentenized(message.to_owned())),
    )
    .at("viewQuery")
}

/// Reports whether the PATCH body explicitly carries `<option>.secret`.
///
/// The API representation flattens collection options, but the raw `options`
/// object form is accepted too, so both shapes are checked. A JSON `null` is
/// treated as "not submitted" (Go leaves the existing value untouched when
/// unmarshalling `null` into a string).
fn submitted_secret(patch: &Value, option: &str) -> bool {
    let direct = patch.get(option).and_then(|value| value.get("secret"));
    let nested = patch
        .get("options")
        .and_then(|value| value.get(option))
        .and_then(|value| value.get("secret"));
    direct.or(nested).is_some_and(|secret| !secret.is_null())
}

fn collection_error(message: &str, error: ferrobase_core::Error, _app: &App) -> ApiError {
    tracing::debug!(%error, message);
    if let ferrobase_core::Error::Validation(errors) = error {
        return collection_validation_error(message, errors);
    }
    ApiError::bad_request(message)
}

/// Builds PocketBase's nested `data` object from dotted validation paths.
///
/// `options.authToken.secret` becomes
/// `{"authToken":{"secret":{"code":...,"message":...}}}`: Go validates the auth
/// options as their own struct, so the `options` wrapper is not part of the
/// public error keys (`collection_model_auth_options.go`).
fn validation_error_data(errors: &[ValidationError]) -> Value {
    let mut root = serde_json::Map::new();
    for error in errors {
        let parts: Vec<&str> = error
            .path
            .split('.')
            .filter(|part| !part.is_empty())
            .collect();
        let path: &[&str] = parts.strip_prefix(&["options"]).unwrap_or(&parts);
        if path.is_empty() {
            root.insert(String::new(), error.to_json());
            continue;
        }
        insert_validation_error(&mut root, path, error.to_json());
    }
    Value::Object(root)
}

fn insert_validation_error(map: &mut serde_json::Map<String, Value>, path: &[&str], leaf: Value) {
    if path.is_empty() {
        return;
    }
    if path.len() == 1 {
        map.insert(path[0].to_owned(), leaf);
        return;
    }
    let entry = map
        .entry(path[0].to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Value::Object(next) = entry {
        insert_validation_error(next, &path[1..], leaf);
    }
}

fn collection_validation_error(message: &str, errors: Vec<ValidationError>) -> ApiError {
    tracing::debug!(?errors, message);
    ApiError::new(
        StatusCode::BAD_REQUEST,
        message,
        validation_error_data(&errors),
    )
}

/// Ports `collectionValidator.checkUniqueName`.
///
/// `original_id` is the persisted collection id on updates (Go excludes it
/// from the name check) and `None` on creates. The name is compared case
/// insensitively; a name matching an existing collection *id* is a separate
/// `validation_collection_name_id_duplicate` error.
fn name_uniqueness_error(
    app: &App,
    collection: &Collection,
    original_id: Option<&str>,
) -> Option<ValidationError> {
    let name = collection.name.to_lowercase();
    let existing = app.collections();
    if existing
        .iter()
        .any(|other| Some(other.id.as_str()) != original_id && other.name.to_lowercase() == name)
    {
        return Some(
            ValidationError::new(
                "validation_collection_name_exists",
                "Collection name must be unique (case insensitive).",
            )
            .at("name"),
        );
    }
    if existing.iter().any(|other| other.id == collection.name) {
        return Some(
            ValidationError::new(
                "validation_collection_name_id_duplicate",
                "The name must not match an existing collection id.",
            )
            .at("name"),
        );
    }
    None
}

/// Validates the collection API rules and auth option rules.
///
/// PocketBase's `collectionValidator.checkRule` parses every non-empty rule
/// against the collection schema on save. Without this, a typo such as
/// `bad &&` is accepted and the corresponding record endpoint fails later.
fn rule_validation_errors(app: &App, collection: &Collection) -> Vec<ValidationError> {
    let collections = app.collections();
    let mut errors = Vec::new();

    for (name, rule) in [
        ("listRule", &collection.list_rule),
        ("viewRule", &collection.view_rule),
        ("createRule", &collection.create_rule),
        ("updateRule", &collection.update_rule),
        ("deleteRule", &collection.delete_rule),
    ] {
        if let Some(rule) = rule {
            check_rule(&mut errors, collection, collections.as_slice(), rule, name);
        }
    }

    if let Ok(options) = collection.options.as_auth() {
        if let Some(rule) = &options.auth_rule {
            check_rule(
                &mut errors,
                collection,
                collections.as_slice(),
                rule,
                "authRule",
            );
        }
        match &options.manage_rule {
            Some(rule) if rule.is_empty() => {
                errors.push(ValidationError::required("manageRule"));
            }
            Some(rule) => check_rule(
                &mut errors,
                collection,
                collections.as_slice(),
                rule,
                "manageRule",
            ),
            None => {}
        }
        if options.mfa.enabled {
            check_rule(
                &mut errors,
                collection,
                collections.as_slice(),
                &options.mfa.rule,
                "mfa.rule",
            );
        }
    }

    errors
}

fn check_rule(
    errors: &mut Vec<ValidationError>,
    collection: &Collection,
    collections: &[Collection],
    rule: &str,
    path: &str,
) {
    if rule.is_empty() {
        return;
    }
    if let Err(error) = crate::records::validate_rule(collection, collections, rule) {
        errors.push(
            ValidationError::new(
                "validation_invalid_rule",
                format!("Invalid rule. Raw error: {error}"),
            )
            .at(path),
        );
    }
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

    // PocketBase generates one random id per scaffold request and uses it for
    // the default auth indexes, then clears the collection id before returning
    // the templates (`apis/collection.go:collectionScaffolds`). Without the
    // random id every auth scaffold would reuse the empty-name checksum in its
    // index names and the second created auth collection would collide.
    let scaffold_id = ferrobase_auth::random::random_string_with_alphabet(
        10,
        "abcdefghijklmnopqrstuvwxyz0123456789",
    )
    .unwrap_or_else(|_| "scaffold01".to_owned());

    let mut base = ferrobase_schema::Collection::new_base("");
    base.id.clear();
    let mut auth = ferrobase_schema::Collection::new_auth_with_id("", &scaffold_id);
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

/// `PUT /api/collections/import` — imports (upserts) a collections configuration.
///
/// Mirrors PocketBase's `collectionsImport` + `core.ImportCollections`:
/// existing collections are matched by id or name and merged, views are saved
/// after the other collections (their query may reference them), and when
/// `deleteMissing` is set every non-system collection that is not part of the
/// import is removed.
///
/// Like Go's `ImportCollections`, all deletes and saves run inside one
/// transaction (a [`ferrobase_db::TransactionScope`]): if a later collection
/// fails to save, the earlier deletes/saves are rolled back and the in-memory
/// collections cache is left at the last committed state.
pub(crate) async fn import(State(app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::PUT {
        return ApiError::not_found().into_response();
    }
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    let Some(body) = read_json(request).await else {
        return import_load_error();
    };
    let Value::Object(mut body) = body else {
        return import_load_error();
    };

    // encoding/json treats a missing/null `deleteMissing` as false.
    let delete_missing = match body.remove("deleteMissing") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => value,
        Some(_) => return import_load_error(),
    };

    // `validation.Field(&form.Collections, validation.Required)`.
    let items = match body.remove("collections") {
        None | Some(Value::Null) => return import_blank_collections(),
        Some(Value::Array(items)) if items.is_empty() => return import_blank_collections(),
        Some(Value::Array(items)) => items,
        // A non-array value fails to unmarshal into the form's slice.
        Some(_) => return import_load_error(),
    };

    let mut raw_items = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::Object(map) => raw_items.push(Value::Object(map)),
            _ => return import_load_error(),
        }
    }

    match import_collections(&app, raw_items, delete_missing).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

struct PlannedCollection {
    collection: Collection,
    original: Option<Collection>,
}

/// The fully validated, ordered work of an import, ready to be applied.
struct PlannedImport {
    /// Non-system collections removed first (`deleteMissing`), in cache order.
    to_delete: Vec<Collection>,
    /// Imported collections with views last (their query may reference the
    /// other imported collections).
    to_save: Vec<PlannedCollection>,
}

/// Validates the whole payload and plans the import without writing anything.
///
/// Matching, merging, field extension, validation and the rename collision
/// check happen before the transaction starts so a bad payload never touches
/// the database (and the error envelopes stay identical to the previous
/// non-transactional implementation).
async fn import_collections(
    app: &App,
    raw_items: Vec<Value>,
    delete_missing: bool,
) -> Result<(), Response> {
    let planned = plan_import(app, raw_items, delete_missing).await?;

    // The whole apply phase runs on one transaction-scoped connection: a later
    // failure rolls back the earlier deletes and saves. `App::save_collection`
    // and `App::delete_collection` are deliberately not used here because they
    // reload/publish the in-memory collections cache after every write; inside
    // the scope the cache would expose uncommitted rows and would keep them
    // after a rollback. Their `*_without_cache` variants leave the cache
    // untouched and it is reloaded only after the commit (or, defensively,
    // after a rollback/failed commit) below.
    let transaction = match app.db().begin_transaction_scope().await {
        Ok(transaction) => transaction,
        Err(error) => return Err(import_failure(raw_import_error(&error))),
    };

    match transaction.run(apply_import(app, planned)).await {
        Ok(()) => match transaction.commit() {
            Ok(()) => {
                if let Err(error) = app.reload_collections().await {
                    tracing::warn!(%error, "failed to reload collections cache after import");
                }
                // Like Go's per-save `resaveViewsWithChangedFields`, refresh
                // views that were not part of the payload after the schema
                // changes committed.
                if let Err(error) = app.resync_view_fields(&[]).await {
                    tracing::warn!(%error, "failed to resync view fields after import");
                }
                Ok(())
            }
            Err(error) => {
                if let Err(rollback) = transaction.rollback() {
                    tracing::warn!(%rollback, "failed to roll back collections import");
                }
                if let Err(reload) = app.reload_collections().await {
                    tracing::warn!(%reload, "failed to reload collections cache after import");
                }
                Err(import_failure(raw_import_error(&error)))
            }
        },
        Err(response) => {
            if let Err(error) = transaction.rollback() {
                tracing::warn!(%error, "failed to roll back collections import");
            }
            // The cache was not published inside the scope; reload anyway so it
            // can never drift from the committed database state.
            if let Err(error) = app.reload_collections().await {
                tracing::warn!(%error, "failed to reload collections cache after import");
            }
            Err(response)
        }
    }
}

/// Applies the planned deletes and saves on the scoped transaction connection.
async fn apply_import(app: &App, planned: PlannedImport) -> Result<(), Response> {
    // The view field derivation needs the schema as it exists inside the
    // transaction; the in-memory cache is still pre-import here.
    let mut schema = app.collections().as_ref().clone();

    for collection in &planned.to_delete {
        if let Err(error) = app.delete_collection_without_cache(collection).await {
            return Err(import_failure(raw_import_error(&error)));
        }
        schema.retain(|existing| existing.id != collection.id);
    }

    for mut planned in planned.to_save {
        if let Err(error) = app
            .save_collection_with_schema(
                &mut planned.collection,
                planned.original.as_ref(),
                schema.as_slice(),
            )
            .await
        {
            return Err(import_failure(raw_import_error(&error)));
        }
        match schema
            .iter_mut()
            .find(|existing| existing.id == planned.collection.id)
        {
            Some(existing) => *existing = planned.collection,
            None => schema.push(planned.collection),
        }
    }

    Ok(())
}

fn raw_import_error(error: &impl std::fmt::Display) -> String {
    format!("Failed to import the collections configuration. Raw error:\n{error}")
}

// `Response` is axum's own (large) type and is already what every API handler
// returns; boxing it here would only push the indirection into the callers.
#[allow(clippy::result_large_err)]
async fn plan_import(
    app: &App,
    raw_items: Vec<Value>,
    delete_missing: bool,
) -> Result<PlannedImport, Response> {
    let existing = app.collections();
    let mut planned: Vec<PlannedCollection> = Vec::with_capacity(raw_items.len());
    let mut imported_ids = std::collections::HashSet::new();

    for raw in raw_items {
        let identifier = raw
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or_else(|| raw.get("name").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();

        let original = existing
            .iter()
            .find(|collection| collection.id == identifier || collection.name == identifier)
            .cloned();

        // Existing collections are deep-copied and the import payload is
        // unmarshaled on top of them (partial imports keep omitted settings).
        let mut base = match &original {
            Some(collection) => collection.to_db_value(),
            None => json!({}),
        };

        if original.is_some()
            && delete_missing
            && !raw
                .as_object()
                .is_some_and(|object| object.contains_key("fields"))
            && let Value::Object(map) = &mut base
        {
            map.insert("fields".to_owned(), Value::Array(Vec::new()));
        }

        merge_json(&mut base, raw);

        let mut collection = match Collection::from_api_value(base) {
            Ok(collection) => collection,
            Err(error) => {
                return Err(import_failure(format!(
                    "Failed to import the collections configuration. Raw error:\n{error}"
                )));
            }
        };

        if let Some(original) = &original {
            extend_imported_fields(&mut collection, original, delete_missing);
        }

        collection.prepare_for_save();

        // View fields are regenerated from `viewQuery` when the view is saved
        // last, after the collections it references have been created. When the
        // referenced tables already exist we can derive them here too, which
        // matches Go's validator (it ignores the submitted view fields) and
        // lets invalid view rules be checked against the real field list.
        let mut view_fields_derived = false;
        if collection.is_view() {
            let query = collection.view_query().to_owned();
            let collections = app.collections();
            let derived = app
                .db()
                .with_write(move |conn| {
                    Ok(ferrobase_core::view_fields::derive_view_fields(
                        conn,
                        collections.as_slice(),
                        &query,
                    ))
                })
                .await;
            if let Ok(Ok(derived)) = derived {
                collection.fields = derived.fields;
                view_fields_derived = true;
            }
        }
        let mut validation_errors = Vec::new();

        let validation = match &original {
            Some(original) => collection.validate_update(original),
            None => collection.validate(),
        };
        if let Err(error) = validation {
            validation_errors.extend(error.validation_errors());
        }
        // Imports run the same rule parser as regular saves; an invalid rule
        // must reject the whole payload instead of being persisted for a later
        // record request to fail on. Views are validated after their fields are
        // derived from `viewQuery`; validating the stale submitted field list
        // here would falsely reject e.g. `id != ''`.
        if !collection.is_view() || view_fields_derived {
            validation_errors.extend(rule_validation_errors(app, &collection));
        }
        if !validation_errors.is_empty() {
            return Err(import_validation_errors(&collection, validation_errors));
        }

        // Go saves each collection in order, so the second row with a duplicate
        // primary key hits the DB unique constraint and reports the failing
        // collection name.
        if !imported_ids.insert(collection.id.clone()) {
            return Err(import_failure(format!(
                "Failed to import the collections configuration. Raw error:\nfailed to save collection {:?}: constraint failed: UNIQUE constraint failed: _collections.id (1555).",
                collection.name
            )));
        }
        planned.push(PlannedCollection {
            collection,
            original: original.clone(),
        });
    }

    // A rename must not collide with a collection that stays behind.
    for planned in &planned {
        let collides = existing.iter().any(|other| {
            other.name == planned.collection.name
                && other.id != planned.collection.id
                && !(delete_missing && !other.system && !imported_ids.contains(&other.id))
        });
        if collides {
            return Err(import_failure(
                "Failed to import the collections configuration. Raw error:\nsql: UNIQUE constraint failed: _collections.name"
                    .to_owned(),
            ));
        }
    }

    // Delete missing non-system collections before saving imports (a freed
    // name/id can be reused by the imported configuration). The list is
    // snapshotted from the pre-transaction cache; the deletes themselves are
    // applied inside the transaction (see `apply_import`).
    let mut to_delete = Vec::new();
    if delete_missing {
        for collection in existing.iter() {
            if collection.system || imported_ids.contains(&collection.id) {
                continue;
            }
            to_delete.push(collection.clone());
        }
    }

    // Views last: their query may depend on the other imported collections.
    planned.sort_by_key(|planned| planned.collection.is_view());

    Ok(PlannedImport {
        to_delete,
        to_save: planned,
    })
}

/// Merges the existing fields into the imported collection like
/// `core.ImportCollections` does.
///
/// With `deleteMissing` only system fields are kept; otherwise all omitted
/// fields are restored, reusing the existing id when the same name+type is
/// present in the import (to avoid an accidental column drop/recreate).
fn extend_imported_fields(
    collection: &mut Collection,
    original: &Collection,
    delete_missing: bool,
) {
    for field in &original.fields {
        if !field.system && delete_missing {
            continue;
        }
        if collection.field_by_id(&field.id).is_some() {
            continue;
        }
        if let Some(found) = collection.field_mut(&field.name)
            && found.field_type == field.field_type
        {
            found.id = field.id.clone();
            continue;
        }
        collection.add_field(field.clone());
    }
}

/// Mirrors PocketBase's `inflector.Sentenize`: ensures the message ends with
/// sentence punctuation (the API error helper applies this to every message).
fn sentenized(mut message: String) -> String {
    match message.chars().last() {
        Some('.') | Some('!') | Some('?') | None => {}
        Some(_) => message.push('.'),
    }
    message
}

fn import_blank_collections() -> Response {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "An error occurred while validating the submitted data.",
        json!({"collections": {"code": "validation_required", "message": "Cannot be blank."}}),
    )
    .into_response()
}

fn import_load_error() -> Response {
    ApiError::bad_request("An error occurred while loading the submitted data.").into_response()
}

fn import_failure(raw_message: String) -> Response {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "Failed to import collections.",
        json!({
            "collections": {
                "code": "validation_collections_import_failure",
                "message": sentenized(raw_message),
            }
        }),
    )
    .into_response()
}

fn import_validation_errors(collection: &Collection, errors: Vec<ValidationError>) -> Response {
    let mut data = serde_json::Map::new();
    for validation_error in &errors {
        let key = if validation_error.path.is_empty() {
            "collections".to_owned()
        } else {
            validation_error.path.clone()
        };
        data.insert(
            key,
            json!({
                "code": validation_error.code,
                "message": validation_error.message,
            }),
        );
    }

    let serialized =
        serde_json::to_string_pretty(&Value::Object(data)).unwrap_or_else(|_| "{}".to_owned());

    import_failure(format!(
        "Data validations failed for collection {:?} ({}):\n{}",
        collection.name, collection.id, serialized
    ))
}

/// `POST /api/collections/meta/dry-run-view` — executes a candidate view query
/// and returns its inferred fields plus a 10-record sample.
pub(crate) async fn dry_run_view(State(app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::POST {
        return ApiError::not_found().into_response();
    }
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    let Some(body) = read_json(request).await else {
        return ApiError::bad_request("An error occurred while loading the submitted data.")
            .into_response();
    };
    let Some(query) = body.get("query").and_then(Value::as_str) else {
        return ApiError::bad_request("An error occurred while loading the submitted data.")
            .into_response();
    };

    if query.trim().is_empty() {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while validating the submitted data.",
            json!({"query": {"code": "validation_required", "message": "Cannot be blank."}}),
        )
        .into_response();
    }
    if query.chars().count() > 5000 {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while validating the submitted data.",
            json!({
                "query": {
                    "code": "validation_length_too_long",
                    "message": "The length must be no more than 5000.",
                    "params": {"max": 5000, "min": 0},
                }
            }),
        )
        .into_response();
    }

    match crate::view_query::dry_run(&app, query, 10).await {
        Ok(result) => Json(json!({
            "fields": result.fields,
            "sample": result.sample,
        }))
        .into_response(),
        Err(message) => ApiError::bad_request(sentenized(format!(
            "Invalid view query. Raw error: \n{message}"
        )))
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use ferrobase_auth::jwt;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn test_router() -> (Router, Arc<App>, String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-collections-{}-{}-{}",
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

    /// Go's `/api/collections` returns collections in `rowid` (creation) order
    /// when no `?sort` is given, and honours the sort parameter otherwise.
    #[tokio::test]
    async fn collection_list_uses_creation_order_and_honours_sort() {
        let (router, _app, superuser) = test_router().await;

        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections",
            Some(&superuser),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let names: Vec<&str> = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["name"].as_str().expect("name"))
            .collect();
        assert_eq!(
            names,
            [
                "_mfas",
                "_otps",
                "_externalAuths",
                "_authOrigins",
                "_superusers",
                "users"
            ],
            "default order is PocketBase's rowid order"
        );

        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections?sort=name",
            Some(&superuser),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let sorted: Vec<String> = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["name"].as_str().expect("name").to_owned())
            .collect();
        let mut expected = sorted.clone();
        expected.sort();
        assert_eq!(sorted, expected, "?sort=name must be name-ascending");

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections?sort=nosuchfield",
            Some(&superuser),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// An index whose SQL fails on the physical table (unknown column) is a
    /// nested `data.indexes.<i>` validation error, not a bare 400.
    #[tokio::test]
    async fn index_on_unknown_column_is_a_nested_validation_error() {
        let (router, _app, superuser) = test_router().await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "index_unknown_column",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "indexes": [
                    "CREATE INDEX `idx_unknown_col` ON `index_unknown_column` (`nope`)"
                ],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        let error = &body["data"]["indexes"]["0"];
        assert_eq!(
            error["code"], "validation_invalid_index_expression",
            "{body:?}"
        );
        let message = error["message"].as_str().expect("message");
        assert!(
            message.contains("no such column: nope") && message.contains("(1)"),
            "{message}"
        );
        // The failed save must not leave the collection behind.
        assert!(_app.collection("index_unknown_column").is_none());
    }

    /// Family 15: two differently named indexes with the same columns are the
    /// same `CREATE INDEX` definition and must be rejected.
    #[tokio::test]
    async fn duplicate_index_definitions_are_rejected() {
        let (router, _app, superuser) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "duplicate_index_defs",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "indexes": [
                    "CREATE INDEX `idx_one` ON `duplicate_index_defs` (`title` COLLATE NOCASE)",
                    "CREATE INDEX `idx_two` ON `duplicate_index_defs` (`title` COLLATE NOCASE)"
                ],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body["data"]["indexes"]["1"]["code"],
            "validation_duplicated_index_definition"
        );
        assert_eq!(
            body["data"]["indexes"]["1"]["message"],
            "The index definition already exists."
        );
    }

    /// A rule referencing an unknown field renders Go's operand wrapper
    /// (`invalid left operand "x" - unknown field "x"`).
    #[tokio::test]
    async fn unknown_rule_field_reports_go_operand_error() {
        let (router, _app, superuser) = test_router().await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "rule_error_field",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/rule_error_field",
            Some(&superuser),
            Some(json!({"createRule": "nosuchfield = 1"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body["data"]["createRule"]["code"],
            "validation_invalid_rule"
        );
        assert_eq!(
            body["data"]["createRule"]["message"],
            "Invalid rule. Raw error: invalid left operand \"nosuchfield\" - unknown field \"nosuchfield\".",
            "{body:?}"
        );
    }

    /// M2: an explicitly submitted `authToken.secret` is persisted (Go binds
    /// the PATCH over the loaded collection), which invalidates every existing
    /// JWT of that collection and detaches its live realtime clients. A PATCH
    /// that omits the redacted secrets keeps the stored ones.
    #[tokio::test]
    async fn rotating_auth_token_secret_persists_and_revokes_clients() {
        let (router, app, superuser) = test_router().await;

        let (status, collection) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "m2_members",
                "type": "auth",
                "listRule": "",
                "viewRule": "",
                "createRule": "",
                "updateRule": "",
                "deleteRule": "",
                "passwordAuth": {"enabled": true, "identityFields": ["email"]},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{collection}");
        assert!(
            collection["authToken"].get("secret").is_none(),
            "API responses must redact the auth token secret"
        );
        let collection_id = collection["id"].as_str().expect("collection id").to_owned();

        let old_secret = app
            .collection("m2_members")
            .expect("created collection")
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let user_id = "m2user000000001";
        let token_key = "m2_token_key_000000000000000000000000000000000";
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `m2_members`
                        (id, password, tokenKey, email, emailVisibility, verified)
                     VALUES (?1, '', ?2, 'm2@example.com', 1, 1)",
                    [user_id, token_key],
                )?;
                Ok(())
            })
            .await
            .expect("seed auth record");

        let claims = jwt::auth_claims(user_id.to_owned(), collection_id.clone());
        let user_token = jwt::sign_for(
            claims,
            &format!("{token_key}{old_secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign user token");

        // The token authenticates the user and the live client is bound.
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/m2_members/records",
            Some(&user_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let client = ferrobase_realtime::Client::new().shared();
        client.subscribe(["m2_members/*"]);
        client.set_auth(Some(ferrobase_realtime::AuthIdentity::new(
            collection_id.clone(),
            user_id,
        )));
        app.realtime_broker().register(Arc::clone(&client));

        // A PATCH without the redacted secrets keeps the stored values.
        let (status, patched) = send(
            &router,
            Method::PATCH,
            "/api/collections/m2_members",
            Some(&superuser),
            Some(json!({"authToken": {"duration": 123456}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        let stored = app.collection("m2_members").expect("collection");
        let stored_options = stored.options.as_auth().expect("auth options");
        assert_eq!(stored_options.auth_token.duration, 123_456);
        assert_eq!(
            stored_options.auth_token.secret, old_secret,
            "omitting authToken.secret must not wipe the stored secret"
        );
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/m2_members/records",
            Some(&user_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the old token is still valid");

        // Submitting a new secret persists it and revokes every old token.
        let new_secret = "n".repeat(50);
        let (status, patched) = send(
            &router,
            Method::PATCH,
            "/api/collections/m2_members",
            Some(&superuser),
            Some(json!({"authToken": {"secret": new_secret}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert!(
            patched["authToken"].get("secret").is_none(),
            "the rotated secret must stay redacted in the response"
        );

        let stored = app.collection("m2_members").expect("collection");
        let stored_options = stored.options.as_auth().expect("auth options");
        assert_eq!(stored_options.auth_token.secret, new_secret);
        assert_eq!(
            stored_options.auth_token.duration, 123_456,
            "a partial authToken PATCH keeps the other fields"
        );
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/m2_members/records",
            Some(&user_token),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "rotating the secret must invalidate existing tokens"
        );
        assert!(
            client.auth_identity().is_none(),
            "rotating the secret must detach the live realtime client"
        );

        // Go rejects an explicitly submitted invalid secret instead of silently
        // keeping the old one.
        let (status, _) = send(
            &router,
            Method::PATCH,
            "/api/collections/m2_members",
            Some(&superuser),
            Some(json!({"authToken": {"secret": "short"}})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Finding F5: changing `authRule` rotates the auth-token secret inside
    /// `save_collection` (PocketBase's save hook). The handler used to compare
    /// the *pre-save* options and therefore never detached the live realtime
    /// clients even though every existing JWT had just been invalidated.
    #[tokio::test]
    async fn auth_rule_change_rotates_secret_and_detaches_clients() {
        let (router, app, superuser) = test_router().await;

        let (status, collection) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "f5_members",
                "type": "auth",
                "listRule": "",
                "viewRule": "",
                "createRule": "",
                "updateRule": "",
                "deleteRule": "",
                "authRule": "",
                "passwordAuth": {"enabled": true, "identityFields": ["email"]},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{collection}");
        let collection_id = collection["id"].as_str().expect("collection id").to_owned();

        let old_secret = app
            .collection("f5_members")
            .expect("created collection")
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();

        let user_id = "f5user000000001";
        let token_key = "f5_token_key_000000000000000000000000000000000";
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `f5_members`
                        (id, password, tokenKey, email, emailVisibility, verified)
                     VALUES (?1, '', ?2, 'f5@example.com', 1, 1)",
                    [user_id, token_key],
                )?;
                Ok(())
            })
            .await
            .expect("seed auth record");

        let claims = jwt::auth_claims(user_id.to_owned(), collection_id.clone());
        let user_token = jwt::sign_for(
            claims,
            &format!("{token_key}{old_secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign user token");

        let client = ferrobase_realtime::Client::new().shared();
        client.subscribe(["f5_members/*"]);
        client.set_auth(Some(ferrobase_realtime::AuthIdentity::new(
            collection_id.clone(),
            user_id,
        )));
        app.realtime_broker().register(Arc::clone(&client));

        // Changing `authRule` is not an explicit `authToken.secret` patch, so
        // the rotation only happens inside the save hook.
        let (status, patched) = send(
            &router,
            Method::PATCH,
            "/api/collections/f5_members",
            Some(&superuser),
            Some(json!({"authRule": "verified = true"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["authRule"], json!("verified = true"));

        let new_secret = app
            .collection("f5_members")
            .expect("collection")
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        assert_ne!(
            new_secret, old_secret,
            "changing authRule must rotate the auth token secret"
        );

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/f5_members/records",
            Some(&user_token),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the rotated secret must invalidate the old JWT"
        );
        assert!(
            client.auth_identity().is_none(),
            "the rotated secret must detach the live realtime client"
        );
    }

    async fn send(
        router: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        let body = match body {
            Some(value) => {
                builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = router
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    async fn stored_view_fields(app: &App, id: &str) -> Vec<Value> {
        let id = id.to_owned();
        let raw: String = app
            .db()
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT fields FROM _collections WHERE id = ?1",
                    [&id],
                    |row| row.get(0),
                )
            })
            .await
            .expect("stored view fields");
        serde_json::from_str(&raw).expect("stored fields json")
    }

    fn field_by_name<'a>(fields: &'a [Value], name: &str) -> &'a Value {
        fields
            .iter()
            .find(|field| field["name"] == name)
            .unwrap_or_else(|| panic!("missing field {name} in {fields:?}"))
    }

    #[tokio::test]
    async fn create_view_derives_and_clones_source_fields() {
        let (router, app, token) = test_router().await;

        let (status, _posts) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "posts",
                "type": "base",
                "fields": [
                    {"name": "title", "type": "text", "required": true, "max": 200, "min": 1},
                    {"name": "count", "type": "number"},
                    {"name": "slug", "type": "text", "hidden": true}
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // The submitted `fields` (and even an invalid one) must be ignored and
        // replaced by the fields derived from the query, like Go.
        let (status, view) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "derived_view",
                "type": "view",
                "viewQuery": "select id, title, count, slug from posts",
                "fields": [{"name": "bogus", "type": "text"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");

        let fields = view["fields"].as_array().expect("fields array");
        let names: Vec<&str> = fields
            .iter()
            .map(|field| field["name"].as_str().expect("field name"))
            .collect();
        assert_eq!(names, ["id", "title", "count", "slug"], "{view}");

        let id = field_by_name(fields, "id");
        assert_eq!(id["id"], "text3208210256");
        assert_eq!(id["type"], "text");
        assert_eq!(id["system"], true);
        assert_eq!(id["required"], true);
        assert_eq!(id["primaryKey"], true);

        let title = field_by_name(fields, "title");
        let title_id = title["id"].as_str().expect("title field id");
        assert!(
            title_id.starts_with("_clone_"),
            "cloned fields get a `_clone_` id: {title:?}"
        );
        assert_eq!(title["type"], "text");
        assert_eq!(title["max"], 200);
        assert_eq!(title["min"], 1);
        assert_eq!(title["required"], true);

        assert_eq!(field_by_name(fields, "count")["type"], "number");
        assert_eq!(field_by_name(fields, "slug")["hidden"], true);

        // The API response and the persisted `_collections` row agree.
        let (status, fetched) = send(
            &router,
            Method::GET,
            "/api/collections/derived_view",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["fields"], view["fields"]);

        let stored = stored_view_fields(&app, view["id"].as_str().expect("view id")).await;
        assert_eq!(stored.as_slice(), fields);
    }

    #[tokio::test]
    async fn base_field_change_resyncs_dependent_view_fields() {
        let (router, app, token) = test_router().await;

        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "resync_posts",
                "type": "base",
                "fields": [{"name": "title", "type": "text", "required": true, "max": 200, "min": 1}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, view) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "resync_view",
                "type": "view",
                "viewQuery": "select id, title from resync_posts"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        let title_id = view["fields"][1]["id"]
            .as_str()
            .expect("initial title id")
            .to_owned();
        assert_eq!(view["fields"][1]["max"], 200);

        // Changing the base field must resave the dependent view so its cloned
        // field follows (Go's `resaveViewsWithChangedFields`).
        let (status, _) = send(
            &router,
            Method::PATCH,
            "/api/collections/resync_posts",
            Some(&token),
            Some(json!({
                "fields": [{"name": "title", "type": "text", "required": false, "max": 120, "min": 0}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, updated) = send(
            &router,
            Method::GET,
            "/api/collections/resync_view",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let title = field_by_name(updated["fields"].as_array().expect("fields"), "title");
        assert_eq!(title["max"], 120, "{updated}");
        assert_eq!(title["min"], 0, "{updated}");
        assert_eq!(title["required"], false, "{updated}");
        // Go regenerates the `_clone_*` id on every view save.
        assert_ne!(title["id"].as_str().expect("updated title id"), title_id);

        let stored = stored_view_fields(&app, updated["id"].as_str().expect("view id")).await;
        assert_eq!(
            field_by_name(&stored, "title")["max"],
            120,
            "persisted row must follow the resync: {stored:?}"
        );

        // The cached collection exposed by the app follows as well.
        let cached = app.collection("resync_view").expect("cached view");
        assert_eq!(
            cached
                .field("title")
                .expect("cached title")
                .as_text()
                .unwrap()
                .max,
            120
        );
    }

    #[tokio::test]
    async fn update_view_rederives_fields_from_the_new_query() {
        let (router, _app, token) = test_router().await;

        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "update_posts",
                "type": "base",
                "fields": [
                    {"name": "title", "type": "text", "required": true, "max": 200},
                    {"name": "count", "type": "number"}
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "update_view",
                "type": "view",
                "viewQuery": "select id, title from update_posts"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, updated) = send(
            &router,
            Method::PATCH,
            "/api/collections/update_view",
            Some(&token),
            Some(json!({"viewQuery": "select id, title, count from update_posts"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        let names: Vec<&str> = updated["fields"]
            .as_array()
            .expect("fields")
            .iter()
            .map(|field| field["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, ["id", "title", "count"]);

        // An explicit fields payload is ignored; the query keeps winning.
        let (status, ignored) = send(
            &router,
            Method::PATCH,
            "/api/collections/update_view",
            Some(&token),
            Some(json!({"fields": [{"name": "junk", "type": "text"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ignored}");
        assert!(
            !ignored["fields"]
                .as_array()
                .expect("fields")
                .iter()
                .any(|field| field["name"] == "junk"),
            "submitted view fields must be ignored: {ignored}"
        );
    }

    #[tokio::test]
    async fn invalid_view_query_is_rejected_with_go_envelope() {
        let (router, _app, token) = test_router().await;

        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "bad_view_posts",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        for (query, expected, fields_code) in [
            (
                "SELECT title FROM bad_view_posts",
                "missing required id column",
                // Go keeps the partially derived fields, so the id PK check
                // reports the missing primary key rather than an empty list.
                "validation_missing_primary_key",
            ),
            (
                "SELECT * FROM bad_view_posts",
                "wildcard columns",
                "validation_required",
            ),
            (
                "SELECT id FROM bad_view_posts; DELETE FROM bad_view_posts",
                "multiple statements",
                "validation_required",
            ),
        ] {
            let (status, body) = send(
                &router,
                Method::POST,
                "/api/collections",
                Some(&token),
                Some(json!({"name": "bad_view", "type": "view", "viewQuery": query})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
            assert_eq!(
                body["data"]["fields"]["code"], fields_code,
                "{query}: {body}"
            );
            assert_eq!(
                body["data"]["viewQuery"]["code"], "validation_invalid_view_query",
                "{query}: {body}"
            );
            assert!(
                body["data"]["viewQuery"]["message"]
                    .as_str()
                    .expect("viewQuery message")
                    .contains(expected),
                "{query}: {body}"
            );
        }

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "empty_view", "type": "view", "viewQuery": ""})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"]["fields"]["code"], "validation_required");
        assert_eq!(body["data"]["viewQuery"]["code"], "validation_required");
    }

    #[tokio::test]
    async fn import_requires_superuser() {
        let (router, _app, _token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            None,
            Some(json!({"collections": [{"name": "x", "type": "base"}]})),
        )
        .await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["status"], 401);
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn import_basic_collection() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "imported_basic",
                    "type": "base",
                    "fields": [{"name": "title", "type": "text"}]
                }]
            })),
        )
        .await;

        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        assert_eq!(body, Value::Null);

        let (status, collection) = send(
            &router,
            Method::GET,
            "/api/collections/imported_basic",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(collection["name"], "imported_basic");
        assert_eq!(collection["type"], "base");
        let names: Vec<&str> = collection["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"id"));
        assert!(names.contains(&"title"));

        // A second import updates the existing collection in place.
        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "id": collection["id"],
                    "fields": [
                        {"name": "title", "type": "text"},
                        {"name": "body", "type": "text"}
                    ]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (_, updated) = send(
            &router,
            Method::GET,
            "/api/collections/imported_basic",
            Some(&token),
            None,
        )
        .await;
        let names: Vec<&str> = updated["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"body"));
    }

    #[tokio::test]
    async fn import_delete_missing_keeps_system_collections() {
        let (router, _app, token) = test_router().await;
        let _ = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {"name": "keep_me", "type": "base"},
                    {"name": "remove_me", "type": "base"}
                ]
            })),
        )
        .await;

        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{"name": "keep_me", "type": "base"}],
                "deleteMissing": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/remove_me",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/keep_me",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/_superusers",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn import_empty_collections_is_rejected() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({"collections": []})),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "An error occurred while validating the submitted data.",
                "data": {
                    "collections": {
                        "code": "validation_required",
                        "message": "Cannot be blank."
                    }
                }
            })
        );
    }

    #[tokio::test]
    async fn dry_run_view_requires_superuser() {
        let (router, _app, _token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            None,
            Some(json!({"query": "select 1 as id"})),
        )
        .await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn dry_run_view_returns_fields_and_sample() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": "select 1 as id"})),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["fields"],
            json!([{
                "autogeneratePattern": "",
                "help": "",
                "hidden": false,
                "id": "text3208210256",
                "max": 0,
                "min": 0,
                "name": "id",
                "pattern": "^[a-z0-9]+$",
                "presentable": false,
                "primaryKey": true,
                "required": true,
                "system": true,
                "type": "text"
            }])
        );
        assert_eq!(body["sample"][0]["id"], "1");
        assert!(
            body["sample"][0]["collectionName"]
                .as_str()
                .unwrap()
                .starts_with("temp_view_")
        );
        assert!(
            body["sample"][0]["collectionId"]
                .as_str()
                .unwrap()
                .starts_with("pbc_")
        );
    }

    #[tokio::test]
    async fn dry_run_view_clones_referenced_collection_fields() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": "select id, users.email as mail from users"})),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["fields"][1]["name"], "mail");
        assert_eq!(body["fields"][1]["type"], "email");
        assert!(
            body["fields"][1]["id"]
                .as_str()
                .unwrap()
                .starts_with("_clone_")
        );
    }

    #[tokio::test]
    async fn dry_run_view_requires_id_column() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": "select 1 as foo"})),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["status"], 400);
        assert_eq!(body["data"], json!({}));
        assert_eq!(
            body["message"],
            "Invalid view query. Raw error: \nmissing required id column (you can use `(ROW_NUMBER() OVER()) as id` if you don't have one)."
        );
    }

    #[tokio::test]
    async fn dry_run_view_rejects_invalid_query() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": "select 1 as id from does_not_exist"})),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"], json!({}));
        let message = body["message"].as_str().unwrap();
        assert!(message.starts_with("Invalid view query. Raw error: \n"));
        assert!(message.contains("no such table"));
    }

    #[tokio::test]
    async fn dry_run_view_rejects_empty_query() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": ""})),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "An error occurred while validating the submitted data.",
                "data": {
                    "query": {
                        "code": "validation_required",
                        "message": "Cannot be blank."
                    }
                }
            })
        );
    }

    #[tokio::test]
    async fn import_view_regenerates_fields_from_query() {
        let (router, app, token) = test_router().await;
        // The view is listed first and its query exposes `name` and `shout`,
        // neither of which is part of the (stale) view payload. The base
        // collection is saved first because views are reordered last.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {
                        "name": "view_people_view",
                        "type": "view",
                        "viewQuery": "select id, name, cast(upper(name) as text) as shout from view_people",
                        "viewRule": "id != ''",
                        "fields": [{"name": "stale", "type": "text"}]
                    },
                    {
                        "name": "view_people",
                        "type": "base",
                        "fields": [{"name": "name", "type": "text"}]
                    }
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

        let (status, view) = send(
            &router,
            Method::GET,
            "/api/collections/view_people_view",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let fields = view["fields"].as_array().unwrap();
        let names: Vec<&str> = fields
            .iter()
            .map(|field| field["name"].as_str().unwrap())
            .collect();
        // `name` and `shout` are only exposed by the query.
        assert!(names.contains(&"name"), "{names:?}");
        assert!(names.contains(&"shout"), "{names:?}");
        // The payload fields are regenerated, not merged.
        assert!(!names.contains(&"stale"), "{names:?}");
        let shout = fields
            .iter()
            .find(|field| field["name"] == "shout")
            .expect("shout field");
        assert_eq!(shout["type"], "text");
        assert!(!shout["id"].as_str().unwrap().is_empty());

        // The cache published after the commit contains the regenerated fields.
        let cached = app
            .collection("view_people_view")
            .expect("view collection cached");
        assert!(cached.field("shout").is_some());
        assert!(cached.field("stale").is_none());
        assert_cache_matches_database(&app).await;
    }

    /// When a view query only references already existing tables, import
    /// derives its fields before validation: stale submitted field options are
    /// ignored and view rules are checked against the derived columns.
    #[tokio::test]
    async fn import_view_with_existing_table_uses_derived_fields() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "import_view_source",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        let payload = json!({
            "collections": [{
                "name": "import_view_derived",
                "type": "view",
                "viewQuery": "select id, title as name from import_view_source",
                "viewRule": "id != ''",
                "fields": [{
                    "name": "stale",
                    "type": "number",
                    "min": 100,
                    "max": -5
                }]
            }]
        });
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");

        let (status, view) = send(
            &router,
            Method::GET,
            "/api/collections/import_view_derived",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view:?}");
        let fields: Vec<&str> = view["fields"]
            .as_array()
            .expect("fields")
            .iter()
            .map(|field| field["name"].as_str().expect("field name"))
            .collect();
        assert!(fields.contains(&"name"), "{fields:?}");
        assert!(!fields.contains(&"stale"), "{fields:?}");

        let mut bad_rule = payload;
        bad_rule["collections"][0]["name"] = json!("import_view_bad_rule");
        bad_rule["collections"][0]["viewRule"] = json!("(((");
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(bad_rule),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert!(
            body["data"]["collections"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("Invalid rule")),
            "{body:?}"
        );
    }

    #[tokio::test]
    async fn import_failure_rolls_back_earlier_saves() {
        let (router, app, token) = test_router().await;
        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "rollback_keep",
                    "type": "base",
                    "fields": [{"name": "title", "type": "text"}]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // The base collection is saved first, then the view (views are saved
        // last) fails to execute because its query targets a missing table.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {
                        "name": "rollback_new",
                        "type": "base",
                        "fields": [{"name": "title", "type": "text"}]
                    },
                    {
                        "name": "rollback_broken_view",
                        "type": "view",
                        "viewQuery": "select id from rollback_missing_table"
                    }
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["code"],
            "validation_collections_import_failure"
        );

        // The earlier save was rolled back in the database...
        let exists: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'rollback_new'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("table lookup");
        assert_eq!(exists, 0, "rollback_new table must be rolled back");
        let row: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM _collections WHERE name IN ('rollback_new', 'rollback_broken_view')",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("collection row lookup");
        assert_eq!(row, 0);
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/rollback_new",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // ...and the cache still reflects the committed state.
        assert!(app.collection("rollback_new").is_none());
        assert!(app.collection("rollback_broken_view").is_none());
        assert!(app.collection("rollback_keep").is_some());
        assert_cache_matches_database(&app).await;
    }

    #[tokio::test]
    async fn import_delete_missing_rolls_back_deletes() {
        let (router, app, token) = test_router().await;
        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "victim",
                    "type": "base",
                    "fields": [{"name": "name", "type": "text"}]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `victim` (id, name) VALUES ('victimrec1', 'kept')",
                    [],
                )
            })
            .await
            .expect("insert victim record");

        // deleteMissing removes `victim` first; the duplicate collection name
        // then fails while saving (UNIQUE/table collision), rolling back the
        // delete and the first save.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {
                        "id": "rollback_dup_one",
                        "name": "rollback_dup",
                        "type": "base",
                        "fields": [{"name": "title", "type": "text"}]
                    },
                    {
                        "id": "rollback_dup_two",
                        "name": "rollback_dup",
                        "type": "base",
                        "fields": [{"name": "title", "type": "text"}]
                    }
                ],
                "deleteMissing": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["code"],
            "validation_collections_import_failure"
        );

        // The deleted collection, its table and its rows are restored.
        let (status, victim) = send(
            &router,
            Method::GET,
            "/api/collections/victim",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{victim}");
        assert_eq!(victim["name"], "victim");
        let record: String = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT name FROM `victim` WHERE id = 'victimrec1'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("victim record restored");
        assert_eq!(record, "kept");

        // Neither duplicate survives, and the cache matches the database.
        assert!(app.collection("rollback_dup").is_none());
        assert!(app.collection("victim").is_some());
        assert_cache_matches_database(&app).await;
    }

    #[tokio::test]
    async fn rejects_invalid_api_rules_with_field_errors() {
        let (router, app, token) = test_router().await;

        // A malformed rule is rejected on create with the same `data` shape the
        // dashboard uses to render the inline field error.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "rules_bad_create",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "listRule": "bad &&"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Failed to create collection.");
        assert_eq!(body["data"]["listRule"]["code"], "validation_invalid_rule");
        assert!(
            body["data"]["listRule"]["message"]
                .as_str()
                .unwrap()
                .contains("Invalid rule"),
            "{body}"
        );
        assert!(app.collection("rules_bad_create").is_none());

        // Valid rules still save, and an invalid update leaves the stored rule
        // untouched.
        let (status, created) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "rules_valid",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "listRule": "title != ''"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");

        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/rules_valid",
            Some(&token),
            Some(json!({"listRule": "title = "})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["data"]["listRule"]["code"], "validation_invalid_rule");

        let (_, stored) = send(
            &router,
            Method::GET,
            "/api/collections/rules_valid",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(stored["listRule"], "title != ''");

        // Auth option rules are validated too (`authRule`/`manageRule`).
        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/users",
            Some(&token),
            Some(json!({"authRule": "bad &&"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["data"]["authRule"]["code"], "validation_invalid_rule");
    }

    #[tokio::test]
    async fn scaffolds_use_unique_auth_index_names_and_create_twice() {
        let (router, _app, token) = test_router().await;

        let (status, first) = send(
            &router,
            Method::GET,
            "/api/collections/meta/scaffolds",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let (status, second) = send(
            &router,
            Method::GET,
            "/api/collections/meta/scaffolds",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second}");

        assert_eq!(first["auth"]["id"], "");
        assert_ne!(
            first["auth"]["indexes"], second["auth"]["indexes"],
            "each scaffold request must use a fresh temporary id for index names"
        );

        // Both templates must be usable one after another: reusing the
        // empty-name checksum made the second POST fail with
        // "index idx_tokenKey_... already exists".
        for (index, scaffold) in [first, second].into_iter().enumerate() {
            let name = format!("scaffold_auth_{index}");
            let mut body = scaffold["auth"].clone();
            body["name"] = json!(name);
            // The dashboard rewrites the empty template table name in the
            // default indexes when the collection name is entered.
            if let Some(indexes) = body["indexes"].as_array_mut() {
                for raw in indexes {
                    if let Some(sql) = raw.as_str() {
                        *raw = json!(sql.replace("ON ``", &format!("ON `{name}`")));
                    }
                }
            }
            let (status, created) = send(
                &router,
                Method::POST,
                "/api/collections",
                Some(&token),
                Some(body),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "auth create {index}: {created}");
            assert_eq!(created["name"], name);
        }
    }

    /// Reloads the cache from `_collections` and asserts it matches the
    /// snapshot that was already published.
    async fn assert_cache_matches_database(app: &App) {
        let mut published: Vec<String> = app
            .collections()
            .iter()
            .map(|collection| format!("{}:{}", collection.id, collection.name))
            .collect();
        published.sort();
        let reloaded = app.reload_collections().await.expect("reload collections");
        let mut stored: Vec<String> = reloaded
            .iter()
            .map(|collection| format!("{}:{}", collection.id, collection.name))
            .collect();
        stored.sort();
        assert_eq!(published, stored);
    }

    /// A missing collection row is a `sql.ErrNoRows` lookup in Go; the request
    /// log records the raw driver error while the response stays the generic
    /// 404 envelope.
    #[tokio::test]
    async fn missing_collection_logs_sql_no_rows() {
        let (router, _app, superuser) = test_router().await;

        for method in [Method::GET, Method::PATCH, Method::DELETE] {
            let response = router
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method(method.clone())
                        .uri("/api/collections/nope")
                        .header(axum::http::header::AUTHORIZATION, &superuser)
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method}");
            let details = response
                .extensions()
                .get::<crate::error::ErrorLogData>()
                .map(|log| log.details.clone())
                .unwrap_or(Value::Null);
            assert_eq!(details, json!("sql: no rows in result set"), "{method}");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({
                    "status": 404,
                    "message": "The requested resource wasn't found.",
                    "data": {},
                }),
                "{method}"
            );
        }
    }

    /// Family 12: a PATCH body `id` different from the stored id makes Go's
    /// save hook fail its lookup (404), unless the id belongs to another
    /// collection (then the id-equality validator reports 400).
    #[tokio::test]
    async fn collection_patch_body_id_matches_go() {
        let (router, _app, token) = test_router().await;
        let (status, first) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "patch_id_one", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first:?}");
        let first_id = first["id"].as_str().expect("id").to_owned();

        let (status, second) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "patch_id_two", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second:?}");
        let second_id = second["id"].as_str().expect("id").to_owned();

        for body in [
            json!({"id": "differentid1234"}),
            json!({"id": ""}),
            json!({"id": null}),
        ] {
            let (status, error) = send(
                &router,
                Method::PATCH,
                "/api/collections/patch_id_one",
                Some(&token),
                Some(body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body} -> {error:?}");
            assert_eq!(
                error["message"], "The requested resource wasn't found.",
                "{body}"
            );
        }

        let (status, error) = send(
            &router,
            Method::PATCH,
            "/api/collections/patch_id_one",
            Some(&token),
            Some(json!({"id": second_id})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(error["data"]["id"]["code"], "validation_values_mismatch");
        assert_eq!(error["data"]["id"]["message"], "Values don't match.");

        let (status, error) = send(
            &router,
            Method::PATCH,
            "/api/collections/patch_id_one",
            Some(&token),
            Some(json!({"id": 123})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(
            error["message"],
            "Failed to load the submitted data due to invalid formatting."
        );

        let (status, updated) = send(
            &router,
            Method::PATCH,
            "/api/collections/patch_id_one",
            Some(&token),
            Some(json!({"id": first_id, "name": "patch_id_one"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["id"], json!(first_id));
    }

    /// Family 9/16: Go binds field options into typed structs and only
    /// persists the collection options of the matching type, so an `autodate`
    /// `required`/`min`/`max` and a base `viewQuery`/`authRule` are dropped.
    #[tokio::test]
    async fn unsupported_options_are_not_echoed_or_persisted() {
        let (router, _app, token) = test_router().await;
        let body = json!({
            "name": "option_echo",
            "type": "base",
            "viewQuery": "SELECT",
            "authRule": "",
            "fields": [{
                "name": "ad",
                "type": "autodate",
                "onCreate": true,
                "onUpdate": false,
                "required": true,
                "help": "nope",
                "min": 10,
                "max": 20
            }]
        });
        let (status, created) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        for key in ["viewQuery", "authRule"] {
            assert!(created.get(key).is_none(), "{key} leaked: {created:?}");
        }
        let field = &created["fields"][1];
        for key in ["required", "help", "min", "max"] {
            assert!(field.get(key).is_none(), "{key} leaked: {field:?}");
        }

        // The same shape is returned after a reload from the `_collections`
        // row (i.e. the unsupported keys were not persisted).
        let (status, fetched) = send(
            &router,
            Method::GET,
            "/api/collections/option_echo",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{fetched:?}");
        assert!(fetched.get("viewQuery").is_none(), "{fetched:?}");
        assert!(fetched.get("authRule").is_none(), "{fetched:?}");
    }

    /// Family 11: the duplicate primary key is reported as `data.id`, not as
    /// an empty `data` object.
    #[tokio::test]
    async fn duplicate_collection_id_reports_data_id() {
        let (router, _app, token) = test_router().await;
        let (status, first) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "dup_id_one", "type": "base", "id": "dupid123456789"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first:?}");

        let (status, error) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "dup_id_two", "type": "base", "id": "dupid123456789"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(
            error["data"]["id"]["code"],
            "validation_invalid_or_existing_id"
        );
        assert_eq!(
            error["data"]["id"]["message"],
            "The model id is invalid or already exists."
        );
    }

    /// Family 17/22: an import must run the same rule parser as a normal save
    /// and reject duplicate primary keys inside one payload. Otherwise the
    /// Rust side persists a collection Go rejected and a later GET diverges.
    #[tokio::test]
    async fn import_rejects_invalid_rules_and_duplicate_ids() {
        let (router, _app, token) = test_router().await;

        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "import_bad_rule",
                    "type": "base",
                    "listRule": "foo bar"
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert!(
            body["data"]["collections"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("Invalid rule")),
            "{body:?}"
        );

        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {"name": "import_dup_one", "type": "base", "id": "importdupid001"},
                    {"name": "import_dup_two", "type": "base", "id": "importdupid001"}
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body["data"]["collections"]["message"],
            "Failed to import the collections configuration. Raw error:\nfailed to save collection \"import_dup_two\": constraint failed: UNIQUE constraint failed: _collections.id (1555)."
        );

        // The rejected payload did not leave a collection behind.
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/import_dup_one",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// Family 16: Go's view introspection rejects wildcards before touching
    /// the DB, reports the tokenizer balance error for a broken expression, and
    /// validates the generated field names (a duplicated `id` projection
    /// yields SQLite's `id:1`, which is not a valid field name).
    #[tokio::test]
    async fn dry_run_view_reports_go_errors() {
        let (router, _app, token) = test_router().await;
        let cases = [
            (
                "SELECT * FROM missing_table_xyz",
                "Invalid view query. Raw error: \nwildcard columns (*) are not supported - manually type the collection field names you want the view query to have.",
            ),
            (
                "SELECT ( FROM",
                "Invalid view query. Raw error: \nunbalanced parenthesis or quoted expression: \"( FROM\".",
            ),
            (
                "SELECT id, id FROM _superusers",
                "Invalid view query. Raw error: \ninvalid field \"id:1\" (1): name: must be in a valid format.",
            ),
        ];
        for (query, expected) in cases {
            let (status, body) = send(
                &router,
                Method::POST,
                "/api/collections/meta/dry-run-view",
                Some(&token),
                Some(json!({"query": query})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body:?}");
            assert_eq!(body["message"], expected, "{query}: {body:?}");
        }
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn patch_preserves_redacted_auth_secrets() {
        let old = Collection::new_auth("members");
        let mut new = old.clone();
        if let Ok(options) = new.options.as_auth_mut() {
            options.auth_token.secret.clear();
            options.verification_token.secret.clear();
        }

        preserve_auth_secrets(&old, &mut new, &json!({}));

        let old = old.options.as_auth().unwrap();
        let new = new.options.as_auth().unwrap();
        assert_eq!(new.auth_token.secret, old.auth_token.secret);
        assert_eq!(new.verification_token.secret, old.verification_token.secret);
    }

    #[test]
    fn patch_persists_explicitly_submitted_auth_secrets() {
        let old = Collection::new_auth("members");
        let mut new = old.clone();
        if let Ok(options) = new.options.as_auth_mut() {
            options.auth_token.secret = "a".repeat(50);
            options.verification_token.secret = "b".repeat(50);
        }

        preserve_auth_secrets(
            &old,
            &mut new,
            &json!({
                "authToken": {"secret": "a".repeat(50)},
                "verificationToken": {"secret": "b".repeat(50)},
            }),
        );

        let new = new.options.as_auth().unwrap();
        assert_eq!(new.auth_token.secret, "a".repeat(50));
        assert_eq!(new.verification_token.secret, "b".repeat(50));
        assert_eq!(
            new.password_reset_token.secret,
            old.options.as_auth().unwrap().password_reset_token.secret
        );
    }
}
