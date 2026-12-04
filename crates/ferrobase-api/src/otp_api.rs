//! Record OTP auth endpoints (`apis/record_auth_otp_request.go`,
//! `apis/record_auth_with_otp.go`).
//!
//! Flow:
//!
//! 1. `POST /request-otp` (PocketBase's canonical path) — generates a numeric
//!    code, stores its bcrypt hash in `_otps`, emails the plaintext code with
//!    the collection's OTP template and responds `{"otpId":"..."}`. Unknown
//!    emails receive a dummy id (enumeration protection) and no mail.
//!    Delivery is synchronous: on a transport error the `_otps` row is deleted
//!    (PocketBase deletes it in its background send failure path) before the
//!    same `200 {"otpId":...}` response is returned.
//! 2. `POST /auth-with-otp` — validates the `_otps` row, the collection ref,
//!    the expiration and the code, deletes the one-time row and returns the
//!    regular `{token, record}` auth response.
//!
//! Only `/request-otp` is registered: PocketBase v0.42.3 has no
//! `/auth-request-otp` route (the old Ferrobase alias was removed for
//! drop-in route parity).
//!
//! # Unknown emails (enumeration protection)
//!
//! PocketBase's `recordRequestOTP` runs in this order
//! (`apis/record_auth_otp_request.go`): the record lookup (`:35`), the
//! plaintext OTP generation (`:44`), the `OnRecordRequestOTPRequest` trigger
//! (`:50`), and only *then* the hook's one-off default callback, which writes
//! the dummy `200 {"otpId":...}` when the event record is nil (`:51-58`).
//! Ferrobase keeps that order — the handlers run first, the dummy response is
//! produced after they all return — so a handler that aborts the hook never
//! yields the dummy `200` and surfaces as PocketBase's generic `400` envelope
//! instead.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_auth::OTP_LENGTH;
use ferrobase_auth::otp::{MIN_OTP_LENGTH, generate_otp, hash_otp, otp_has_expired, verify_otp};
use ferrobase_core::{
    App, ModelAction, RecordAuthRequestEvent, RecordAuthWithOtpRequestEvent,
    RecordRequestOtpRequestEvent,
};
use ferrobase_schema::{Collection, quote_identifier};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value, json};

use crate::auth_api::{
    AuthResponseContext, auth_collection, issue_token, missing_auth_collection,
    missing_auth_collection_context, record_response,
};
use crate::error::ApiError;
use crate::record_mails;
use crate::records::{generate_id, now_timestamp, query_one_by_id, query_one_map};

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

const LOAD_ERROR: &str = "An error occurred while loading the submitted data.";
const VALIDATE_ERROR: &str = "An error occurred while validating the submitted data.";
const INVALID_OTP: &str = "Invalid or expired OTP.";
const OTP_DISABLED: &str = "The collection is not configured to allow OTP authentication.";

/// `POST /api/collections/{collection}/request-otp`
pub(crate) async fn request_otp(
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
    if !options.otp.enabled {
        return ApiError::forbidden(OTP_DISABLED).into_response();
    }
    let duration = options.otp.duration;
    let length = options.otp.length;

    // Go's `recordRequestOTP` does not switch the request info context, so the
    // hook macros see `default`; capture the request before the body is read.
    let request_info =
        crate::records::RequestInfo::from_http(&request, crate::records::REQUEST_CONTEXT_DEFAULT);
    let auth = request
        .extensions()
        .get::<crate::auth::AuthContext>()
        .cloned();

    let body = match read_object(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let request_info = request_info.with_body(body.clone());

    let email = body
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let mut data = Map::new();
    if email.is_empty() {
        data.insert(
            "email".to_owned(),
            validation_item("validation_required", "Cannot be blank."),
        );
    } else if email.len() > 255 {
        data.insert(
            "email".to_owned(),
            validation_item(
                "validation_length_out_of_range",
                "The length must be between 1 and 255.",
            ),
        );
    } else if !is_valid_email(&email) {
        data.insert(
            "email".to_owned(),
            validation_item("validation_is_email", "Must be a valid email address."),
        );
    }
    if !data.is_empty() {
        return validation_error(data).into_response();
    }

    let record = match find_auth_record_by_email(&app, &collection, &email).await {
        Ok(record) => record,
        Err(error) => return error.into_response(),
    };

    // PocketBase generates the new OTP plaintext before firing
    // `OnRecordRequestOTPRequest`, so the handler observes (and may replace)
    // the code that is then hashed into `_otps` and mailed. The insert + the
    // mail are the chain's default: a handler that returns without `next()`
    // leaves the `_otps` table untouched and answers `200 OK` with an empty
    // body.
    let otp_code = match generate_new_otp(length) {
        Ok(code) => code,
        Err(error) => return error.into_response(),
    };
    let hook = &app.hooks().on_record_request_otp_request;
    let event_record = record
        .as_ref()
        .and_then(|values| crate::auth_hooks::record_from_map(&collection, values));
    let default_app = Arc::clone(&app);
    let default_collection = Arc::clone(&collection);
    let default_otp_code = otp_code.clone();
    let response = crate::auth_hooks::trigger(
        &app,
        hook,
        &collection,
        || {
            let mut event = RecordRequestOtpRequestEvent::new(
                (*collection).clone(),
                crate::auth_hooks::actor_from_auth(auth.as_ref()),
                crate::auth_hooks::request_context(auth.as_ref(), Some(&request_info)),
            )
            .with_record(event_record)
            .with_password(otp_code)
            .with_request(crate::auth_hooks::hook_request(Some(&request_info)));
            event.identity = Some(email.clone());
            event
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            Box::pin(async move {
                let otp_code = event.password.clone().unwrap_or(default_otp_code);
                let mut record = record;
                // A handler may supply the record for an identity that the
                // default lookup did not resolve (PocketBase's custom
                // record-find use case).
                if let Some(hooked) = event.record.as_ref() {
                    let hooked_id = hooked.id().to_owned();
                    let current_id = record
                        .as_ref()
                        .and_then(|values| values.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !hooked_id.is_empty() && hooked_id != current_id {
                        record =
                            match crate::auth_hooks::load_record_map(&app, &collection, &hooked_id)
                                .await
                            {
                                Ok(record) => record,
                                Err(error) => return Ok(error.into_response()),
                            };
                    }
                }

                let Some(record) = record else {
                    // Dummy id for missing records — the same enumeration
                    // protection as PocketBase's `e.JSON(200, {"otpId":
                    // GenerateDefaultRandomId()})`. PocketBase writes it in the
                    // hook's default callback, i.e. after the registered
                    // handlers ran; Ferrobase writes it here for the same
                    // reason: an aborting handler answers the generic `400`
                    // instead of this `200`.
                    let otp_collection = app.collection(ferrobase_auth::COLLECTION_NAME_OTPS);
                    let dummy = otp_collection
                        .as_deref()
                        .map_or_else(|| generate_id(&collection), generate_id);
                    return Ok(Json(json!({ "otpId": dummy })).into_response());
                };

                match create_otp(&app, &collection, &record, duration, otp_code).await {
                    Ok(IssuedOtp { id, code }) => {
                        // A reused OTP (`code == None`, Go's ">9 recent codes"
                        // path) is not emailed again; only a freshly created
                        // row is delivered.
                        if let Some(code) = code {
                            match record_mails::send_record_otp(
                                &app,
                                &collection,
                                &record,
                                &id,
                                &code,
                            )
                            .await
                            {
                                Ok(recipient) => {
                                    // PocketBase writes `sentTo` only when the
                                    // delivered message has a `To[0]` address
                                    // (`mails/record.go:91-113`); without a
                                    // delivered message the row keeps
                                    // `sentTo = ''`, so `auth-with-otp` does not
                                    // auto-verify the record
                                    // (`apis/record_auth_with_otp.go:69`). The
                                    // write is `app.Save(otp)`, i.e. an OTP model
                                    // update (see `assign_otp_sent_to`).
                                    if let Some(sent_to) = recipient
                                        && let Err(error) =
                                            assign_otp_sent_to(&app, &id, &sent_to).await
                                    {
                                        tracing::warn!(%error, otp_id = %id, "failed to update OTP sentTo");
                                    }
                                }
                                Err(error) => {
                                    // Go deletes the OTP when its background send fails.
                                    tracing::warn!(%error, otp_id = %id, "failed to send OTP email");
                                    if let Err(error) = delete_otp(&app, &id).await {
                                        tracing::warn!(%error, otp_id = %id, "failed to delete undelivered OTP");
                                    }
                                }
                            }
                        }
                        Ok(Json(json!({ "otpId": id })).into_response())
                    }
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

/// `POST /api/collections/{collection}/auth-with-otp`
pub(crate) async fn with_otp(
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
    if !options.otp.enabled {
        return ApiError::forbidden(OTP_DISABLED).into_response();
    }
    let duration = options.otp.duration;
    let mfa_enabled = options.mfa.enabled;
    let query_mfa_id = crate::auth_api::query_param(&request, "mfaId");
    let auth = request
        .extensions()
        .get::<crate::auth::AuthContext>()
        .cloned();
    // Go binds the OTP request context and passes the request info to the
    // `authRule` check performed by `recordAuthResponse`.
    let request_info =
        crate::records::RequestInfo::from_http(&request, crate::records::REQUEST_CONTEXT_OTP);
    // The inline OTP attempt limiter lives in the shared rate-limit store; the
    // middleware exposes it through the request extensions.
    let rate_limit = request
        .extensions()
        .get::<crate::rate_limit::RateLimitState>()
        .cloned();
    let client_ip = crate::request_log::client_ip(&app, &request).unwrap_or_default();
    let user_agent = request
        .headers()
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();

    let body = match read_object(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let request_info = request_info.with_body(body.clone());
    let otp_id = body
        .get("otpId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let password = body
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let mut data = Map::new();
    if otp_id.is_empty() {
        data.insert(
            "otpId".to_owned(),
            validation_item("validation_required", "Cannot be blank."),
        );
    } else if otp_id.len() > 255 {
        data.insert(
            "otpId".to_owned(),
            validation_item(
                "validation_length_out_of_range",
                "The length must be between 1 and 255.",
            ),
        );
    }
    if password.is_empty() {
        data.insert(
            "password".to_owned(),
            validation_item("validation_required", "Cannot be blank."),
        );
    } else if password.len() > 71 {
        data.insert(
            "password".to_owned(),
            validation_item(
                "validation_length_out_of_range",
                "The length must be between 1 and 71.",
            ),
        );
    }
    if !data.is_empty() {
        return validation_error(data).into_response();
    }

    let Some(otp_collection) = app.collection(ferrobase_auth::COLLECTION_NAME_OTPS) else {
        return ApiError::internal("Something went wrong while processing your request.")
            .into_response();
    };

    let id_for_query = otp_id.clone();
    let otp_collection_for_query = Arc::clone(&otp_collection);
    let otp = app
        .db()
        .with_conn_retry(move |conn| {
            query_one_by_id(conn, &otp_collection_for_query, &id_for_query)
        })
        .await;
    let otp = match otp {
        Ok(Some(otp)) => otp,
        Ok(None) => return ApiError::bad_request(INVALID_OTP).into_response(),
        Err(error) => {
            tracing::warn!(%error, "load otp failed");
            return ApiError::internal("Something went wrong while processing your request.")
                .into_response();
        }
    };

    if otp
        .get("collectionRef")
        .and_then(Value::as_str)
        .is_none_or(|value| value != collection.id)
    {
        return ApiError::bad_request(INVALID_OTP).into_response();
    }

    let Some(created) = otp
        .get("created")
        .and_then(Value::as_str)
        .and_then(parse_timestamp)
    else {
        return ApiError::bad_request(INVALID_OTP).into_response();
    };
    if otp_has_expired(
        created,
        Duration::from_secs(u64::try_from(duration).unwrap_or(0)),
        ferrobase_auth::now_unix(),
    ) {
        return ApiError::bad_request(INVALID_OTP).into_response();
    }

    let record_ref = otp
        .get("recordRef")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let collection_for_query = Arc::clone(&collection);
    let record_ref_for_query = record_ref.clone();
    let record = app
        .db()
        .with_conn_retry(move |conn| {
            query_one_by_id(conn, &collection_for_query, &record_ref_for_query)
        })
        .await;
    let record = match record {
        Ok(Some(record)) => record,
        Ok(None) => return ApiError::bad_request(INVALID_OTP).into_response(),
        Err(error) => {
            tracing::warn!(%error, "load otp record failed");
            return ApiError::internal("Something went wrong while processing your request.")
                .into_response();
        }
    };

    // Go enforces an extra rate limit for OTP attempts as basic enumeration
    // protection (5 attempts / 180s per record + real IP). The check consumes a
    // token on every attempt, before the code comparison.
    if let Some(state) = &rate_limit
        && !state.consume_otp_attempt(&record_ref, &client_ip, ferrobase_auth::now_unix())
    {
        return ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts, please try again later with a new OTP.",
            json!({}),
        )
        .into_response();
    }

    let hash = otp
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !verify_otp(&password, hash) {
        return ApiError::bad_request(INVALID_OTP).into_response();
    }

    // PocketBase fires `OnRecordAuthWithOTPRequest` after the OTP id, collection
    // ref, expiry, rate limit and code were all validated, and before the OTP
    // row is deleted / the record is marked verified / the auth response is
    // built. That work is the chain's default: a handler that returns without
    // `next()` leaves the OTP row in place and answers `200 OK` with an empty
    // body.
    //
    // PocketBase deletes `e.OTP` and reads its `sentTo` in the hook callback,
    // so a handler-replaced OTP record decides which row is consumed and
    // whether the record is upgraded to verified.
    let mut otp_id = otp_id;
    let mut otp_sent_to = otp
        .get("sentTo")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let with_otp_hook = &app.hooks().on_record_auth_with_otp_request;
    let hook_record = crate::auth_hooks::record_from_map(&collection, &record);
    let hook_otp = crate::auth_hooks::record_from_map(&otp_collection, &otp);
    let default_app = Arc::clone(&app);
    let default_collection = Arc::clone(&collection);
    let default_auth = auth.clone();
    let default_request_info = request_info.clone();
    let response = crate::auth_hooks::trigger(
        &app,
        with_otp_hook,
        &collection,
        || {
            RecordAuthWithOtpRequestEvent::new(
                (*collection).clone(),
                crate::auth_hooks::actor_from_auth(auth.as_ref()),
                crate::auth_hooks::request_context(auth.as_ref(), Some(&request_info)),
            )
            .with_record(hook_record)
            .with_otp(hook_otp)
            .with_request(crate::auth_hooks::hook_request(Some(&request_info)))
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            let auth = default_auth.clone();
            let request_info = default_request_info.clone();
            Box::pin(async move {
                if let Some(hooked) = event.otp.as_ref()
                    && !hooked.id().is_empty()
                {
                    otp_id = hooked.id().to_owned();
                    otp_sent_to = hooked.get_str("sentTo");
                }

                // Single use: eagerly delete the OTP before anything that could
                // fail.
                if let Err(error) = delete_otp(&app, &otp_id).await {
                    tracing::warn!(%error, "failed to delete used otp");
                }

                // If the code was delivered to the record email, mark it
                // verified and (when MFA is disabled) rotate the
                // password/token key, mirroring
                // `apis/record_auth_with_otp.go`.
                if should_verify(&record, &otp_sent_to)
                    && let Err(error) =
                        mark_verified(&app, &collection, &record_ref, !mfa_enabled).await
                {
                    tracing::warn!(%error, "failed to mark otp record as verified");
                }

                // Go's `recordAuthResponse` enforces the collection `authRule`
                // after the OTP was consumed and the record verified, before
                // the MFA step.
                if let Err(error) = crate::auth_api::ensure_auth_rule(
                    &app,
                    &collection,
                    &record_ref,
                    auth.as_ref(),
                    Some(&request_info),
                )
                .await
                {
                    return Ok(error.into_response());
                }

                // PocketBase signs the token before `OnRecordAuthRequest` and
                // runs the hook before the MFA decision, so the token is issued
                // here and the shared response reuses it.
                let token = match issue_token(&app, &collection, &record_ref).await {
                    Ok(token) => token,
                    Err(error) => return Ok(error.into_response()),
                };
                let auth_request_hook = &app.hooks().on_record_auth_request;
                let auth_hook_record = crate::auth_hooks::record_from_map(&collection, &record);
                let auth_hook_app = Arc::clone(&app);
                let auth_hook_collection = Arc::clone(&collection);
                let auth_hook_auth = auth.clone();
                let auth_hook_request_info = request_info.clone();
                let auth_hook_query_mfa_id = query_mfa_id.clone();
                let auth_hook_body = body.clone();
                let auth_hook_token = token.clone();
                crate::auth_hooks::trigger(
                    &app,
                    auth_request_hook,
                    &collection,
                    || {
                        RecordAuthRequestEvent::new(
                            (*collection).clone(),
                            crate::auth_hooks::actor_from_auth(auth.as_ref()),
                            crate::auth_hooks::request_context(auth.as_ref(), Some(&request_info)),
                        )
                        .with_record(auth_hook_record)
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
                        let client_ip = client_ip.clone();
                        let user_agent = user_agent.clone();
                        let record_ref = record_ref.clone();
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
                                &record_ref,
                                ferrobase_auth::mfa::MFA_METHOD_OTP,
                                mfa_id.as_deref(),
                                auth.as_ref(),
                                // Go's `checkMFA` consumes `e.RequestInfo()`
                                // (the `otp` context).
                                Some(&request_info),
                            )
                            .await
                            {
                                Ok(Some(mfa_id)) => {
                                    return Ok((
                                        StatusCode::UNAUTHORIZED,
                                        Json(json!({ "mfaId": mfa_id })),
                                    )
                                        .into_response());
                                }
                                Ok(None) => {}
                                Err(error) => return Ok(error.into_response()),
                            }

                            // Login alert for OTP auth (`authMethod = otp` in Go).
                            if let Err(error) = crate::auth_origins::track_auth_alert(
                                &app,
                                &collection,
                                &record_ref,
                                &client_ip,
                                &user_agent,
                            )
                            .await
                            {
                                tracing::warn!(%error, "failed to track auth origin");
                            }

                            match record_response(
                                app,
                                &collection,
                                &record_ref,
                                token,
                                None,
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

async fn find_auth_record_by_email(
    app: &App,
    collection: &Collection,
    email: &str,
) -> Result<Option<Map<String, Value>>, ApiError> {
    let sql = format!(
        "SELECT * FROM {} WHERE email = ?1 LIMIT 1",
        quote_identifier(&collection.name)
    );
    let collection_for_query = Arc::new(collection.clone());
    let value = email.to_owned();

    app.db()
        .with_conn_retry(move |conn| {
            query_one_map(
                conn,
                &sql,
                &[SqlValue::Text(value.clone())],
                &collection_for_query,
            )
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "find auth record by email failed");
            ApiError::internal("Something went wrong while processing your request.")
        })
}

/// The outcome of [`create_otp`]: the row id plus the plaintext code when a new
/// row was created. `code` is `None` for a reused row (already emailed).
struct IssuedOtp {
    id: String,
    code: Option<String>,
}

/// Generates the plaintext OTP with PocketBase's configured length.
///
/// Go builds `security.RandomStringWithAlphabet(collection.OTP.Length, digits)`
/// before the request hook; Ferrobase keeps the previous clamp of a
/// too-small/invalid configured length to [`OTP_LENGTH`] so the generated code
/// is unchanged when no handler is bound.
fn generate_new_otp(length: i64) -> Result<String, ApiError> {
    let length = if length < i64::try_from(MIN_OTP_LENGTH).unwrap_or(4) {
        OTP_LENGTH
    } else {
        usize::try_from(length).unwrap_or(OTP_LENGTH)
    };
    generate_otp(length).map_err(|_| ApiError::internal("Failed to generate OTP."))
}

/// Creates a new `_otps` row, or reuses the latest issued one once a record has
/// more than 9 non-expired sessions (PocketBase's per-user creation limit).
///
/// `code` is the plaintext the request hook observed; the row stores its hash.
/// The reuse branch discards it (PocketBase does not email a reused OTP).
async fn create_otp(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    duration: i64,
    code: String,
) -> Result<IssuedOtp, ApiError> {
    let Some(otp_collection) = app.collection(ferrobase_auth::COLLECTION_NAME_OTPS) else {
        return Err(ApiError::internal(
            "Something went wrong while processing your request.",
        ));
    };

    let record_ref = record
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let collection_ref = collection.id.clone();
    let cutoff = cutoff_timestamp(duration);

    // Go applies the per-user creation limit only outside dev mode
    // (`if !e.App.IsDev()`), so a development instance always issues a fresh
    // OTP even with 10 pending rows.
    if !app.config().dev
        && let Some(existing) =
            latest_non_expired_otp(app, &collection_ref, &record_ref, &cutoff).await?
    {
        return Ok(IssuedOtp {
            id: existing,
            code: None,
        });
    }

    let hash = hash_otp(&code).map_err(|_| ApiError::internal("Failed to generate OTP."))?;

    let otp_id = generate_id(&otp_collection);
    let now = now_timestamp();
    // The row the model slots observe. PocketBase creates the OTP through
    // `app.Save(otp)` (`apis/record_auth_otp_request.go:91-96`), so every
    // `OnModel*` slot fires for the stored `_otps` model; the SQL below is
    // unchanged and still owns the persistence.
    let row = json!({
        "id": &otp_id,
        "collectionRef": &collection_ref,
        "recordRef": &record_ref,
        "password": &hash,
        "sentTo": "",
        "created": &now,
        "updated": &now,
    });
    let sql = format!(
        "INSERT INTO {} (`id`, `collectionRef`, `recordRef`, `password`, `sentTo`, `created`, `updated`)
         VALUES (?1, ?2, ?3, ?4, '', ?5, ?5)",
        quote_identifier(&otp_collection.name)
    );
    let values = [
        SqlValue::Text(otp_id.clone()),
        SqlValue::Text(collection_ref),
        SqlValue::Text(record_ref),
        SqlValue::Text(hash),
        SqlValue::Text(now),
    ];

    let write_app = app.clone();
    app.write_other_model(
        otp_collection.name.clone(),
        row,
        ferrobase_core::ModelAction::Create,
        move || {
            let app = write_app;
            async move {
                app.db()
                    .with_write_retry(move |conn| {
                        conn.execute(&sql, params_from_iter(values.iter()))
                    })
                    .await
                    .map(|_| ())
                    .map_err(ferrobase_core::Error::from)
            }
        },
    )
    .await
    .map_err(|error| {
        // PocketBase's `Save` returns the model-stage error (validation,
        // before/execute handler or the INSERT itself) as the request-otp
        // handler's error: a handler error is rendered by the router, a
        // database failure keeps this endpoint's internal envelope.
        if matches!(error, ferrobase_core::Error::Db(_)) {
            tracing::warn!(%error, "create otp failed");
            return ApiError::internal("Something went wrong while processing your request.");
        }
        crate::hook_errors::hook_error(crate::hook_errors::HookStage::Request, &error)
    })?;

    Ok(IssuedOtp {
        id: otp_id,
        code: Some(code),
    })
}

/// Stores the delivery address on the OTP row (`OTP.SetSentTo` + `app.Save`),
/// which `auth-with-otp` uses to decide whether the record becomes verified.
///
/// The address is the `To[0]` of the message the transport received
/// (`mails/record.go:91-113`); when no message was delivered the caller skips
/// this write entirely, so the row keeps `sentTo = ''`. PocketBase also skips it
/// when the row already carries an address (`mails/record.go:109-111`), hence
/// the `sentTo = ''` guard below.
///
/// The save is not a bare `UPDATE`: PocketBase calls `app.Save(otp)`, which runs
/// `OnModelUpdate` → `OnModelValidate` → `OnModelUpdateExecute` →
/// `OnModelAfterUpdate*` (`core/db.go:178-200`), so a handler bound to
/// `on_model_update` tagged `_otps` observes the address being written. The
/// statement keeps the old shape (only a row that is still `sentTo = ''` is
/// written, `updated` moves to now), and a handler/write error is only warned
/// about by the caller — Go's `mails/record.go:114-119` logs `Save`'s error and
/// returns `nil` because the mail was already delivered.
async fn assign_otp_sent_to(app: &App, otp_id: &str, to: &str) -> Result<(), String> {
    let Some(otp_collection) = app.collection(ferrobase_auth::COLLECTION_NAME_OTPS) else {
        return Err("the `_otps` collection is not registered".to_owned());
    };
    // Go's `FindOTPById` (`mails/record.go:96-105`): a row that is gone (already
    // deleted or a non-existing id) is logged, not propagated — the mail was
    // delivered regardless.
    let id = otp_id.to_owned();
    let collection_for_query = Arc::clone(&otp_collection);
    let row = app
        .db()
        .with_conn_retry(move |conn| query_one_by_id(conn, &collection_for_query, &id))
        .await;
    let mut row = match row {
        Ok(Some(row)) => row,
        Ok(None) => {
            tracing::warn!(
                otp_id = %otp_id,
                "unable to find OTP to update its sentTo field (either it was already deleted or the id is non-existing)"
            );
            return Ok(());
        }
        Err(error) => {
            tracing::warn!(%error, otp_id = %otp_id, "unable to find OTP to update its sentTo field");
            return Ok(());
        }
    };
    // `mails/record.go:109-111`: already sent to another target.
    if row
        .get("sentTo")
        .and_then(Value::as_str)
        .is_some_and(|sent_to| !sent_to.is_empty())
    {
        return Ok(());
    }

    // The row the model slots observe and the caller intends to persist: the
    // loaded OTP row plus the address/timestamp this save writes.
    let updated = now_timestamp();
    row.insert("sentTo".to_owned(), Value::String(to.to_owned()));
    row.insert("updated".to_owned(), Value::String(updated.clone()));

    let table = otp_collection.name.clone();
    let sql = format!(
        "UPDATE {} SET `sentTo` = ?1, `updated` = ?2 WHERE `id` = ?3 AND `sentTo` = ''",
        quote_identifier(&table)
    );
    let values = [
        SqlValue::Text(to.to_owned()),
        SqlValue::Text(updated),
        SqlValue::Text(otp_id.to_owned()),
    ];
    let write_app = app.clone();
    app.write_other_model(table, Value::Object(row), ModelAction::Update, move || {
        let app = write_app;
        async move {
            app.db()
                .with_write_retry(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
                .await
                .map(|_| ())
                .map_err(ferrobase_core::Error::from)
        }
    })
    .await
    .map_err(|error| error.to_string())
}

/// Returns the newest non-expired OTP id when the record already has more than
/// 9 of them.
async fn latest_non_expired_otp(
    app: &App,
    collection_ref: &str,
    record_ref: &str,
    cutoff: &str,
) -> Result<Option<String>, ApiError> {
    let sql = format!(
        "SELECT id FROM {} WHERE `collectionRef` = ?1 AND `recordRef` = ?2 AND `created` >= ?3 ORDER BY `created` DESC",
        quote_identifier(ferrobase_auth::COLLECTION_NAME_OTPS)
    );
    let values = vec![
        SqlValue::Text(collection_ref.to_owned()),
        SqlValue::Text(record_ref.to_owned()),
        SqlValue::Text(cutoff.to_owned()),
    ];
    let values_for_query = values.clone();

    app.db()
        .with_conn_retry(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let ids = stmt.query_map(params_from_iter(values_for_query.iter()), |row| {
                row.get::<_, String>(0)
            })?;
            let mut count = 0usize;
            let mut newest = None;
            for id in ids {
                let id = id?;
                if newest.is_none() {
                    newest = Some(id);
                }
                count += 1;
            }
            Ok((count, newest))
        })
        .await
        .map(|(count, newest)| if count > 9 { newest } else { None })
        .map_err(|error| {
            tracing::warn!(%error, "load previous otps failed");
            ApiError::internal("Something went wrong while processing your request.")
        })
}

async fn delete_otp(app: &App, otp_id: &str) -> Result<(), String> {
    let sql = format!(
        "DELETE FROM {} WHERE `id` = ?1",
        quote_identifier(ferrobase_auth::COLLECTION_NAME_OTPS)
    );
    let id = otp_id.to_owned();

    app.db()
        .with_write_retry(move |conn| conn.execute(&sql, [SqlValue::Text(id.clone())]))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn should_verify(record: &Map<String, Value>, sent_to: &str) -> bool {
    if sent_to.is_empty() {
        return false;
    }
    if record.get("verified").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    record.get("email").and_then(Value::as_str) == Some(sent_to)
}

/// Mirrors `Record.SetVerified(true)` plus the optional `SetRandomPassword`
/// pre-hijacking protection.
async fn mark_verified(
    app: &App,
    collection: &Collection,
    record_id: &str,
    rotate_password: bool,
) -> Result<(), String> {
    let table = quote_identifier(&collection.name);
    let mut assignments: Vec<(String, SqlValue)> =
        vec![("verified".to_owned(), SqlValue::Integer(1))];

    if rotate_password {
        let password = ferrobase_auth::random::random_string(30);
        let hash = hash_otp(&password).map_err(|error| error.to_string())?;
        let token_key = ferrobase_auth::random::random_string(50);
        assignments.push(("password".to_owned(), SqlValue::Text(hash)));
        assignments.push(("tokenKey".to_owned(), SqlValue::Text(token_key)));
    }
    // Auth collections are not required to declare the `updated` autodate
    // field; the hard-coded column used to break every auth flow on such
    // schemas (Go always resolves the value through the collection fields).
    if collection.field("updated").is_some() {
        assignments.push(("updated".to_owned(), SqlValue::Text(now_timestamp())));
    }

    let sets = assignments
        .iter()
        .map(|(column, _)| format!("{} = ?", quote_identifier(column)))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("UPDATE {table} SET {sets} WHERE `id` = ?");
    let mut values: Vec<SqlValue> = assignments.into_iter().map(|(_, value)| value).collect();
    values.push(SqlValue::Text(record_id.to_owned()));
    let otp_collection_id = collection.id.clone();
    let otp_record_id = record_id.to_owned();
    app.db()
        .with_write_transaction(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            if rotate_password {
                crate::records::delete_otps_for_record_conn(
                    conn,
                    &otp_collection_id,
                    &otp_record_id,
                )?;
            }
            Ok(())
        })
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn read_object(request: Request) -> Result<Map<String, Value>, ApiError> {
    // `BindBody` accepts JSON, `multipart/form-data` and
    // `application/x-www-form-urlencoded`; auth forms are plain text fields.
    let urlencoded = crate::request_body::is_urlencoded(&request);
    let bytes = to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|_| ApiError::bad_request(LOAD_ERROR))?;
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(Map::new());
    }
    if urlencoded {
        let mut map = Map::new();
        for (name, text) in crate::request_body::parse_urlencoded_pairs(&bytes) {
            crate::request_body::insert_or_append(&mut map, &name, Value::String(text));
        }
        return Ok(map);
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(ApiError::bad_request(LOAD_ERROR)),
    }
}

fn validation_item(code: &str, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

fn validation_error(data: Map<String, Value>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, VALIDATE_ERROR, Value::Object(data))
}

/// Returns the lexicographically comparable `_otps.created` cutoff timestamp
/// (records created at or after it are still valid).
fn cutoff_timestamp(duration: i64) -> String {
    let now = ferrobase_auth::now_unix();
    let cutoff = now.saturating_sub(duration.max(0));
    chrono::DateTime::<chrono::Utc>::from_timestamp(cutoff, 0)
        .unwrap_or(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH)
        .format("%Y-%m-%d %H:%M:%S%.3fZ")
        .to_string()
}

fn parse_timestamp(value: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.3fZ")
        .ok()
        .or_else(|| chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%SZ").ok())
        .map(|date_time| date_time.and_utc().timestamp())
}

/// Loose port of ozzo-validation's `is.EmailFormat` (govalidator `IsEmail`).
fn is_valid_email(value: &str) -> bool {
    if value.len() > 254 || value.chars().any(char::is_whitespace) {
        return false;
    }
    let mut parts = value.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if local.is_empty() || local.len() > 64 || local.starts_with('.') || local.ends_with('.') {
        return false;
    }
    if local.contains("..") {
        return false;
    }
    let local_ok = local
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`{|}~.".contains(ch));
    if !local_ok {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use http_body_util::BodyExt;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tower::ServiceExt;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    async fn test_app(enabled: bool) -> (Arc<App>, axum::Router) {
        let (app, router, _mailer) = test_app_with_mailer(enabled).await;
        (app, router)
    }

    async fn test_app_with_mailer(
        enabled: bool,
    ) -> (
        Arc<App>,
        axum::Router,
        Arc<ferrobase_jobs::mailer::MemoryMailer>,
    ) {
        test_app_with_mailer_dev(enabled, true).await
    }

    async fn test_app_with_mailer_dev(
        enabled: bool,
        dev: bool,
    ) -> (
        Arc<App>,
        axum::Router,
        Arc<ferrobase_jobs::mailer::MemoryMailer>,
    ) {
        let id = next_id();
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-otp-test-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), dev);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        let app = Arc::new(app);
        let mailer = Arc::new(ferrobase_jobs::mailer::MemoryMailer::new());
        app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn ferrobase_jobs::mailer::Mailer>);

        let mut collection = (*app.collection("users").expect("users")).clone();
        let old = collection.clone();
        collection
            .options
            .as_auth_mut()
            .expect("auth options")
            .otp
            .enabled = enabled;
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("enable otp");

        let router = crate::router::router(Arc::clone(&app));
        (app, router, mailer)
    }

    async fn send(
        router: &axum::Router,
        method: Method,
        uri: &str,
        body: &str,
    ) -> (StatusCode, Value) {
        let request = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value)
    }

    async fn seed_user(app: &App, email: &str, verified: bool) -> String {
        let id = format!("u{:014}", next_id());
        let hash = hash_otp("user-password").unwrap();
        let token_key = ferrobase_auth::random::random_string(50);
        let now = now_timestamp();
        let sql = "INSERT INTO users (`id`, `password`, `tokenKey`, `email`, `emailVisibility`, `verified`, `created`, `updated`)
                   VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?6)";
        let verified = i64::from(verified);
        let values = [
            SqlValue::Text(id.clone()),
            SqlValue::Text(hash),
            SqlValue::Text(token_key),
            SqlValue::Text(email.to_owned()),
            SqlValue::Integer(verified),
            SqlValue::Text(now),
        ];
        app.db()
            .with_write(move |conn| conn.execute(sql, params_from_iter(values.iter())))
            .await
            .expect("seed user");
        id
    }

    async fn seed_otp(
        app: &App,
        collection_ref: &str,
        record_ref: &str,
        code: &str,
        created: &str,
        sent_to: &str,
    ) -> String {
        let id = format!("o{:014}", next_id());
        let hash = hash_otp(code).unwrap();
        let sql = "INSERT INTO `_otps` (`id`, `collectionRef`, `recordRef`, `password`, `sentTo`, `created`, `updated`)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)";
        let values = [
            SqlValue::Text(id.clone()),
            SqlValue::Text(collection_ref.to_owned()),
            SqlValue::Text(record_ref.to_owned()),
            SqlValue::Text(hash),
            SqlValue::Text(sent_to.to_owned()),
            SqlValue::Text(created.to_owned()),
        ];
        app.db()
            .with_write(move |conn| conn.execute(sql, params_from_iter(values.iter())))
            .await
            .expect("seed otp");
        id
    }

    async fn otp_count(app: &App) -> i64 {
        app.db()
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM `_otps`", [], |row| row.get(0)))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn request_otp_requires_an_auth_collection() {
        let (_app, router) = test_app(true).await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/_otps/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["status"], 404);
        assert_eq!(
            body["message"],
            "Missing or invalid auth collection context."
        );
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn request_otp_requires_enabled_otp() {
        let (_app, router) = test_app(false).await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["message"],
            "The collection is not configured to allow OTP authentication."
        );
    }

    #[tokio::test]
    async fn request_otp_validates_the_email() {
        let (_app, router) = test_app(true).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "An error occurred while validating the submitted data."
        );
        assert_eq!(
            body["data"]["email"],
            json!({"code": "validation_required", "message": "Cannot be blank."})
        );

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"invalid"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["email"],
            json!({"code": "validation_is_email", "message": "Must be a valid email address."})
        );

        let long = "a".repeat(256);
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            &format!(r#"{{"email":"{long}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["email"]["code"],
            "validation_length_out_of_range"
        );

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "An error occurred while loading the submitted data."
        );
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn request_otp_returns_a_dummy_id_for_unknown_emails() {
        let (app, router) = test_app(true).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"missing@example.com"}"#,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let otp_id = body["otpId"].as_str().expect("otpId");
        assert_eq!(otp_id.len(), 15);
        assert_eq!(otp_count(&app).await, 0);
    }

    #[tokio::test]
    async fn request_otp_stores_a_hashed_single_use_code() {
        let (app, router) = test_app(true).await;
        let user_id = seed_user(&app, "test@example.com", false).await;
        let collection = app.collection("users").unwrap();

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let otp_id = body["otpId"].as_str().expect("otpId").to_owned();

        let row = app
            .db()
            .with_conn({
                let id = otp_id.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT collectionRef, recordRef, password, sentTo FROM `_otps` WHERE id = ?1",
                        [id],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                            ))
                        },
                    )
                }
            })
            .await
            .expect("otp row");

        assert_eq!(row.0, collection.id);
        assert_eq!(row.1, user_id);
        assert!(row.2.starts_with("$2a$10$"));
        // The synchronous send stores the delivery address (Go's
        // `OTP.SetSentTo` after a successful mail).
        assert_eq!(row.3, "test@example.com");
    }

    #[tokio::test]
    async fn request_otp_reuses_the_latest_after_ten_recent_codes() {
        // Go applies the per-user creation limit only outside dev mode.
        let (app, router, mailer) = test_app_with_mailer_dev(true, false).await;
        let user_id = seed_user(&app, "test@example.com", false).await;
        let collection = app.collection("users").unwrap();

        let mut newest = String::new();
        let now = ferrobase_auth::now_unix();
        for index in 0..10 {
            let created = chrono::DateTime::<chrono::Utc>::from_timestamp(now - 9 + index, 0)
                .unwrap()
                .format("%Y-%m-%d %H:%M:%S%.3fZ")
                .to_string();
            newest = seed_otp(&app, &collection.id, &user_id, "12345678", &created, "").await;
        }

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["otpId"], newest);
        assert_eq!(otp_count(&app).await, 10);
        // A reused OTP was already emailed; Go does not send it again.
        assert!(mailer.is_empty());
    }

    #[tokio::test]
    async fn request_otp_dev_mode_always_creates_a_new_code() {
        // Go guards the "> 9 recent OTPs" reuse with `if !e.App.IsDev()`.
        let (app, router, mailer) = test_app_with_mailer_dev(true, true).await;
        let user_id = seed_user(&app, "test@example.com", false).await;
        let collection = app.collection("users").unwrap();

        let mut newest = String::new();
        let now = ferrobase_auth::now_unix();
        for index in 0..10 {
            let created = chrono::DateTime::<chrono::Utc>::from_timestamp(now - 9 + index, 0)
                .unwrap()
                .format("%Y-%m-%d %H:%M:%S%.3fZ")
                .to_string();
            newest = seed_otp(&app, &collection.id, &user_id, "12345678", &created, "").await;
        }

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_ne!(body["otpId"], newest);
        assert_eq!(otp_count(&app).await, 11);
        assert_eq!(mailer.count(), 1, "a fresh OTP is emailed in dev mode");
    }

    #[tokio::test]
    async fn request_otp_has_no_resend_window_in_pocketbase_0423() {
        // `apis/record_auth_otp_request.go` has no `@limit...Email_` store key;
        // only `request-verification` and `request-password-reset` rate limit
        // resends. Two immediate OTP requests must both create and email a new
        // code (Go oracle probe: two distinct otpIds, two mails).
        let (app, router, mailer) = test_app_with_mailer(true).await;
        seed_user(&app, "test@example.com", false).await;

        let (first_status, first) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;
        let (second_status, second) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;

        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(second_status, StatusCode::OK);
        assert_ne!(first["otpId"], second["otpId"]);
        assert_eq!(otp_count(&app).await, 2);
        assert_eq!(mailer.count(), 2);
    }

    #[tokio::test]
    async fn request_otp_emails_the_generated_code() {
        let (app, router, mailer) = test_app_with_mailer(true).await;
        seed_user(&app, "test@example.com", false).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let otp_id = body["otpId"].as_str().expect("otpId").to_owned();
        assert_eq!(mailer.count(), 1);
        let message = mailer.last().expect("OTP email");
        assert_eq!(message.to[0].address, "test@example.com");
        assert_eq!(message.from.name, "Support");
        assert_eq!(message.from.address, "support@example.com");
        assert_eq!(message.subject, "OTP for Acme");
        assert!(message.html.starts_with("\n<!DOCTYPE html"));
        assert!(!message.html.contains("{OTP}"), "{}", message.html);

        // The plaintext code from the email matches the stored bcrypt hash.
        let start = message.html.find("<strong>").expect("code") + "<strong>".len();
        let rest = &message.html[start..];
        let end = rest.find("</strong>").expect("code end");
        let code = &rest[..end];
        assert_eq!(code.len(), 8, "code: {code}");
        assert!(code.chars().all(|ch| ch.is_ascii_digit()));

        let (hash, sent_to) = app
            .db()
            .with_conn({
                let id = otp_id.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT password, sentTo FROM `_otps` WHERE id = ?1",
                        [id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                }
            })
            .await
            .expect("otp row");
        assert!(verify_otp(code, &hash));
        assert_eq!(sent_to, "test@example.com");

        // The emailed code authenticates the record.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &json!({ "otpId": otp_id, "password": code }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["record"]["email"], "test@example.com");
    }

    #[tokio::test]
    async fn request_otp_send_failure_deletes_the_otp() {
        let (app, router, mailer) = test_app_with_mailer(true).await;
        seed_user(&app, "test@example.com", false).await;
        mailer.fail_with("smtp down");

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;

        // Go answers 200 before its background send; the failure only removes
        // the now undeliverable OTP row.
        assert_eq!(status, StatusCode::OK);
        assert!(body["otpId"].as_str().is_some());
        assert!(mailer.is_empty());
        assert_eq!(otp_count(&app).await, 0);
    }

    #[tokio::test]
    async fn request_otp_sends_nothing_for_unknown_emails() {
        let (app, router, mailer) = test_app_with_mailer(true).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"missing@example.com"}"#,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["otpId"].as_str().map(str::len), Some(15));
        assert!(mailer.is_empty());
        assert_eq!(otp_count(&app).await, 0);
    }

    /// PocketBase v0.42.3 does not register `/auth-request-otp`; POST is the
    /// router's generic 404 and GET the static-file 404.
    #[tokio::test]
    async fn auth_request_otp_alias_is_gone() {
        let (app, router) = test_app(true).await;
        seed_user(&app, "test@example.com", false).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "The requested resource wasn't found.");

        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections/users/auth-request-otp",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "File not found.");

        // The canonical route keeps working.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/request-otp",
            r#"{"email":"test@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["otpId"].as_str().is_some());
    }

    #[tokio::test]
    async fn with_otp_requires_enabled_otp() {
        let (_app, router) = test_app(false).await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            r#"{"otpId":"test","password":"123456"}"#,
        )
        .await;

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["message"],
            "The collection is not configured to allow OTP authentication."
        );
    }

    #[tokio::test]
    async fn with_otp_validates_the_payload() {
        let (_app, router) = test_app(true).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["otpId"],
            json!({"code": "validation_required", "message": "Cannot be blank."})
        );
        assert_eq!(
            body["data"]["password"],
            json!({"code": "validation_required", "message": "Cannot be blank."})
        );

        let long_otp = "a".repeat(256);
        let long_password = "a".repeat(72);
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{long_otp}","password":"{long_password}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["otpId"]["code"],
            "validation_length_out_of_range"
        );
        assert_eq!(
            body["data"]["password"]["code"],
            "validation_length_out_of_range"
        );
    }

    #[tokio::test]
    async fn with_otp_rejects_unknown_and_wrong_collection_codes() {
        let (app, router) = test_app(true).await;
        let user_id = seed_user(&app, "test@example.com", false).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            r#"{"otpId":"missing","password":"12345678"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid or expired OTP.");

        let otp_id = seed_otp(
            &app,
            "pbc_other",
            &user_id,
            "12345678",
            &now_timestamp(),
            "",
        )
        .await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{otp_id}","password":"12345678"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid or expired OTP.");
        assert_eq!(otp_count(&app).await, 1);
    }

    #[tokio::test]
    async fn with_otp_rejects_expired_and_wrong_codes_without_consuming() {
        let (app, router) = test_app(true).await;
        let user_id = seed_user(&app, "test@example.com", false).await;
        let collection = app.collection("users").unwrap();

        let expired = seed_otp(
            &app,
            &collection.id,
            &user_id,
            "12345678",
            "2000-01-01 00:00:00.000Z",
            "",
        )
        .await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{expired}","password":"12345678"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid or expired OTP.");

        let wrong = seed_otp(
            &app,
            &collection.id,
            &user_id,
            "12345678",
            &now_timestamp(),
            "",
        )
        .await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{wrong}","password":"87654321"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid or expired OTP.");
        assert_eq!(otp_count(&app).await, 2);
    }

    #[tokio::test]
    async fn with_otp_authenticates_and_consumes_the_code() {
        let (app, router) = test_app(true).await;
        let user_id = seed_user(&app, "test@example.com", false).await;
        let collection = app.collection("users").unwrap();
        let otp_id = seed_otp(
            &app,
            &collection.id,
            &user_id,
            "12345678",
            &now_timestamp(),
            "",
        )
        .await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{otp_id}","password":"12345678"}}"#),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["record"]["email"], "test@example.com");
        assert_eq!(body["record"]["collectionName"], "users");
        assert!(body["record"].get("password").is_none());
        assert!(body["record"].get("tokenKey").is_none());

        let token = body["token"].as_str().expect("token");
        let token_key = crate::auth::load_token_key(&app, &collection, &user_id)
            .await
            .unwrap();
        let secret = collection
            .options
            .as_auth()
            .unwrap()
            .auth_token
            .secret
            .clone();
        let claims = ferrobase_auth::jwt::verify_record_token_at(
            token,
            &token_key,
            &secret,
            &[ferrobase_auth::jwt::TokenType::Auth],
            ferrobase_auth::now_unix(),
        )
        .expect("valid auth token");
        assert_eq!(claims.id, user_id);

        assert_eq!(otp_count(&app).await, 0);
    }

    #[tokio::test]
    async fn with_otp_marks_the_record_verified_when_the_code_was_sent_to_its_email() {
        let (app, router) = test_app(true).await;
        let user_id = seed_user(&app, "test@example.com", false).await;
        let collection = app.collection("users").unwrap();
        let otp_id = seed_otp(
            &app,
            &collection.id,
            &user_id,
            "12345678",
            &now_timestamp(),
            "test@example.com",
        )
        .await;
        // A second pending OTP must also be cleared: verifying an email-sent
        // code rotates `tokenKey` (F4).
        seed_otp(
            &app,
            &collection.id,
            &user_id,
            "87654321",
            &now_timestamp(),
            "",
        )
        .await;
        assert_eq!(otp_count(&app).await, 2);

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{otp_id}","password":"12345678"}}"#),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["record"]["verified"], true);
        assert_eq!(
            otp_count(&app).await,
            0,
            "rotating tokenKey must delete every pending OTP (F4)"
        );
    }
}
