//! Record auth endpoints: password login, token refresh and auth methods.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_auth::jwt;
use ferrobase_auth::password::verify_password;
use ferrobase_core::App;
use ferrobase_schema::{Collection, quote_identifier};
use serde_json::{Value, json};

use crate::auth::{AuthContext, load_token_key};
use crate::error::ApiError;
use crate::records::{expand_record, query_one_by_id};

/// `GET /api/collections/{collection}/auth-methods`
pub(crate) async fn methods(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if request.method() != Method::GET {
        return if request.method() == Method::OPTIONS {
            StatusCode::NO_CONTENT.into_response()
        } else {
            ApiError::not_found().into_response()
        };
    }

    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };
    let Ok(options) = collection.options.as_auth() else {
        return missing_auth_collection();
    };

    let identity_fields = if options.password_auth.enabled {
        options.password_auth.identity_fields.clone()
    } else {
        Vec::new()
    };
    let password_enabled = options.password_auth.enabled;
    let (oauth2, auth_providers) = crate::oauth2_api::auth_methods_oauth2(&options.oauth2);

    Json(json!({
        "password": {
            "identityFields": identity_fields,
            "enabled": password_enabled,
        },
        "oauth2": oauth2,
        "mfa": {
            "enabled": options.mfa.enabled,
            "duration": if options.mfa.enabled { options.mfa.duration } else { 0 },
        },
        "otp": {
            "enabled": options.otp.enabled,
            "duration": if options.otp.enabled { options.otp.duration } else { 0 },
        },
        "authProviders": auth_providers,
        "usernamePassword": password_enabled && identity_fields.iter().any(|f| f == "username"),
        "emailPassword": password_enabled && identity_fields.iter().any(|f| f == "email"),
    }))
    .into_response()
}

/// `POST /api/collections/{collection}/auth-with-password`
pub(crate) async fn with_password(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::POST {
        return ApiError::not_found().into_response();
    }

    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };
    let Ok(options) = collection.options.as_auth() else {
        return missing_auth_collection();
    };
    if !options.password_auth.enabled {
        return ApiError::forbidden(
            "The collection is not configured to allow password authentication.",
        )
        .into_response();
    }

    let expand_spec = query_param(&request, "expand");
    let superuser_ip_ok = crate::auth::superuser_ip_allowed(&app, &request);
    // Go binds the password-auth request context before loading the record and
    // passes the request info (query/headers/body) to the `authRule` check.
    let request_info = crate::records::RequestInfo::from_http(
        &request,
        crate::records::REQUEST_CONTEXT_PASSWORD_AUTH,
    );
    let client_ip = crate::request_log::client_ip(&app, &request).unwrap_or_default();
    let user_agent = request
        .headers()
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();

    // PocketBase's `checkMFA` reads the id from the query string first and
    // falls back to the body (which is parsed below).
    let query_mfa_id = query_param(&request, "mfaId");
    let auth = request.extensions().get::<AuthContext>().cloned();
    let Some(body) = crate::request_body::read_object(request).await else {
        return ApiError::bad_request("An error occurred while loading the submitted data.")
            .into_response();
    };
    let request_info = request_info.with_body(body.clone());

    let identity = body
        .get("identity")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let password = body
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let identity_field = body
        .get("identityField")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let mut data = serde_json::Map::new();
    if identity.is_empty() {
        data.insert(
            "identity".to_owned(),
            json!({"code": "validation_required", "message": "Cannot be blank."}),
        );
    }
    if password.is_empty() {
        data.insert(
            "password".to_owned(),
            json!({"code": "validation_required", "message": "Cannot be blank."}),
        );
    }
    if !data.is_empty() {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while validating the submitted data.",
            Value::Object(data),
        )
        .into_response();
    }

    let mut identity_fields = options.password_auth.identity_fields.clone();
    if !identity_field.is_empty() {
        if identity_field.len() > 255 {
            let mut data = serde_json::Map::new();
            data.insert(
                "identityField".to_owned(),
                json!({
                    "code": "validation_length_out_of_range",
                    "message": "The length must be between 1 and 255.",
                    "params": {"min": 1, "max": 255},
                }),
            );
            return ApiError::new(
                StatusCode::BAD_REQUEST,
                "An error occurred while validating the submitted data.",
                Value::Object(data),
            )
            .into_response();
        }
        if !identity_fields.iter().any(|field| field == identity_field) {
            // Go's `validation.In`: `validation_in_invalid` /
            // "Must be a valid value.".
            let mut data = serde_json::Map::new();
            data.insert(
                "identityField".to_owned(),
                json!({
                    "code": "validation_in_invalid",
                    "message": "Must be a valid value.",
                }),
            );
            return ApiError::new(
                StatusCode::BAD_REQUEST,
                "An error occurred while validating the submitted data.",
                Value::Object(data),
            )
            .into_response();
        }
        identity_fields = vec![identity_field.to_owned()];
    } else if identity_fields.len() > 1
        && identity_fields.first().map(String::as_str) != Some("email")
    {
        identity_fields.sort_by_key(|field| if field == "email" { 0 } else { 1 });
    }

    let table = quote_identifier(&collection.name);
    let mut found: Option<(String, String)> = None;
    for field in &identity_fields {
        let sql = format!("SELECT id, password FROM {table} WHERE {field} = ?1 LIMIT 1");
        let value = identity.to_owned();
        let row = app
            .db()
            .with_conn(move |conn| {
                conn.query_row(&sql, [value], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map(Some)
                .or_else(|err| match err {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })
            })
            .await;
        match row {
            Ok(Some(found_row)) => {
                found = Some(found_row);
                break;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "auth lookup failed");
            }
        }
    }

    let Some((record_id, hash)) = found else {
        return ApiError::bad_request("Failed to authenticate.")
            .with_raw_data(json!("invalid login credentials"))
            .into_response();
    };
    if !verify_password(password, &hash) {
        return ApiError::bad_request("Failed to authenticate.")
            .with_raw_data(json!("invalid login credentials"))
            .into_response();
    }

    if collection.name == "_superusers" && !superuser_ip_ok {
        return ApiError::forbidden("")
            .with_raw_data(json!("superuser IP is not whitelisted"))
            .into_response();
    }

    // Go's `recordAuthResponse` enforces `authRule` before MFA/login alerts.
    if let Err(error) = ensure_auth_rule(
        &app,
        &collection,
        &record_id,
        auth.as_ref(),
        Some(&request_info),
    )
    .await
    {
        return error.into_response();
    }

    // MFA: the OTP is the second factor when a matching `mfaId` is supplied;
    // otherwise PocketBase starts a new MFA session and answers `401 {mfaId}`.
    let mfa_id = match crate::mfa_api::resolve_mfa_id(query_mfa_id, &body) {
        Ok(mfa_id) => mfa_id,
        Err(error) => return error.into_response(),
    };
    match crate::mfa_api::check_mfa(
        &app,
        &collection,
        &record_id,
        ferrobase_auth::mfa::MFA_METHOD_PASSWORD,
        mfa_id.as_deref(),
        auth.as_ref(),
        // Go's `checkMFA` evaluates the rule through `e.RequestInfo()`, so the
        // `password` context plus the real headers/query/body are visible.
        Some(&request_info),
    )
    .await
    {
        Ok(Some(mfa_id)) => {
            // PocketBase writes this response eagerly and aborts the auth
            // response, so the body contains *only* the `mfaId` field.
            return (StatusCode::UNAUTHORIZED, Json(json!({ "mfaId": mfa_id }))).into_response();
        }
        Ok(None) => {}
        Err(error) => return error.into_response(),
    }

    // Go's `recordAuthResponse` tracks the origin and sends the new-location
    // alert after the MFA step and before writing the response.
    if let Err(error) = crate::auth_origins::track_auth_alert(
        &app,
        &collection,
        &record_id,
        &client_ip,
        &user_agent,
    )
    .await
    {
        tracing::warn!(%error, "failed to track auth origin");
    }

    match issue_response(&app, &collection, &record_id, expand_spec.as_deref()).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// `POST /api/collections/{collection}/auth-refresh`
pub(crate) async fn refresh(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::POST {
        return ApiError::not_found().into_response();
    }

    // Go binds this route with `collectionPathRateLimit` (unknown collection ->
    // 404 "Missing or invalid collection context.") followed by
    // `RequireSameCollectionContextAuth` (missing token -> 401, mismatch ->
    // 403) and only then `findAuthCollection` (non-auth -> 404 auth context).
    let Some(collection) = app.collection(&name) else {
        return ApiError::not_found_with("Missing or invalid collection context.").into_response();
    };

    let Some(auth) = request.extensions().get::<AuthContext>().cloned() else {
        return ApiError::unauthorized("The request requires valid record authorization token.")
            .into_response();
    };
    if auth.record.collection_id != collection.id {
        return ApiError::forbidden(format!(
            "The request requires auth record from {} collection.",
            auth.record.collection_name
        ))
        .into_response();
    }
    if !matches!(
        collection.collection_type,
        ferrobase_schema::CollectionType::Auth
    ) {
        return missing_auth_collection();
    }

    let expand_spec = query_param(&request, "expand");
    // Go's `recordAuthRefresh` re-runs `recordAuthResponse`, which enforces the
    // collection `authRule` (a valid token is not enough after the record stops
    // satisfying it, e.g. an unverified user).
    let request_info =
        crate::records::RequestInfo::from_http(&request, crate::records::REQUEST_CONTEXT_DEFAULT);
    if let Err(error) = ensure_auth_rule(
        &app,
        &collection,
        &auth.record.id,
        Some(&auth),
        Some(&request_info),
    )
    .await
    {
        return error.into_response();
    }

    let token = auth.token.clone();
    let refreshable = jwt::verify_unverified(&token, ferrobase_auth::now_unix())
        .ok()
        .and_then(|claims| claims.refreshable)
        .unwrap_or(false);

    let token = if refreshable {
        match issue_token(&app, &collection, &auth.record.id).await {
            Ok(token) => token,
            Err(error) => return error.into_response(),
        }
    } else {
        token
    };

    match record_response(
        &app,
        &collection,
        &auth.record.id,
        token,
        expand_spec.as_deref(),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// `POST /api/collections/{collection}/impersonate/{id}` (superuser only).
pub(crate) async fn impersonate(
    State(app): State<Arc<App>>,
    Path((name, id)): Path<(String, String)>,
    request: Request,
) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::POST {
        return ApiError::not_found().into_response();
    }
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };
    let Ok(options) = collection.options.as_auth() else {
        return missing_auth_collection();
    };
    let expand_spec = query_param(&request, "expand");
    let body = crate::request_body::read_object(request).await;
    let requested = body
        .as_ref()
        .and_then(|body| body.get("duration"))
        .and_then(crate::request_body::as_i64)
        .unwrap_or(0);
    let duration = if requested > 0 {
        requested as u64
    } else if options.auth_token.duration > 0 {
        options.auth_token.duration as u64
    } else {
        432_000
    };

    let token_key = match load_token_key(&app, &collection, &id).await {
        Ok(token_key) => token_key,
        Err(_) => return ApiError::not_found().into_response(),
    };
    let mut claims = jwt::auth_claims(id.clone(), collection.id.clone());
    claims.refreshable = Some(false);
    let token = match jwt::sign_for(
        claims,
        &format!("{token_key}{}", options.auth_token.secret),
        Duration::from_secs(duration),
        ferrobase_auth::now_unix(),
    ) {
        Ok(token) => token,
        Err(_) => {
            return ApiError::internal("Failed to generate static auth token").into_response();
        }
    };

    match record_response(&app, &collection, &id, token, expand_spec.as_deref()).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

pub(crate) async fn issue_response(
    app: &App,
    collection: &Collection,
    record_id: &str,
    expand: Option<&str>,
) -> Result<Response, ApiError> {
    let token = issue_token(app, collection, record_id).await?;
    record_response(app, collection, record_id, token, expand).await
}

pub(crate) async fn issue_token(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Result<String, ApiError> {
    let options = collection
        .options
        .as_auth()
        .map_err(|_| ApiError::internal("Failed to create auth token."))?;
    let token_key = load_token_key(app, collection, record_id)
        .await
        .map_err(|_| ApiError::internal("Failed to create auth token."))?;
    let duration = if options.auth_token.duration > 0 {
        options.auth_token.duration as u64
    } else {
        432_000
    };

    let claims = jwt::auth_claims(record_id.to_owned(), collection.id.clone());
    jwt::sign_for(
        claims,
        &format!("{token_key}{}", options.auth_token.secret),
        Duration::from_secs(duration),
        ferrobase_auth::now_unix(),
    )
    .map_err(|_| ApiError::internal("Failed to create auth token."))
}

pub(crate) async fn record_response(
    app: &App,
    collection: &Collection,
    record_id: &str,
    token: String,
    expand: Option<&str>,
) -> Result<Response, ApiError> {
    let id = record_id.to_owned();
    let collection_for_query = Arc::new(collection.clone());
    let record = app
        .db()
        .with_conn(move |conn| query_one_by_id(conn, &collection_for_query, &id))
        .await
        .map_err(|_| ApiError::internal("Something went wrong while processing your request."))?;

    let Some(mut record) = record else {
        return Err(ApiError::not_found());
    };
    record.insert("collectionId".to_owned(), json!(collection.id));
    record.insert("collectionName".to_owned(), json!(collection.name));
    if let Some(expand) = expand {
        // Go's `recordAuthResponse` expands with the just-authenticated record
        // as `requestInfo.Auth`, so the target view rules see that user.
        let auth = AuthContext {
            record: crate::auth::AuthRecord {
                id: record_id.to_owned(),
                collection_id: collection.id.clone(),
                collection_name: collection.name.clone(),
            },
            token: token.clone(),
        };
        expand_record(app, collection, &mut record, expand, Some(&auth), None).await;
    }

    // The authenticated record is always serialized as its own owner: the
    // email is visible even when `emailVisibility` is disabled, and hidden
    // fields are exported only for superusers.
    let record = crate::record_visibility::visible_record_for_owner(
        collection,
        &record,
        collection.name == "_superusers",
    );

    Ok(Json(json!({
        "token": token,
        "record": Value::Object(record),
    }))
    .into_response())
}

pub(crate) fn auth_collection(app: &App, name: &str) -> Option<Arc<Collection>> {
    let collection = app.collection(name)?;
    if !matches!(
        collection.collection_type,
        ferrobase_schema::CollectionType::Auth
    ) {
        return None;
    }
    Some(collection)
}

/// Enforces the auth collection `authRule` like Go's `recordAuthResponse`.
///
/// `CanAccessRecord` semantics: superusers bypass, a `nil` rule denies every
/// non-superuser, an empty rule allows everyone, and any other rule must match
/// the authenticated record under the request's macros.
pub(crate) async fn ensure_auth_rule(
    app: &App,
    collection: &Collection,
    record_id: &str,
    auth: Option<&AuthContext>,
    request: Option<&crate::records::RequestInfo>,
) -> Result<(), ApiError> {
    if auth.is_some_and(|auth| auth.record.is_superuser()) {
        return Ok(());
    }

    let rule = collection
        .options
        .as_auth()
        .ok()
        .and_then(|options| options.auth_rule.clone());

    let allowed = match rule {
        None => false,
        Some(rule) if rule.is_empty() => true,
        Some(rule) => {
            crate::records::record_satisfies_rule(app, collection, record_id, &rule, auth, request)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "authRule evaluation failed");
                    false
                })
        }
    };

    if allowed {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "The request doesn't satisfy the collection requirements to authenticate.",
        ))
    }
}

pub(crate) fn missing_auth_collection() -> Response {
    ApiError::not_found_with("Missing or invalid auth collection context.").into_response()
}

/// Resolves an auth collection the way Go's collection-path middleware does.
///
/// An *unknown* collection is rejected by `collectionPathRateLimit` /
/// `dynamicCollectionBodyLimit` with `Missing or invalid collection context.`
/// before the auth handler runs; only a collection that exists but is not an
/// auth collection reaches `findAuthCollection`'s
/// `Missing or invalid auth collection context.`
pub(crate) fn missing_auth_collection_context(app: &App, name: &str) -> Response {
    if app.collection(name).is_some() {
        missing_auth_collection()
    } else {
        ApiError::not_found_with("Missing or invalid collection context.").into_response()
    }
}

pub(crate) fn query_param(request: &Request, name: &str) -> Option<String> {
    request.uri().query()?.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| value.to_owned())
    })
}
