//! Record auth endpoints: password login, token refresh and auth methods.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_auth::jwt;
use ferrobase_auth::password::verify_password;
use ferrobase_core::{
    App, RecordAuthRefreshRequestEvent, RecordAuthRequestEvent, RecordAuthWithPasswordRequestEvent,
};
use ferrobase_schema::{Collection, quote_identifier};
use http_body::Body as _;
use serde_json::{Map, Value, json};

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
///
/// The identity is resolved once, **before**
/// `on_record_auth_with_password_request` fires; the hook's default chain
/// verifies the record found here. This is deliberate PocketBase parity:
/// Go's `recordAuthWithPassword` calls `findRecordByIdentityField` once and
/// its callback verifies `e.Record`/`e.Password`, never the (possibly
/// rewritten) `Identity`/`IdentityField`. A handler that mutates those two
/// fields therefore cannot switch which row is authenticated — they are
/// informational — and Ferrobase does not re-run the lookup for them. Only
/// `password` (what is compared) and a replaced `record` id (whose stored hash
/// is read) change the outcome.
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

    let found = find_password_auth_record(&app, &collection, identity, &identity_fields).await;

    // PocketBase resolves the record first and then fires
    // `OnRecordAuthWithPasswordRequest` with `Record` possibly nil, before the
    // password comparison and the `authRule` check. The handler may normalize
    // or replace the credentials; the chain's default reads them back and uses
    // the replacement for the verification. A handler that returns without
    // `next()` skips the default: no verification, no token, no write, and the
    // request answers `200 OK` with an empty body.
    let hook = &app.hooks().on_record_auth_with_password_request;
    let hook_record = crate::auth_hooks::load_for_hook(
        &app,
        hook,
        &collection,
        found.as_ref().map(|(record_id, _)| record_id.as_str()),
    )
    .await;
    let default_app = Arc::clone(&app);
    let default_collection = Arc::clone(&collection);
    let default_auth = auth.clone();
    let default_request_info = request_info.clone();
    let default_query_mfa_id = query_mfa_id.clone();
    let default_body = body.clone();
    let default_password = password.to_owned();
    let response = crate::auth_hooks::trigger(
        &app,
        hook,
        &collection,
        || {
            RecordAuthWithPasswordRequestEvent::new(
                (*collection).clone(),
                crate::auth_hooks::actor_from_auth(auth.as_ref()),
                crate::auth_hooks::request_context(auth.as_ref(), Some(&request_info)),
            )
            .with_record(hook_record)
            .with_identity(identity, identity_field)
            .with_password(password)
            .with_request(crate::auth_hooks::hook_request(Some(&request_info)))
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            let auth = default_auth.clone();
            let request_info = default_request_info.clone();
            let query_mfa_id = default_query_mfa_id.clone();
            let body = default_body.clone();
            let expand_spec = expand_spec.clone();
            Box::pin(async move {
                let mut found = found;
                let submitted_password = event
                    .password
                    .clone()
                    .unwrap_or_else(|| default_password.clone());
                // PocketBase's documented use of the event is replacing the
                // found record (custom record lookups). Ferrobase stores only
                // the id + hash of the found row, so a replaced record
                // re-resolves the hash from the row the handler points at.
                let replaced_record_id = event
                    .record
                    .as_ref()
                    .map(|record| record.id().to_owned())
                    .filter(|id| !id.is_empty())
                    .filter(|id| found.as_ref().is_none_or(|(found_id, _)| found_id != id));
                if let Some(record_id) = replaced_record_id {
                    found = password_hash_by_id(&app, &collection, &record_id)
                        .await
                        .map(|hash| (record_id, hash));
                }
                // Deliberate PocketBase parity: the identity lookup ran before
                // the hook fired and the callback verifies `e.Record`, so a
                // handler that rewrites `identity`/`identity_field` does not
                // re-resolve the row (see the `with_password` rustdoc).

                let Some((record_id, hash)) = found else {
                    return Ok(invalid_login_credentials());
                };
                if !verify_password(&submitted_password, &hash) {
                    return Ok(invalid_login_credentials());
                }

                if collection.name == "_superusers" && !superuser_ip_ok {
                    return Ok(ApiError::forbidden("")
                        .with_raw_data(json!("superuser IP is not whitelisted"))
                        .into_response());
                }

                // Go's `recordAuthResponse` enforces `authRule` before MFA/login
                // alerts.
                if let Err(error) = ensure_auth_rule(
                    &app,
                    &collection,
                    &record_id,
                    auth.as_ref(),
                    Some(&request_info),
                )
                .await
                {
                    return Ok(error.into_response());
                }

                // PocketBase's `recordAuthResponse` signs the token first and
                // then fires `OnRecordAuthRequest`, whose default handler runs
                // the MFA decision. The token is therefore issued here so the
                // hook observes the same signed token *before* the MFA step.
                let token = match issue_token(&app, &collection, &record_id).await {
                    Ok(token) => token,
                    Err(error) => return Ok(error.into_response()),
                };
                let hook = &app.hooks().on_record_auth_request;
                let hook_record =
                    crate::auth_hooks::load_for_hook(&app, hook, &collection, Some(&record_id))
                        .await;
                let auth_hook_app = Arc::clone(&app);
                let auth_hook_collection = Arc::clone(&collection);
                let auth_hook_auth = auth.clone();
                let auth_hook_request_info = request_info.clone();
                let auth_hook_query_mfa_id = query_mfa_id.clone();
                let auth_hook_body = body.clone();
                let auth_hook_expand_spec = expand_spec.clone();
                let auth_hook_token = token.clone();
                crate::auth_hooks::trigger(
                    &app,
                    hook,
                    &collection,
                    || {
                        RecordAuthRequestEvent::new(
                            (*collection).clone(),
                            crate::auth_hooks::actor_from_auth(auth.as_ref()),
                            crate::auth_hooks::request_context(auth.as_ref(), Some(&request_info)),
                        )
                        .with_record(hook_record)
                        .with_token(token)
                        .with_request(crate::auth_hooks::hook_request(Some(&request_info)))
                    },
                    move |event| {
                        let app = Arc::clone(&auth_hook_app);
                        let collection = Arc::clone(&auth_hook_collection);
                        let auth = auth_hook_auth.clone();
                        let request_info = auth_hook_request_info.clone();
                        let query_mfa_id = auth_hook_query_mfa_id.clone();
                        let body = auth_hook_body.clone();
                        let expand_spec = auth_hook_expand_spec.clone();
                        let client_ip = client_ip.clone();
                        let user_agent = user_agent.clone();
                        Box::pin(async move {
                            let token = event.token.clone().unwrap_or(auth_hook_token);
                            // MFA: the OTP is the second factor when a matching
                            // `mfaId` is supplied; otherwise PocketBase starts
                            // a new MFA session and answers `401 {mfaId}`.
                            let mfa_id =
                                match crate::mfa_api::resolve_mfa_id(query_mfa_id.clone(), &body) {
                                    Ok(mfa_id) => mfa_id,
                                    Err(error) => return Ok(error.into_response()),
                                };
                            match crate::mfa_api::check_mfa(
                                &app,
                                &collection,
                                &record_id,
                                ferrobase_auth::mfa::MFA_METHOD_PASSWORD,
                                mfa_id.as_deref(),
                                auth.as_ref(),
                                // Go's `checkMFA` evaluates the rule through
                                // `e.RequestInfo()`, so the `password` context
                                // plus the real headers/query/body are visible.
                                Some(&request_info),
                            )
                            .await
                            {
                                Ok(Some(mfa_id)) => {
                                    // PocketBase writes this response eagerly and
                                    // aborts the auth response, so the body
                                    // contains *only* the `mfaId` field.
                                    return Ok((
                                        StatusCode::UNAUTHORIZED,
                                        Json(json!({ "mfaId": mfa_id })),
                                    )
                                        .into_response());
                                }
                                Ok(None) => {}
                                Err(error) => return Ok(error.into_response()),
                            }

                            // Go's `recordAuthResponse` tracks the origin and
                            // sends the new-location alert after the MFA step and
                            // before writing the response.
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

                            match record_response(
                                Arc::clone(&app),
                                &collection,
                                &record_id,
                                token,
                                expand_spec.as_deref(),
                                AuthResponseContext {
                                    auth: auth.as_ref(),
                                    request: Some(&request_info),
                                    auth_hook_fired: true,
                                },
                            )
                            .await
                            {
                                Ok(response) => Ok(response),
                                Err(error) => Ok(error.into_response()),
                            }
                        })
                    },
                )
                .await
            })
        },
    )
    .await;
    match response {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// The `400` PocketBase returns when the identity/password pair is rejected.
///
/// `data` keeps Go's `"invalid login credentials"` raw payload.
fn invalid_login_credentials() -> Response {
    ApiError::bad_request("Failed to authenticate.")
        .with_raw_data(json!("invalid login credentials"))
        .into_response()
}

/// Resolves the auth record + password hash for a submitted identity.
///
/// Mirrors Go's `findRecordByIdentityField` loop over the collection's identity
/// fields, including the "email first" ordering the caller already applied. A
/// query failure is logged and treated as a miss, like the inline lookup did.
async fn find_password_auth_record(
    app: &App,
    collection: &Collection,
    identity: &str,
    identity_fields: &[String],
) -> Option<(String, String)> {
    let table = quote_identifier(&collection.name);
    for field in identity_fields {
        let sql = format!("SELECT id, password FROM {table} WHERE {field} = ?1 LIMIT 1");
        let value = identity.to_owned();
        let row = app
            .db()
            .with_conn_retry(move |conn| {
                conn.query_row(&sql, rusqlite::params![value], |row| {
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
            Ok(Some(found)) => return Some(found),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "auth lookup failed");
            }
        }
    }
    None
}

/// Loads the stored password hash of a record id.
///
/// Used when an `OnRecordAuthWithPasswordRequest` handler replaces `record`
/// with another row: PocketBase verifies against that record's in-memory
/// password, Ferrobase against the hash the row stores.
async fn password_hash_by_id(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Option<String> {
    let sql = format!(
        "SELECT password FROM {} WHERE id = ?1 LIMIT 1",
        quote_identifier(&collection.name)
    );
    let id = record_id.to_owned();
    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, rusqlite::params![id], |row| row.get::<_, String>(0))
                .map(Some)
                .or_else(|err| match err {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "auth record hash lookup failed");
            None
        })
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

    // PocketBase fires `OnRecordAuthRefreshRequest` with the current token
    // before it renews it; a handler error aborts the refresh. The renewal and
    // the response are the chain's default: a handler that returns without
    // `next()` renews nothing and answers `200 OK` with an empty body.
    let hook = &app.hooks().on_record_auth_refresh_request;
    let record_for_hook =
        crate::auth_hooks::load_for_hook(&app, hook, &collection, Some(&auth.record.id)).await;
    let default_app = Arc::clone(&app);
    let default_collection = Arc::clone(&collection);
    let default_auth = auth.clone();
    let default_request_info = request_info.clone();
    let default_expand_spec = expand_spec.clone();
    let response = crate::auth_hooks::trigger(
        &app,
        hook,
        &collection,
        || {
            RecordAuthRefreshRequestEvent::new(
                (*collection).clone(),
                crate::auth_hooks::actor_from_auth(Some(&auth)),
                crate::auth_hooks::request_context(Some(&auth), Some(&request_info)),
            )
            .with_record(record_for_hook)
            .with_token(auth.token.clone())
            .with_request(crate::auth_hooks::hook_request(Some(&request_info)))
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            let auth = default_auth.clone();
            let request_info = default_request_info.clone();
            let expand_spec = default_expand_spec.clone();
            Box::pin(async move {
                // PocketBase's refresh callback renews the token of `e.Record`,
                // so a handler-replaced record is the one that gets the new
                // token. The event is read back after the chain, so a record
                // replacement made after `next()` is honoured too.
                let mut record_id = auth.record.id.clone();
                if let Some(record) = event.record.as_ref()
                    && !record.id().is_empty()
                {
                    record_id = record.id().to_owned();
                }

                let token = auth.token.clone();
                let refreshable = jwt::verify_unverified(&token, ferrobase_auth::now_unix())
                    .ok()
                    .and_then(|claims| claims.refreshable)
                    .unwrap_or(false);

                let token = if refreshable {
                    match issue_token(&app, &collection, &record_id).await {
                        Ok(token) => token,
                        Err(error) => return Ok(error.into_response()),
                    }
                } else {
                    token
                };

                match record_response(
                    app,
                    &collection,
                    &record_id,
                    token,
                    expand_spec.as_deref(),
                    AuthResponseContext {
                        auth: Some(&auth),
                        request: Some(&request_info),
                        auth_hook_fired: false,
                    },
                )
                .await
                {
                    Ok(response) => Ok(response),
                    Err(error) => Ok(error.into_response()),
                }
            })
        },
    )
    .await;
    match response {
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
        // Go registers only POST for this path; GET/HEAD reach the static file
        // catch-all (`File not found.`) and other methods get the generic 404.
        return ApiError::unsupported_method(request.method()).into_response();
    }
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    // The impersonating superuser is the request actor the auth hooks observe.
    let request_auth = request.extensions().get::<AuthContext>().cloned();
    // Go's `recordAuthImpersonate` uses `findAuthCollection`, whose 404 keeps
    // the same `Missing or invalid auth collection context.` message for an
    // unknown name and for an existing non-auth collection.
    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection();
    };
    let Ok(options) = collection.options.as_auth() else {
        return missing_auth_collection();
    };
    let expand_spec = query_param(&request, "expand");
    // Go finds the record before binding the form, so a missing id wins over a
    // malformed body.
    let token_key = match load_token_key(&app, &collection, &id).await {
        Ok(token_key) => token_key,
        Err(_) => return ApiError::not_found().into_response(),
    };
    // `recordImpersonateForm{Duration int64}` + `validation.Min(0)`.
    let requested = match bind_impersonate_duration(request).await {
        Ok(requested) => requested,
        Err(response) => return response,
    };
    if requested < 0 {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            IMPERSONATE_VALIDATE_ERROR,
            json!({
                "duration": {
                    "code": "validation_min_greater_equal_than_required",
                    "message": "Must be no less than 0.",
                    "params": {"threshold": 0},
                }
            }),
        )
        .into_response();
    }
    let duration = if requested > 0 {
        requested as u64
    } else if options.auth_token.duration > 0 {
        options.auth_token.duration as u64
    } else {
        432_000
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

    match record_response(
        Arc::clone(&app),
        &collection,
        &id,
        token,
        expand_spec.as_deref(),
        AuthResponseContext {
            auth: request_auth.as_ref(),
            request: None,
            auth_hook_fired: false,
        },
    )
    .await
    {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// Request metadata threaded into the shared auth response.
///
/// The `on_record_auth_request` hook sees the same actor/request context as the
/// record hooks; `auth_hook_fired` tells [`record_response`] whether the caller
/// already triggered the hook (the password and OTP flows fire it before their
/// MFA step, exactly like PocketBase's `recordAuthResponse`).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AuthResponseContext<'a> {
    /// Request auth of the caller, `None` for an anonymous request.
    pub(crate) auth: Option<&'a AuthContext>,
    /// HTTP request metadata, when the caller has one.
    pub(crate) request: Option<&'a crate::records::RequestInfo>,
    /// `true` when the caller already fired `OnRecordAuthRequest`.
    pub(crate) auth_hook_fired: bool,
}

/// Signs a refreshable record auth token (`authRecord.NewAuthToken()`).
///
/// The token is PocketBase's regular `type: "auth"` JWT signed with
/// `record.tokenKey + collection.authToken.secret`, so it is accepted by
/// `/auth-refresh`, by the record API and by custom routes. Public because a
/// custom login endpoint (for example the PocketBase Telegram plugin flow)
/// needs the same token as [`record_auth_response`] without going through a
/// built-in auth method.
pub async fn issue_token(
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

/// Loads the row an auth response serializes.
///
/// The API helper keys (`collectionId`/`collectionName`) are added exactly like
/// the auth handlers do before serializing the record.
async fn load_auth_record(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Result<Map<String, Value>, ApiError> {
    let id = record_id.to_owned();
    let collection_for_query = Arc::new(collection.clone());
    let record = app
        .db()
        .with_conn_retry(move |conn| query_one_by_id(conn, &collection_for_query, &id))
        .await
        .map_err(|_| ApiError::internal("Something went wrong while processing your request."))?;

    let Some(mut record) = record else {
        return Err(ApiError::not_found());
    };
    record.insert("collectionId".to_owned(), json!(collection.id));
    record.insert("collectionName".to_owned(), json!(collection.name));
    Ok(record)
}

/// Builds the shared PocketBase auth response (`{token, record}`).
///
/// The record is loaded, the `on_record_auth_request` hook is fired as a chain
/// (unless the caller already did, see [`AuthResponseContext::auth_hook_fired`])
/// and the response then serializes the possibly handler-replaced `token`. The
/// chain's default is the enrich/expand pass and the serialization, so a
/// handler that returns without `next()` answers `200 OK` with an empty body.
/// The login alert is tracked by the callers before this function (see the
/// handler comments).
pub(crate) async fn record_response(
    app: Arc<App>,
    collection: &Collection,
    record_id: &str,
    token: String,
    expand: Option<&str>,
    context: AuthResponseContext<'_>,
) -> Result<Response, ApiError> {
    let record = load_auth_record(app.as_ref(), collection, record_id).await?;

    // The caller already fired `OnRecordAuthRequest` (the password/OTP flows
    // do it before their MFA step), so there is no chain to run here.
    if context.auth_hook_fired {
        return Ok(auth_response(app.as_ref(), collection, record_id, record, token, expand).await);
    }

    let event_record = crate::auth_hooks::record_from_map(collection, &record);
    let hook = &app.hooks().on_record_auth_request;
    let default_app = Arc::clone(&app);
    let default_collection = Arc::new(collection.clone());
    let default_record_id = record_id.to_owned();
    let default_expand = expand.map(str::to_owned);
    let default_token = token.clone();
    crate::auth_hooks::trigger(
        app.as_ref(),
        hook,
        collection,
        || {
            RecordAuthRequestEvent::new(
                collection.clone(),
                crate::auth_hooks::actor_from_auth(context.auth),
                crate::auth_hooks::request_context(context.auth, context.request),
            )
            .with_record(event_record)
            .with_token(token)
            .with_request(crate::auth_hooks::hook_request(context.request))
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            let record_id = default_record_id.clone();
            let expand = default_expand.clone();
            Box::pin(async move {
                // PocketBase's `{token, record}` response has no `meta` member,
                // so only the token replacement is observable here.
                let token = event.token.clone().unwrap_or(default_token);
                Ok(auth_response(
                    &app,
                    &collection,
                    &record_id,
                    record,
                    token,
                    expand.as_deref(),
                )
                .await)
            })
        },
    )
    .await
}

/// Owned snapshot of the HTTP request [`record_auth_response`] needs.
///
/// A borrowed `&Request` cannot be held across the auth flow's awaits: axum's
/// `Body` is not `Sync`, so `&Request` is not `Send` and the handler future
/// would stop being `Send`. Callers therefore snapshot the request with
/// [`RecordAuthRequest::from_http`] and hand the owned value to
/// [`RecordAuthResponseOptions`].
#[derive(Debug, Clone, Default)]
pub struct RecordAuthRequest {
    info: crate::records::RequestInfo,
    client_ip: String,
    user_agent: String,
    mfa_id: Option<String>,
}

impl RecordAuthRequest {
    /// Captures the method, headers, query, client IP and `mfaId` of `request`.
    ///
    /// `app` is needed to resolve the client IP with PocketBase's trusted-proxy
    /// rules.
    #[must_use]
    pub fn from_http(app: &App, request: &Request) -> Self {
        let info = crate::records::RequestInfo::from_http(
            request,
            crate::records::REQUEST_CONTEXT_DEFAULT,
        );
        let client_ip = crate::request_log::client_ip(app, request).unwrap_or_default();
        let user_agent = request
            .headers()
            .get(axum::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let mfa_id = query_param(request, "mfaId").filter(|id| !id.is_empty());
        Self {
            info,
            client_ip,
            user_agent,
            mfa_id,
        }
    }
}

/// Options of [`record_auth_response`].
///
/// Mirrors the arguments PocketBase's plugin API receives through
/// `*core.RequestEvent` (`e.RequestInfo()`, `e.RealIP()`, `e.Request`).
#[derive(Debug, Clone, Default)]
pub struct RecordAuthResponseOptions<'a> {
    /// PocketBase's `action` (the auth method).
    ///
    /// Reported to `OnRecordAuthRequest` and persisted in an MFA session. An
    /// empty method skips both the MFA check and the login alert, exactly like
    /// Go's `checkMFA` guard (`currentAuthMethod == ""`).
    pub auth_method: &'a str,
    /// Response `meta` (PocketBase's `meta` argument), omitted when `None`.
    pub meta: Option<Value>,
    /// `expand` query value.
    pub expand: Option<&'a str>,
    /// `mfaId` already parsed from the request body.
    ///
    /// A non-empty `mfaId` query parameter on
    /// [`RecordAuthResponseOptions::request`] wins, matching Go's `checkMFA`
    /// lookup order.
    pub mfa_id: Option<String>,
    /// Snapshot of the HTTP request, used for the `@request.*` macros, the
    /// superuser IP whitelist and the login alert.
    pub request: Option<RecordAuthRequest>,
    /// Auth context of the caller, `None` for an anonymous request.
    pub auth: Option<&'a AuthContext>,
}

/// PocketBase's `apis.RecordAuthResponse(e, record, action, meta)`.
///
/// A custom login route (for example the Telegram plugin's endpoint) calls this
/// after it resolved/created the auth record to answer exactly like a built-in
/// auth method:
///
/// * enforces the superuser IP whitelist and the collection `authRule`;
/// * signs a refreshable auth token with [`issue_token`];
/// * fires `OnRecordAuthRequest` as a chain, with the token and `meta` visible
///   to handlers (a handler may replace either by returning without calling
///   `next()`, in which case the endpoint answers `200 OK` with an empty body);
/// * runs the MFA state machine (`check_mfa`): the first factor answers
///   `401 {"mfaId": "..."}` and the caller must repeat the login through a
///   *different* enabled method with that id;
/// * tracks the login alert;
/// * answers `200 {token, record}` plus `meta` when one was supplied.
///
/// The record is serialized like every built-in auth response: its own owner
/// may see the auth `email`, and the record's [`Record::hide`] flags are
/// honoured.
///
/// # Errors
///
/// Returns the PocketBase envelope for a missing record (`404`), a rejected
/// `authRule` (`403`), a failing superuser IP check (`403`), a failing token
/// signature (`500`) or an MFA session error (`400`). A handler error is
/// rendered by the shared auth-hook mapping.
///
/// [`Record::hide`]: ferrobase_record::Record::hide
pub async fn record_auth_response(
    app: Arc<App>,
    collection: &Collection,
    record_id: &str,
    options: RecordAuthResponseOptions<'_>,
) -> Result<Response, ApiError> {
    // The request is an owned snapshot, so no `&Request` (not `Send`) is held
    // across the awaits below.
    let RecordAuthResponseOptions {
        auth_method,
        meta,
        expand,
        mfa_id,
        request,
        auth,
    } = options;
    let (request_info, client_ip, user_agent, query_mfa_id) = match request {
        Some(request) => (
            Some(request.info),
            request.client_ip,
            request.user_agent,
            request.mfa_id,
        ),
        None => (None, String::new(), String::new(), None),
    };
    let mfa_id = query_mfa_id.or(mfa_id);

    // Go's `RecordAuthResponse` checks the superuser IP whitelist before the
    // authRule. The whitelist needs the caller's real IP, so a superuser login
    // without a request cannot prove it is allowed and is rejected.
    if collection.name == "_superusers" {
        let allowed = &app.settings().superuser_ips;
        if !allowed.is_empty() && !crate::rate_limit::is_ip_in_list(allowed, &client_ip) {
            return Err(
                ApiError::forbidden("").with_raw_data(json!("superuser IP is not whitelisted"))
            );
        }
    }

    // Go's `recordAuthResponse` enforces `authRule` before signing the token.
    ensure_auth_rule(&app, collection, record_id, auth, request_info.as_ref()).await?;

    let token = issue_token(app.as_ref(), collection, record_id).await?;
    let record = load_auth_record(app.as_ref(), collection, record_id).await?;
    let event_record = crate::auth_hooks::record_from_map(collection, &record);
    let default_meta = meta.unwrap_or(Value::Null);
    let fallback_meta = default_meta.clone();

    let hook = &app.hooks().on_record_auth_request;
    let default_app = Arc::clone(&app);
    let default_collection = Arc::new(collection.clone());
    let default_record_id = record_id.to_owned();
    let default_expand = expand.map(str::to_owned);
    let default_method = auth_method.to_owned();
    let default_auth = auth.cloned();
    let default_token = token.clone();
    let hook_request_info = request_info.clone();
    crate::auth_hooks::trigger(
        app.as_ref(),
        hook,
        collection,
        || {
            RecordAuthRequestEvent::new(
                collection.clone(),
                crate::auth_hooks::actor_from_auth(auth),
                crate::auth_hooks::request_context(auth, request_info.as_ref()),
            )
            .with_record(event_record)
            .with_token(token)
            .with_meta(default_meta.clone())
            .with_request(crate::auth_hooks::hook_request(request_info.as_ref()))
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            let record_id = default_record_id.clone();
            let expand = default_expand.clone();
            let auth_method = default_method.clone();
            let auth = default_auth.clone();
            let request_info = hook_request_info.clone();
            let client_ip = client_ip.clone();
            let user_agent = user_agent.clone();
            let mfa_id = mfa_id.clone();
            Box::pin(async move {
                let token = event.token.clone().unwrap_or(default_token);
                // A handler that set `meta` (even to an empty object) replaces
                // the caller-supplied one, like PocketBase's `e.Meta`.
                let meta = if event.meta.is_null() {
                    fallback_meta
                } else {
                    event.meta.clone()
                };

                match crate::mfa_api::check_mfa(
                    &app,
                    &collection,
                    &record_id,
                    &auth_method,
                    mfa_id.as_deref(),
                    auth.as_ref(),
                    request_info.as_ref(),
                )
                .await
                {
                    Ok(Some(mfa_id)) => {
                        return Ok((StatusCode::UNAUTHORIZED, Json(json!({ "mfaId": mfa_id })))
                            .into_response());
                    }
                    Ok(None) => {}
                    Err(error) => return Ok(error.into_response()),
                }

                // Go's `recordAuthResponse` sends the new-location alert after
                // the MFA step and before writing the response.
                if !auth_method.is_empty()
                    && let Err(error) = crate::auth_origins::track_auth_alert(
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

                let meta = (!meta.is_null()).then_some(meta);
                Ok(auth_response_with_meta(
                    &app,
                    &collection,
                    &record_id,
                    record,
                    token,
                    expand.as_deref(),
                    meta,
                )
                .await)
            })
        },
    )
    .await
}

/// Builds PocketBase's `{token, record}` auth response body.
///
/// Shared by the `OnRecordAuthRequest` chain default and the callers that
/// already fired that hook (`AuthResponseContext::auth_hook_fired`).
async fn auth_response(
    app: &App,
    collection: &Collection,
    record_id: &str,
    record: Map<String, Value>,
    token: String,
    expand: Option<&str>,
) -> Response {
    auth_response_with_meta(app, collection, record_id, record, token, expand, None).await
}

/// Builds `{token, record}` plus the optional `meta` member.
///
/// PocketBase's response struct tags `meta` as `omitempty`, so a `None` meta is
/// absent from the body while a supplied value is returned verbatim. The record
/// keeps the owner visibility rules and the `expand` pass of the built-in auth
/// responses.
async fn auth_response_with_meta(
    app: &App,
    collection: &Collection,
    record_id: &str,
    mut record: Map<String, Value>,
    token: String,
    expand: Option<&str>,
    meta: Option<Value>,
) -> Response {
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

    let mut body = Map::new();
    body.insert("token".to_owned(), Value::String(token));
    body.insert("record".to_owned(), Value::Object(record));
    if let Some(meta) = meta {
        body.insert("meta".to_owned(), meta);
    }
    Json(Value::Object(body)).into_response()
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

/// Go's `recordAuthImpersonate` body/form bind and validation messages.
const IMPERSONATE_LOAD_ERROR: &str = "An error occurred while loading the submitted data.";
const IMPERSONATE_VALIDATE_ERROR: &str = "An error occurred while validating the submitted data.";

fn impersonate_load_error() -> Response {
    ApiError::bad_request(IMPERSONATE_LOAD_ERROR).into_response()
}

/// Ports Go's `RequestEvent.BindBody` for the impersonate form.
///
/// PocketBase binds into `recordImpersonateForm{Duration int64}`:
///
/// * an empty body (ContentLength 0) is a no-op,
/// * JSON is decoded with case-insensitive field names and rejects non-integer
///   `duration` values (including numeric strings, floats and booleans),
/// * urlencoded/multipart values are parsed with Go's `strconv.ParseInt`
///   base-0 rules (an empty value means zero),
/// * any other content type is `ErrUnsupportedContentType`.
///
/// A top-level JSON `null` leaves the zero form, exactly like
/// `json.Unmarshal` into a struct pointer.
#[allow(clippy::result_large_err)]
async fn bind_impersonate_duration(request: Request) -> Result<i64, Response> {
    let empty_length = request
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        == Some("0");
    if empty_length || request.body().size_hint().exact() == Some(0) {
        return Ok(0);
    }

    let content_type = crate::request_body::content_type(&request);
    if content_type.starts_with("application/json") {
        let body = to_bytes(
            request.into_body(),
            crate::request_body::MAX_AUTH_BODY_BYTES,
        )
        .await
        .map_err(|_| impersonate_load_error())?;
        if body.is_empty() {
            return Ok(0);
        }
        let value: Value = serde_json::from_slice(&body).map_err(|_| impersonate_load_error())?;
        return duration_from_json(&value).ok_or_else(impersonate_load_error);
    }

    if content_type.starts_with("multipart/form-data")
        || content_type.starts_with("application/x-www-form-urlencoded")
    {
        let Some(object) = crate::request_body::read_object(request).await else {
            return Err(impersonate_load_error());
        };
        return match object.get("duration") {
            None => Ok(0),
            Some(value) => duration_from_form(value),
        };
    }

    Err(impersonate_load_error())
}

/// JSON branch of [`bind_impersonate_duration`].
fn duration_from_json(value: &Value) -> Option<i64> {
    match value {
        // `json.Unmarshal` of a top-level `null` keeps the zero struct.
        Value::Null => Some(0),
        Value::Object(map) => {
            // `json.MatchCaseInsensitiveNames(true)` is enabled by BindBody.
            let Some(raw) = map
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("duration"))
                .map(|(_, value)| value)
            else {
                return Some(0);
            };
            match raw {
                Value::Null => Some(0),
                Value::Number(number) => number.as_i64(),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Form branch of [`bind_impersonate_duration`].
#[allow(clippy::result_large_err)]
fn duration_from_form(value: &Value) -> Result<i64, Response> {
    match value {
        Value::Null => Ok(0),
        Value::String(raw) if raw.is_empty() => Ok(0),
        Value::String(raw) => parse_go_form_int(raw).ok_or_else(impersonate_load_error),
        // Go's struct binder reads the first value of a repeated form key.
        Value::Array(values) => match values.first() {
            None => Ok(0),
            Some(first) => duration_from_form(first),
        },
        _ => Err(impersonate_load_error()),
    }
}

/// Go's `strconv.ParseInt(value, 0, 64)`: base prefixes (`0x`, `0o`, `0b`, a
/// leading `0` for octal) and `_` digit separators are accepted.
fn parse_go_form_int(raw: &str) -> Option<i64> {
    let (negative, rest) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let (radix, digits) =
        if let Some(digits) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            (16, digits)
        } else if let Some(digits) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
            (2, digits)
        } else if let Some(digits) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
            (8, digits)
        } else if rest.len() > 1 && rest.starts_with('0') {
            (8, &rest[1..])
        } else {
            (10, rest)
        };
    let digits: String = digits
        .chars()
        .filter(|character| *character != '_')
        .collect();
    if digits.is_empty() {
        return None;
    }
    i64::from_str_radix(&digits, radix)
        .ok()
        .map(|value| if negative { -value } else { value })
}

pub(crate) fn query_param(request: &Request, name: &str) -> Option<String> {
    request.uri().query()?.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| value.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use http_body_util::BodyExt;
    use serde_json::json;
    use tower::ServiceExt;

    async fn test_router() -> (Router, Arc<App>, String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-impersonate-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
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
        (crate::router(Arc::clone(&app)), app, token)
    }

    async fn send(
        router: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        if let Some(content_type) = content_type {
            builder = builder.header(axum::http::header::CONTENT_TYPE, content_type);
        }
        let response = router
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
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

    async fn send_json(
        router: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let body = body
            .map(|value| value.to_string().into_bytes())
            .unwrap_or_default();
        send(router, method, uri, token, Some("application/json"), body).await
    }

    async fn create_user(router: &Router, token: &str) -> String {
        let (status, body) = send_json(
            router,
            Method::POST,
            "/api/collections/users/records",
            Some(token),
            Some(json!({
                "email": "imp@test.local",
                "password": "Pass123456!",
                "passwordConfirm": "Pass123456!",
                "verified": true,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        body["id"].as_str().expect("user id").to_owned()
    }

    fn validating_error(body: &Value) {
        assert_eq!(
            body["message"], "An error occurred while validating the submitted data.",
            "{body}"
        );
        assert_eq!(
            body["data"]["duration"]["code"], "validation_min_greater_equal_than_required",
            "{body}"
        );
        assert_eq!(
            body["data"]["duration"]["message"], "Must be no less than 0.",
            "{body}"
        );
        assert_eq!(body["data"]["duration"]["params"]["threshold"], 0);
    }

    fn loading_error(body: &Value) {
        assert_eq!(
            body["message"], "An error occurred while loading the submitted data.",
            "{body}"
        );
        assert_eq!(body["data"], json!({}), "{body}");
    }

    /// Go binds `recordImpersonateForm{Duration int64}` and validates
    /// `Min(0)`; malformed/non-integer values are load errors, negatives are
    /// validation errors.
    #[tokio::test]
    async fn impersonate_validates_the_duration_body_like_go() {
        let (router, _app, token) = test_router().await;
        let user_id = create_user(&router, &token).await;
        let uri = format!("/api/collections/users/impersonate/{user_id}");

        // Happy paths: absent/empty bodies, null and zero use the default.
        for body in [
            None,
            Some(json!({})),
            Some(json!({"duration": null})),
            Some(json!({"duration": 0})),
        ] {
            let (status, response) =
                send_json(&router, Method::POST, &uri, Some(&token), body.clone()).await;
            assert_eq!(status, StatusCode::OK, "{body:?}: {response}");
            assert!(response["token"].as_str().is_some_and(|t| !t.is_empty()));
        }

        for body in [json!({"duration": -1}), json!({"duration": -100})] {
            let (status, response) =
                send_json(&router, Method::POST, &uri, Some(&token), Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            validating_error(&response);
        }

        for body in [
            json!({"duration": "60"}),
            json!({"duration": 1.5}),
            json!({"duration": 1.0}),
            json!({"duration": true}),
            json!({"duration": [1]}),
            json!({"duration": {"value": 1}}),
        ] {
            let (status, response) =
                send_json(&router, Method::POST, &uri, Some(&token), Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            loading_error(&response);
        }

        // Malformed JSON and non-object JSON roots are bind failures.
        for raw in [b"{bad".to_vec(), b"[]".to_vec(), b"\"60\"".to_vec()] {
            let (status, response) = send(
                &router,
                Method::POST,
                &uri,
                Some(&token),
                Some("application/json"),
                raw,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            loading_error(&response);
        }

        // JSON field names are case-insensitive (BindBody enables
        // `json.MatchCaseInsensitiveNames`).
        let (status, response) = send_json(
            &router,
            Method::POST,
            &uri,
            Some(&token),
            Some(json!({"DURATION": -1})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        validating_error(&response);
    }

    #[tokio::test]
    async fn impersonate_binds_urlencoded_and_multipart_forms_like_go() {
        let (router, _app, token) = test_router().await;
        let user_id = create_user(&router, &token).await;
        let uri = format!("/api/collections/users/impersonate/{user_id}");

        // Empty form values are zero, base-0 integers are accepted.
        for (body, expected) in [
            ("duration=", None),
            ("duration=0x10", Some(16)),
            ("duration=60", Some(60)),
        ] {
            let (status, response) = send(
                &router,
                Method::POST,
                &uri,
                Some(&token),
                Some("application/x-www-form-urlencoded"),
                body.as_bytes().to_vec(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}: {response}");
            let token_str = response["token"].as_str().expect("token");
            let claims = jwt::verify_unverified(token_str, ferrobase_auth::now_unix()).unwrap();
            let now = ferrobase_auth::now_unix();
            match expected {
                None => assert!(claims.exp - now > 1_000, "{body}: {}", claims.exp - now),
                Some(duration) => {
                    let delta = claims.exp - now;
                    assert!(
                        (duration - 2..=duration + 2).contains(&delta),
                        "{body}: expected {duration}, got {delta}"
                    );
                }
            }
        }

        for body in ["duration=-1", "duration=1.5", "duration=abc"] {
            let (status, response) = send(
                &router,
                Method::POST,
                &uri,
                Some(&token),
                Some("application/x-www-form-urlencoded"),
                body.as_bytes().to_vec(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {response}");
            if body == "duration=-1" {
                validating_error(&response);
            } else {
                loading_error(&response);
            }
        }

        let boundary = "boundary123";
        for (field, expected) in [("-1", "validating"), ("abc", "loading"), ("60", "ok")] {
            let body = format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"duration\"\r\n\r\n{field}\r\n--{boundary}--\r\n"
            );
            let (status, response) = send(
                &router,
                Method::POST,
                &uri,
                Some(&token),
                Some(&format!("multipart/form-data; boundary={boundary}")),
                body.into_bytes(),
            )
            .await;
            match expected {
                "ok" => assert_eq!(status, StatusCode::OK, "{field}: {response}"),
                "validating" => {
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {response}");
                    validating_error(&response);
                }
                _ => {
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {response}");
                    loading_error(&response);
                }
            }
        }
    }

    /// `findAuthCollection` answers both an unknown name and an existing
    /// non-auth collection with the same 404 message; a missing record wins
    /// over a malformed body.
    #[tokio::test]
    async fn impersonate_collection_and_record_errors_match_go() {
        let (router, _app, token) = test_router().await;
        let user_id = create_user(&router, &token).await;

        let (status, body) = send_json(
            &router,
            Method::POST,
            &format!("/api/collections/nosuch/impersonate/{user_id}"),
            Some(&token),
            Some(json!({"duration": -1})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            body["message"],
            "Missing or invalid auth collection context."
        );

        let (status, created) = send_json(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "basecol", "type": "base", "fields": []})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let (status, body) = send_json(
            &router,
            Method::POST,
            &format!("/api/collections/basecol/impersonate/{user_id}"),
            Some(&token),
            Some(json!({"duration": -1})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            body["message"],
            "Missing or invalid auth collection context."
        );

        let (status, body) = send_json(
            &router,
            Method::POST,
            "/api/collections/users/impersonate/nosuchrecord",
            Some(&token),
            Some(json!({"duration": -1})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "The requested resource wasn't found.");

        let (status, body) = send_json(
            &router,
            Method::POST,
            &format!("/api/collections/users/impersonate/{user_id}"),
            None,
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }

    /// Unsupported methods never reach auth: GET/HEAD are the static-file
    /// `File not found.` 404, other methods the generic resource 404.
    #[tokio::test]
    async fn impersonate_unsupported_methods_match_go() {
        let (router, _app, token) = test_router().await;
        let user_id = create_user(&router, &token).await;
        let uri = format!("/api/collections/users/impersonate/{user_id}");

        let (status, body) = send_json(&router, Method::GET, &uri, None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "File not found.");

        let (status, _body) = send_json(&router, Method::HEAD, &uri, None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        for method in [Method::PUT, Method::PATCH, Method::DELETE] {
            let (status, body) = send_json(&router, method, &uri, None, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body["message"], "The requested resource wasn't found.");
        }
    }
}
