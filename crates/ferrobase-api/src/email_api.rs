//! Record auth email endpoints: verification, password reset and email change.
//!
//! Ports `apis/record_auth_verification_request.go`,
//! `apis/record_auth_verification_confirm.go`,
//! `apis/record_auth_password_reset_request.go`,
//! `apis/record_auth_password_reset_confirm.go`,
//! `apis/record_auth_email_change_request.go` and
//! `apis/record_auth_email_change_confirm.go`.
//!
//! # Delivery
//!
//! PocketBase emails a stateless JWT link for each of these flows. Ferrobase
//! renders the collection's configured template, generates the same token the
//! email embeds and delivers the message through [`App::mailer`] (SMTP when
//! enabled, otherwise the `sendmail` fallback, or a test override).
//!
//! Delivery is *synchronous* before the response so transport failures are
//! observable and no state can dangle:
//!
//! * `request-email-change` mirrors Go's synchronous `SendRecordChangeEmail`
//!   and answers `400 Failed to request email change.` when the transport
//!   fails;
//! * `request-verification` / `request-password-reset` keep Go's background
//!   delivery contract (always `204`, failures only logged) because PocketBase
//!   fires those mails with `routine.FireAndForget`.
//!
//! The `confirm-*` handlers verify those tokens, mutate the record and answer
//! `204` — v0.42.3 does **not** return an auth token from these endpoints (see
//! the Go confirmation handlers' final `e.NoContent(http.StatusNoContent)` and
//! the bundled admin UI API docs).
//!
//! # Enumeration protection
//!
//! `request-verification` and `request-password-reset` always answer `204` for
//! unknown emails, mirroring PocketBase.
//!
//! # Resend limiter
//!
//! Both request endpoints implement PocketBase's 2 minute limiter: after a
//! send they store `@limitVerificationEmail_<collectionId><recordId>` (or
//! `@limitPasswordResetEmail_<collectionId><recordId>`) in [`App::store`].
//! A repeat request inside that window still answers `204` but sends nothing,
//! so the token from the first email remains the current one. Verification
//! arms the window even when delivery fails (Go logs the error and then calls
//! `Store().Set` regardless); password reset arms it only after a successful
//! send because Go returns early on failure.
//!
//! # Hooks
//!
//! Every handler fires the matching PocketBase auth request hook through
//! [`ferrobase_core::AppHooks`] (tagged with the collection name **and** id):
//!
//! | Endpoint | Hook | Fires |
//! |---|---|---|
//! | `request-verification` | `on_record_request_verification_request` | after the record lookup and the resend limiter check, before the mail — also when the record is already verified (PocketBase's callback then answers `204` without mailing). The callback reads the record back: flipping `verified` skips the mail, rewriting `email` changes the recipient |
//! | `confirm-verification` | `on_record_confirm_verification_request` | after the token check, before the record is marked verified |
//! | `request-password-reset` | `on_record_request_password_reset_request` | after the record and resend limiter checks, before the mail |
//! | `confirm-password-reset` | `on_record_confirm_password_reset_request` | after the token/password checks, before `set_password` |
//! | `request-email-change` | `on_record_request_email_change_request` | after validation, before the confirmation mail |
//! | `confirm-email-change` | `on_record_confirm_email_change_request` | after the token/password checks, before `set_email` |
//!
//! The handlers read `record` (request-verification), `password`
//! (confirm-password-reset) and `new_email` (both email-change flows) back from
//! the event, so a hook can replace them. For `request-verification` the
//! read-back record decides the flow, exactly like PocketBase's callback: a
//! record left verified answers `204` without a mail or a resend window, and a
//! rewritten `email` becomes the recipient (and the token claim). A handler
//! error aborts the flow with PocketBase's generic `400` envelope.
//!
//! Every trigger is a chain ([`crate::auth_hooks::trigger`]): the mail/write
//! after the trigger point is the chain's terminal default, so a handler that
//! returns without `next()` sends nothing, writes nothing and answers `200 OK`
//! with an empty body. The event is read back once the chain returns, so a
//! replacement made after `next()` is still honoured.
//!
//! # Not implemented
//!
//! * the `OnMailer*` hooks are not fired.

use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_auth::jwt::{self, TokenType};
use ferrobase_auth::password::{hash_password_with_cost, verify_password};
use ferrobase_core::{
    App, RecordConfirmEmailChangeRequestEvent, RecordConfirmPasswordResetRequestEvent,
    RecordConfirmVerificationRequestEvent, RecordRequestEmailChangeRequestEvent,
    RecordRequestPasswordResetRequestEvent, RecordRequestVerificationRequestEvent,
};
use ferrobase_record::{Record, RequestContext};
use ferrobase_schema::{Collection, CollectionType, FieldType, quote_identifier};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value, json};

use crate::auth::AuthContext;
use crate::auth_api::{auth_collection, missing_auth_collection_context};
use crate::error::ApiError;
use crate::record_hooks;
use crate::record_mails;
use crate::records::{REQUEST_CONTEXT_DEFAULT, RequestInfo, now_timestamp};

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

const LOAD_ERROR: &str = "An error occurred while loading the submitted data.";
const VALIDATE_ERROR: &str = "An error occurred while validating the submitted data.";

const SUPERUSERS_COLLECTION: &str = "_superusers";

const SUPERUSERS_VERIFIED: &str = "All superusers are verified by default.";
const SUPERUSERS_EMAIL_CHANGE: &str = "All superusers can change their emails directly.";
const PASSWORD_AUTH_DISABLED: &str =
    "The collection is not configured to allow password authentication.";
const UNAUTHORIZED_RECORD: &str = "The request requires valid record authorization token.";

const INVALID_VERIFICATION_TOKEN: &str = "Invalid or expired verification token.";
const INVALID_PASSWORD_RESET_TOKEN: &str = "Invalid or expired password reset token.";
const FAILED_REQUEST_EMAIL_CHANGE: &str = "Failed to request email change.";
const FAILED_SET_PASSWORD: &str = "Failed to set new password.";
const FAILED_EMAIL_CHANGE: &str = "Failed to confirm email change.";
const FAILED_VERIFICATION_SAVE: &str = "An error occurred while saving the verified state.";

/// PocketBase's auth email resend window
/// (`time.AfterFunc(2*time.Minute, ...)` in the Go request handlers).
const AUTH_RESEND_TTL: Duration = Duration::from_secs(2 * 60);

/// Captures the request metadata an auth hook event carries.
///
/// The request body is only parsed after the handler read it, so the caller
/// stores it on the returned value (or skips the capture when the hook is
/// empty). This keeps the no-hook path free of header/body copies.
fn capture_request_info(request: &Request, bound: bool) -> Option<RequestInfo> {
    bound.then(|| RequestInfo::from_http(request, REQUEST_CONTEXT_DEFAULT))
}

/// Builds the [`RequestContext`] of an auth hook event from the captured
/// request and the authenticated record (if any).
fn hook_context(auth: Option<&AuthContext>, request: Option<&RequestInfo>) -> RequestContext {
    record_hooks::request_context(auth, request)
}

/// Hydrates a stored row map into the record model an auth hook receives.
///
/// Returns `None` when the map cannot be hydrated; the caller then fires the
/// hook without a record rather than failing the request.
fn hook_record(collection: &Collection, values: &Map<String, Value>) -> Option<Record> {
    let mut data = values.clone();
    data.remove("collectionId");
    data.remove("collectionName");
    Record::from_data(Arc::new(collection.clone()), data).ok()
}

/// `getVerificationResendKey` in `apis/record_auth_verification_request.go`.
///
/// Go concatenates the collection id and the record id without a separator.
fn verification_resend_key(collection_id: &str, record_id: &str) -> String {
    format!("@limitVerificationEmail_{collection_id}{record_id}")
}

/// `getPasswordResetResendKey` in `apis/record_auth_password_reset_request.go`.
fn password_reset_resend_key(collection_id: &str, record_id: &str) -> String {
    format!("@limitPasswordResetEmail_{collection_id}{record_id}")
}

/// `POST /api/collections/{collection}/request-verification`
pub(crate) async fn request_verification(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Some(response) = method_guard(&request) {
        return response;
    }

    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };
    if collection.name == SUPERUSERS_COLLECTION {
        return ApiError::bad_request(SUPERUSERS_VERIFIED).into_response();
    }

    let hook = &app.hooks().on_record_request_verification_request;
    let mut request_info = capture_request_info(&request, !hook.is_empty());

    let body = match read_object(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if let Some(info) = request_info.as_mut() {
        info.body = Some(body.clone());
    }
    let Some(email) = string_field(&body, "email") else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };

    let mut data = Map::new();
    validate_email(&mut data, &email);
    if !data.is_empty() {
        return validation_error(data).into_response();
    }

    // PocketBase's trigger surface (`apis/record_auth_verification_request.go`):
    //
    // * unknown email — eager `204` and a returned error, *before* the hook
    //   (`:34-39`);
    // * unverified record inside its 2 minute resend window — eager `204`,
    //   *before* the hook (`:41-48`);
    // * every other record — including an **already verified** one — reaches
    //   `OnRecordRequestVerificationRequest` (`:53`). The default callback
    //   checks `Record.Verified()` *after* the handlers (`:54-56`) and only an
    //   unverified record is mailed and rate limited (`:58-73`).
    //
    // Because no response is written before the hook on that last path, a
    // handler error surfaces as PocketBase's generic `400` envelope.
    if let Some(record) = load_by_email(&app, &collection, &email).await
        && let Some(record_id) = record.get("id").and_then(Value::as_str)
    {
        let already_verified = record.get("verified").and_then(Value::as_bool) == Some(true);
        let resend_key = verification_resend_key(&collection.id, record_id);

        // Go's limiter guard is `!record.Verified() && Store().Has(key)`: a
        // verified record is never resend-limited, so its hook fires on every
        // request. The key is built from the *stored* row (`resendKey` in
        // `:41`), so a handler that replaces the record cannot move the window
        // onto another row.
        if !already_verified && app.store().has(&resend_key) {
            // Go writes 204 eagerly and reports "try again later" through its
            // error handler, keeping the response indistinguishable.
            return StatusCode::NO_CONTENT.into_response();
        }

        // PocketBase fires this hook after the record lookup (and, for
        // unverified records, the resend check) and before the callback's
        // `Verified()` branch. The callback is the chain's default, so a
        // handler that returns without `next()` skips the mail and the window.
        let mut record = record;
        let event_record = (!hook.is_empty())
            .then(|| hook_record(&collection, &record))
            .flatten();
        let default_app = Arc::clone(&app);
        let default_collection = Arc::clone(&collection);
        let response = crate::auth_hooks::trigger(
            &app,
            hook,
            &collection,
            || {
                RecordRequestVerificationRequestEvent::new(
                    (*collection).clone(),
                    None,
                    hook_context(None, request_info.as_ref()),
                )
                .with_record(event_record)
                .with_identity(&email, "email")
                .with_request(crate::auth_hooks::hook_request(request_info.as_ref()))
            },
            move |event| {
                let app = Arc::clone(&default_app);
                let collection = Arc::clone(&default_collection);
                Box::pin(async move {
                    // Read the record back. PocketBase's default callback reads
                    // `e.Record` for its `Verified()` branch (`:54-56`) and as
                    // the mail target (`:61`), so a handler that flips
                    // `verified` answers `204` without mailing, and a rewritten
                    // `email` becomes the recipient (and the token claim). A
                    // handler that clears the record keeps the loaded row, i.e.
                    // the pre-hook behaviour.
                    if let Some(hooked) = event.record.as_ref() {
                        record = hooked.to_api_map();
                    }

                    // Post-hook `Verified()` (`:54-56`): no mail and no resend
                    // window.
                    if record.get("verified").and_then(Value::as_bool) != Some(true) {
                        // Go fires this mail in the background and always
                        // answers 204; keep the same response contract while
                        // delivering synchronously.
                        if let Err(error) =
                            record_mails::send_record_verification(&app, &collection, &record).await
                        {
                            tracing::warn!(%error, "failed to send verification email");
                        }

                        // Go arms the limiter after the send attempt, even when
                        // it failed: `Store().Set` sits outside the `if err !=
                        // nil` block. Only a real send attempt reaches here.
                        app.store().set(resend_key, AUTH_RESEND_TTL);
                    }

                    Ok(StatusCode::NO_CONTENT.into_response())
                })
            },
        )
        .await;
        return match response {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
    }

    StatusCode::NO_CONTENT.into_response()
}

/// `POST /api/collections/{collection}/confirm-verification`
pub(crate) async fn confirm_verification(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Some(response) = method_guard(&request) {
        return response;
    }

    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };
    if collection.name == SUPERUSERS_COLLECTION {
        return ApiError::bad_request(SUPERUSERS_VERIFIED).into_response();
    }

    let hook = &app.hooks().on_record_confirm_verification_request;
    let mut request_info = capture_request_info(&request, !hook.is_empty());

    let body = match read_object(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if let Some(info) = request_info.as_mut() {
        info.body = Some(body.clone());
    }
    let Some(token) = string_field(&body, "token") else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };

    let mut data = Map::new();
    let mut token_record = None;
    if token.is_empty() {
        data.insert("token".to_owned(), required_error());
    } else {
        match check_verification_token(&app, &collection, &token).await {
            Ok(record) => token_record = Some(record),
            Err(item) => {
                data.insert("token".to_owned(), item);
            }
        }
    }
    if !data.is_empty() {
        return validation_error(data).into_response();
    }

    let Some(record) = token_record else {
        return ApiError::bad_request(INVALID_VERIFICATION_TOKEN).into_response();
    };

    // PocketBase fires this hook after the token check and before
    // `SetVerified` + Save; already-verified records reach it too and the
    // default handler then skips the write. A handler that returns without
    // `next()` skips the write.
    let stored = if hook.is_empty() {
        None
    } else {
        load_by_id(&app, &collection, &record.id).await
    };
    let event_record = stored
        .as_ref()
        .and_then(|values| hook_record(&collection, values));
    let default_app = Arc::clone(&app);
    let default_collection = Arc::clone(&collection);
    let response = crate::auth_hooks::trigger(
        &app,
        hook,
        &collection,
        || {
            RecordConfirmVerificationRequestEvent::new(
                (*collection).clone(),
                None,
                hook_context(None, request_info.as_ref()),
            )
            .with_token(&token)
            .with_record(event_record)
            .with_request(crate::auth_hooks::hook_request(request_info.as_ref()))
        },
        move |_event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            Box::pin(async move {
                // Already verified records are left untouched (no `updated`
                // bump).
                if !record.verified {
                    // Similar to the OTP flow, enforce an extra password reset
                    // guard when password auth may be enabled later (less prone
                    // to pre-hijacking).
                    let password_auth_enabled = collection
                        .options
                        .as_auth()
                        .map(|options| options.password_auth.enabled)
                        .unwrap_or(false);
                    if let Err(error) =
                        set_verified(&app, &collection, &record, !password_auth_enabled).await
                    {
                        tracing::warn!(%error, "failed to save the verified state");
                        return Ok(ApiError::bad_request(FAILED_VERIFICATION_SAVE).into_response());
                    }
                }

                Ok(StatusCode::NO_CONTENT.into_response())
            })
        },
    )
    .await;
    match response {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// `POST /api/collections/{collection}/request-password-reset`
pub(crate) async fn request_password_reset(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Some(response) = method_guard(&request) {
        return response;
    }

    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };
    if !collection
        .options
        .as_auth()
        .map(|options| options.password_auth.enabled)
        .unwrap_or(false)
    {
        return ApiError::bad_request(PASSWORD_AUTH_DISABLED).into_response();
    }

    let hook = &app.hooks().on_record_request_password_reset_request;
    let mut request_info = capture_request_info(&request, !hook.is_empty());

    let body = match read_object(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if let Some(info) = request_info.as_mut() {
        info.body = Some(body.clone());
    }
    let Some(email) = string_field(&body, "email") else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };

    let mut data = Map::new();
    validate_email(&mut data, &email);
    if !data.is_empty() {
        return validation_error(data).into_response();
    }

    if let Some(record) = load_by_email(&app, &collection, &email).await
        && let Some(record_id) = record.get("id").and_then(Value::as_str)
    {
        let resend_key = password_reset_resend_key(&collection.id, record_id);
        if app.store().has(&resend_key) {
            // Go writes 204 eagerly and reports "try again later" through its
            // error handler, keeping the response indistinguishable.
            return StatusCode::NO_CONTENT.into_response();
        }

        // PocketBase fires this hook after the record and resend checks and
        // before the (background) reset mail. The mail is the chain's default:
        // a handler that returns without `next()` sends nothing.
        let event_record = (!hook.is_empty())
            .then(|| hook_record(&collection, &record))
            .flatten();
        let default_app = Arc::clone(&app);
        let default_collection = Arc::clone(&collection);
        let response = crate::auth_hooks::trigger(
            &app,
            hook,
            &collection,
            || {
                RecordRequestPasswordResetRequestEvent::new(
                    (*collection).clone(),
                    None,
                    hook_context(None, request_info.as_ref()),
                )
                .with_record(event_record)
                .with_identity(&email, "email")
                .with_request(crate::auth_hooks::hook_request(request_info.as_ref()))
            },
            move |_event| {
                let app = Arc::clone(&default_app);
                let collection = Arc::clone(&default_collection);
                Box::pin(async move {
                    // Go fires this mail in the background and always answers
                    // 204; keep the same response contract while delivering
                    // synchronously.
                    match record_mails::send_record_password_reset(&app, &collection, &record).await
                    {
                        Ok(()) => app.store().set(resend_key, AUTH_RESEND_TTL),
                        Err(error) => {
                            // Go returns from the background goroutine before
                            // calling `Store().Set`, so a failed send starts no
                            // cooldown.
                            tracing::warn!(%error, "failed to send password reset email");
                        }
                    }

                    Ok(StatusCode::NO_CONTENT.into_response())
                })
            },
        )
        .await;
        return match response {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
    }

    StatusCode::NO_CONTENT.into_response()
}

/// `POST /api/collections/{collection}/confirm-password-reset`
pub(crate) async fn confirm_password_reset(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Some(response) = method_guard(&request) {
        return response;
    }

    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };

    let hook = &app.hooks().on_record_confirm_password_reset_request;
    let mut request_info = capture_request_info(&request, !hook.is_empty());

    let body = match read_object(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if let Some(info) = request_info.as_mut() {
        info.body = Some(body.clone());
    }
    let Some(token) = string_field(&body, "token") else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };
    let Some(password) = string_field(&body, "password") else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };
    let Some(password_confirm) = string_field(&body, "passwordConfirm") else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };

    let mut data = Map::new();
    let mut token_record = None;
    if token.is_empty() {
        data.insert("token".to_owned(), required_error());
    } else {
        match check_password_reset_token(&app, &collection, &token).await {
            Ok(record) => token_record = Some(record),
            Err(item) => {
                data.insert("token".to_owned(), item);
            }
        }
    }

    // The password field minimum comes from the collection field options
    // (PocketBase falls back to 1 when unset); the upper bound is always 255.
    let min = password_min(&collection);
    let length = i64::try_from(password.len()).unwrap_or(i64::MAX);
    if password.is_empty() {
        data.insert("password".to_owned(), required_error());
    } else if length < min || length > 255 {
        data.insert("password".to_owned(), length_error(min, 255));
    }
    if password_confirm.is_empty() {
        data.insert("passwordConfirm".to_owned(), required_error());
    } else if password_confirm != password {
        data.insert(
            "passwordConfirm".to_owned(),
            validation_item("validation_values_mismatch", "Values don't match."),
        );
    }
    if !data.is_empty() {
        return validation_error(data).into_response();
    }

    let Some(record) = token_record else {
        return ApiError::bad_request(INVALID_PASSWORD_RESET_TOKEN).into_response();
    };

    // The record field validator enforces the remaining constraints (bcrypt max
    // length, optional pattern). PocketBase surfaces these from `Save`, hence
    // the different message and a `password`-keyed error item.
    if let Some(item) = password_field_error(&collection, &password) {
        let mut data = Map::new();
        data.insert("password".to_owned(), item);
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            FAILED_SET_PASSWORD,
            Value::Object(data),
        )
        .into_response();
    }

    // PocketBase fires this hook after the token/password checks and before
    // `SetPassword` + Save. The plaintext is carried on the event, so a handler
    // may replace the new password (even after `next()`, because the event is
    // read back once the chain returns) and the replacement is what gets
    // hashed. A handler that returns without `next()` skips the write.
    let stored = if hook.is_empty() {
        None
    } else {
        load_by_id(&app, &collection, &record.id).await
    };
    let event_record = stored
        .as_ref()
        .and_then(|values| hook_record(&collection, values));
    let default_app = Arc::clone(&app);
    let default_collection = Arc::clone(&collection);
    let default_password = password.clone();
    let response = crate::auth_hooks::trigger(
        &app,
        hook,
        &collection,
        || {
            RecordConfirmPasswordResetRequestEvent::new(
                (*collection).clone(),
                None,
                hook_context(None, request_info.as_ref()),
            )
            .with_token(&token)
            .with_password(password)
            .with_record(event_record)
            .with_request(crate::auth_hooks::hook_request(request_info.as_ref()))
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            Box::pin(async move {
                let password = event.password.clone().unwrap_or(default_password);
                if let Err(error) = set_password(&app, &collection, &record, &password).await {
                    tracing::warn!(%error, "failed to reset the password");
                    return Ok(ApiError::bad_request(FAILED_SET_PASSWORD).into_response());
                }

                Ok(StatusCode::NO_CONTENT.into_response())
            })
        },
    )
    .await;
    match response {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// `POST /api/collections/{collection}/request-email-change`
pub(crate) async fn request_email_change(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Some(response) = method_guard(&request) {
        return response;
    }

    // PocketBase guards this route with `RequireSameCollectionContextAuth`:
    // a guest gets 401 and a record from another auth collection gets 403
    // (with the *authenticated* collection name in the message).
    let auth = match require_collection_auth(&app, &request, &name) {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };

    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };
    if collection.name == SUPERUSERS_COLLECTION {
        return ApiError::bad_request(SUPERUSERS_EMAIL_CHANGE).into_response();
    }

    let hook = &app.hooks().on_record_request_email_change_request;
    let mut request_info = capture_request_info(&request, !hook.is_empty());

    let body = match read_object(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if let Some(info) = request_info.as_mut() {
        info.body = Some(body.clone());
    }
    let Some(new_email) = string_field(&body, "newEmail") else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };

    let record = load_by_id(&app, &collection, &auth.record.id).await;
    let current_email = record
        .as_ref()
        .and_then(|record| record.get("email"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_default();

    let mut data = Map::new();
    if new_email.is_empty() {
        data.insert("newEmail".to_owned(), required_error());
    } else if new_email.len() > 255 {
        data.insert("newEmail".to_owned(), length_error(1, 255));
    } else if !is_valid_email(&new_email) {
        data.insert("newEmail".to_owned(), is_email_error());
    } else if new_email == current_email {
        data.insert(
            "newEmail".to_owned(),
            validation_item("validation_not_in_invalid", "Must not be in list."),
        );
    } else if find_by_email(&app, &collection, &new_email).await.is_some() {
        data.insert(
            "newEmail".to_owned(),
            validation_item("validation_invalid_new_email", "Invalid new email address."),
        );
    }
    if !data.is_empty() {
        return validation_error(data).into_response();
    }

    // Go sends this one synchronously and surfaces transport failures.
    let Some(record) = record else {
        return ApiError::bad_request(FAILED_REQUEST_EMAIL_CHANGE).into_response();
    };

    // PocketBase fires this hook after validation and before the synchronous
    // confirmation mail; `event.new_email` is read back, so a handler may
    // redirect the mail (and the token payload) to another address. The mail is
    // the chain's default: a handler that returns without `next()` sends
    // nothing.
    let event_record = (!hook.is_empty())
        .then(|| hook_record(&collection, &record))
        .flatten();
    let actor = record_hooks::actor_from_auth(Some(&auth));
    let default_app = Arc::clone(&app);
    let default_collection = Arc::clone(&collection);
    let default_new_email = new_email.clone();
    let response = crate::auth_hooks::trigger(
        &app,
        hook,
        &collection,
        || {
            RecordRequestEmailChangeRequestEvent::new(
                (*collection).clone(),
                actor,
                hook_context(Some(&auth), request_info.as_ref()),
            )
            .with_record(event_record)
            .with_identity(&current_email, "email")
            .with_new_email(new_email)
            .with_request(crate::auth_hooks::hook_request(request_info.as_ref()))
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            Box::pin(async move {
                let new_email = event.new_email.clone().unwrap_or(default_new_email);
                if let Err(error) =
                    record_mails::send_record_change_email(&app, &collection, &record, &new_email)
                        .await
                {
                    tracing::warn!(%error, "failed to send the email change confirmation");
                    return Ok(ApiError::bad_request(FAILED_REQUEST_EMAIL_CHANGE).into_response());
                }

                Ok(StatusCode::NO_CONTENT.into_response())
            })
        },
    )
    .await;
    match response {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// `POST /api/collections/{collection}/confirm-email-change`
pub(crate) async fn confirm_email_change(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Some(response) = method_guard(&request) {
        return response;
    }

    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };
    if collection.name == SUPERUSERS_COLLECTION {
        return ApiError::bad_request(SUPERUSERS_EMAIL_CHANGE).into_response();
    }

    let hook = &app.hooks().on_record_confirm_email_change_request;
    let mut request_info = capture_request_info(&request, !hook.is_empty());

    let body = match read_object(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if let Some(info) = request_info.as_mut() {
        info.body = Some(body.clone());
    }
    let Some(token) = string_field(&body, "token") else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };
    let Some(password) = string_field(&body, "password") else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };

    let mut data = Map::new();
    let mut parsed = None;
    if token.is_empty() {
        data.insert("token".to_owned(), required_error());
    } else {
        match check_email_change_token(&app, &collection, &token).await {
            Ok(value) => parsed = Some(value),
            Err(item) => {
                data.insert("token".to_owned(), item);
            }
        }
    }

    if password.is_empty() {
        data.insert("password".to_owned(), required_error());
    } else if password.len() > 100 {
        data.insert("password".to_owned(), length_error(1, 100));
    } else if !parsed
        .as_ref()
        .is_some_and(|(record, _)| verify_password(&password, &record.password_hash))
    {
        data.insert(
            "password".to_owned(),
            validation_item(
                "validation_invalid_password",
                "Missing or invalid auth record password.",
            ),
        );
    }
    if !data.is_empty() {
        return validation_error(data).into_response();
    }

    let Some((record, new_email)) = parsed else {
        return ApiError::bad_request("Invalid or expired token.").into_response();
    };

    // PocketBase fires this hook after the token/password checks and before
    // `SetEmail` + `SetVerified` + Save; `event.new_email` is read back, so a
    // handler may replace the address that gets stored (even after `next()`).
    // A handler that returns without `next()` skips the write.
    let stored = if hook.is_empty() {
        None
    } else {
        load_by_id(&app, &collection, &record.id).await
    };
    let event_record = stored
        .as_ref()
        .and_then(|values| hook_record(&collection, values));
    let default_app = Arc::clone(&app);
    let default_collection = Arc::clone(&collection);
    let default_new_email = new_email.clone();
    let response = crate::auth_hooks::trigger(
        &app,
        hook,
        &collection,
        || {
            RecordConfirmEmailChangeRequestEvent::new(
                (*collection).clone(),
                None,
                hook_context(None, request_info.as_ref()),
            )
            .with_token(&token)
            .with_new_email(new_email)
            .with_record(event_record)
            .with_request(crate::auth_hooks::hook_request(request_info.as_ref()))
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            Box::pin(async move {
                let new_email = event.new_email.clone().unwrap_or(default_new_email);
                if let Err(error) = set_email(&app, &collection, &record, &new_email).await {
                    tracing::warn!(%error, "failed to confirm the email change");
                    return Ok(ApiError::bad_request(FAILED_EMAIL_CHANGE).into_response());
                }

                Ok(StatusCode::NO_CONTENT.into_response())
            })
        },
    )
    .await;
    match response {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

// ---------------------------------------------------------------------------
// Token handling
// ---------------------------------------------------------------------------

/// An auth record whose action token signature and expiration were verified.
struct TokenRecord {
    id: String,
    /// Current record email.
    email: String,
    verified: bool,
    password_hash: String,
    collection: Arc<Collection>,
    /// `email` claim of the token (may be empty).
    claim_email: String,
}

/// Unverified JWT payload access, mirroring Go's `security.ParseUnverifiedJWT`.
///
/// This deliberately ignores the expiration: PocketBase reads claims first and
/// only validates the signature/expiration in `FindAuthRecordByToken`.
fn parse_unverified(token: &str) -> Option<Map<String, Value>> {
    let parts: Vec<&str> = token.split('.').collect();
    // golang-jwt's `ParseUnverified` requires exactly three segments and a
    // JSON object header/payload. It does not look at the signature here.
    if parts.len() != 3 {
        return None;
    }
    let header = base64url_decode(parts[0])?;
    if !matches!(
        serde_json::from_slice::<Value>(&header).ok()?,
        Value::Object(_)
    ) {
        return None;
    }
    let payload = base64url_decode(parts[1])?;
    match serde_json::from_slice::<Value>(&payload).ok()? {
        Value::Object(claims) => Some(claims),
        _ => None,
    }
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

fn claim(claims: &Map<String, Value>, name: &str) -> String {
    claims
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// `FindAuthRecordByToken` (core/record_query.go): validates the claims, loads
/// the record and verifies the signature/expiration with the token-type secret.
async fn find_record_by_token(app: &App, token: &str, expected: TokenType) -> Option<TokenRecord> {
    let claims = parse_unverified(token)?;
    let id = claim(&claims, "id");
    let collection_id = claim(&claims, "collectionId");
    let token_type = claim(&claims, "type");
    if id.is_empty() || collection_id.is_empty() || token_type.is_empty() {
        return None;
    }
    if token_type != expected.as_str() {
        return None;
    }

    let collection = app.collection(&collection_id)?;
    if collection.collection_type != CollectionType::Auth {
        return None;
    }
    let secret = token_secret(&collection, expected)?;

    let table = quote_identifier(&collection.name);
    let sql = format!("SELECT email, verified, tokenKey, password FROM {table} WHERE id = ?1");
    let record_id = id.clone();
    let collection_for_query = Arc::clone(&collection);
    let row = app
        .db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, rusqlite::params![record_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
        })
        .await
        .ok()??;

    // Signature + expiration check with the per-type collection secret.
    jwt::verify_record_token(token, &row.2, secret, &[expected]).ok()?;

    Some(TokenRecord {
        id,
        email: row.0,
        verified: row.1 != 0,
        password_hash: row.3,
        collection: collection_for_query,
        claim_email: claim(&claims, "email"),
    })
}

async fn check_verification_token(
    app: &App,
    collection: &Collection,
    token: &str,
) -> Result<TokenRecord, Value> {
    // `ParseUnverifiedJWT` failures (and a valid token without the claim) yield
    // the missing-claim error before any signature check.
    let claim_email = parse_unverified(token)
        .map(|claims| claim(&claims, "email"))
        .unwrap_or_default();
    if claim_email.is_empty() {
        return Err(validation_item(
            "validation_invalid_token_claims",
            "Missing email token claim.",
        ));
    }

    let Some(record) = find_record_by_token(app, token, TokenType::Verification).await else {
        return Err(invalid_token_error());
    };
    if record.collection.id != collection.id {
        return Err(collection_mismatch_error());
    }
    if record.email != claim_email {
        return Err(validation_item(
            "validation_token_email_mismatch",
            "The record email doesn't match with the requested token claims.",
        ));
    }
    Ok(record)
}

async fn check_password_reset_token(
    app: &App,
    collection: &Collection,
    token: &str,
) -> Result<TokenRecord, Value> {
    let Some(record) = find_record_by_token(app, token, TokenType::PasswordReset).await else {
        return Err(invalid_token_error());
    };
    if record.collection.id != collection.id {
        return Err(collection_mismatch_error());
    }
    Ok(record)
}

async fn check_email_change_token(
    app: &App,
    collection: &Collection,
    token: &str,
) -> Result<(TokenRecord, String), Value> {
    let new_email = parse_unverified(token)
        .map(|claims| claim(&claims, "newEmail"))
        .unwrap_or_default();
    if new_email.is_empty() {
        return Err(validation_item(
            "validation_invalid_token_payload",
            "Invalid token payload - newEmail must be set.",
        ));
    }

    let Some(record) = find_record_by_token(app, token, TokenType::EmailChange).await else {
        return Err(invalid_token_error());
    };
    if record.collection.id != collection.id {
        return Err(collection_mismatch_error());
    }
    if find_by_email(app, collection, &new_email).await.is_some() {
        return Err(validation_item(
            "validation_invalid_token_email",
            "The new email address is invalid.",
        ));
    }
    Ok((record, new_email))
}

fn token_secret(collection: &Collection, token_type: TokenType) -> Option<&str> {
    let options = collection.options.as_auth().ok()?;
    let config = match token_type {
        TokenType::Auth => &options.auth_token,
        TokenType::File => &options.file_token,
        TokenType::Verification => &options.verification_token,
        TokenType::PasswordReset => &options.password_reset_token,
        TokenType::EmailChange => &options.email_change_token,
    };
    Some(config.secret.as_str())
}

// ---------------------------------------------------------------------------
// Record lookup / persistence
// ---------------------------------------------------------------------------

/// Loads the full auth record (minus `password`/`tokenKey`) by email.
async fn load_by_email(
    app: &App,
    collection: &Collection,
    email: &str,
) -> Option<Map<String, Value>> {
    let sql = format!(
        "SELECT * FROM {} WHERE email = ?1 LIMIT 1",
        quote_identifier(&collection.name)
    );
    let values = [SqlValue::Text(email.to_owned())];
    let collection_for_query = Arc::new(collection.clone());
    app.db()
        .with_conn_retry(move |conn| {
            crate::records::query_one_map(conn, &sql, &values, &collection_for_query)
        })
        .await
        .ok()
        .flatten()
}

/// Loads the full auth record (minus `password`/`tokenKey`) by id.
async fn load_by_id(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Option<Map<String, Value>> {
    let collection_for_query = Arc::new(collection.clone());
    let id = record_id.to_owned();
    app.db()
        .with_conn_retry(move |conn| {
            crate::records::query_one_by_id(conn, &collection_for_query, &id)
        })
        .await
        .ok()
        .flatten()
}

async fn find_by_email(app: &App, collection: &Collection, email: &str) -> Option<(String, bool)> {
    let sql = format!(
        "SELECT id, verified FROM {} WHERE email = ?1 LIMIT 1",
        quote_identifier(&collection.name)
    );
    let email = email.to_owned();
    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, rusqlite::params![email], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
            })
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
        })
        .await
        .ok()?
}

/// `SetVerified(true)` (+ optional `SetRandomPassword` and token-key rotation).
async fn set_verified(
    app: &App,
    collection: &Collection,
    record: &TokenRecord,
    reset_password: bool,
) -> Result<(), String> {
    let mut assignments: Vec<(&str, SqlValue)> = vec![("verified", SqlValue::Integer(1))];

    if reset_password {
        let password = ferrobase_auth::random::random_string(30);
        let hash = hash_password_with_cost(&password, password_cost(collection))
            .map_err(|error| error.to_string())?;
        let token_key = ferrobase_auth::random::random_string(50);
        assignments.push(("password", SqlValue::Text(hash)));
        assignments.push(("tokenKey", SqlValue::Text(token_key)));
    }
    if collection.field("updated").is_some() {
        assignments.push(("updated", SqlValue::Text(now_timestamp())));
    }

    update_auth_record(app, collection, &record.id, assignments).await
}

/// `SetPassword` + Save: rotates `tokenKey`, and marks the record verified when
/// the token was issued for the record's current email.
async fn set_password(
    app: &App,
    collection: &Collection,
    record: &TokenRecord,
    password: &str,
) -> Result<(), String> {
    let hash = hash_password_with_cost(password, password_cost(collection))
        .map_err(|error| error.to_string())?;
    let token_key = ferrobase_auth::random::random_string(50);
    let verified = record.verified || record.claim_email == record.email;
    let mut assignments: Vec<(&str, SqlValue)> = vec![
        ("password", SqlValue::Text(hash)),
        ("tokenKey", SqlValue::Text(token_key)),
        ("verified", SqlValue::Integer(i64::from(verified))),
    ];
    if collection.field("updated").is_some() {
        assignments.push(("updated", SqlValue::Text(now_timestamp())));
    }
    update_auth_record(app, collection, &record.id, assignments).await
}

/// `SetEmail` + `SetVerified(true)` + Save (rotates `tokenKey` on email change).
async fn set_email(
    app: &App,
    collection: &Collection,
    record: &TokenRecord,
    new_email: &str,
) -> Result<(), String> {
    let token_key = ferrobase_auth::random::random_string(50);
    let mut assignments: Vec<(&str, SqlValue)> = vec![
        ("email", SqlValue::Text(new_email.to_owned())),
        ("verified", SqlValue::Integer(1)),
        ("tokenKey", SqlValue::Text(token_key)),
    ];
    if collection.field("updated").is_some() {
        assignments.push(("updated", SqlValue::Text(now_timestamp())));
    }
    update_auth_record(app, collection, &record.id, assignments).await
}

/// Applies a partial auth-record UPDATE, including `updated` only when the
/// collection declares the autodate field.
///
/// Go resolves `updated` through the collection fields; auth collections
/// without `created`/`updated` autodate columns are legal and must keep working
/// (hard-coding `updated` used to break verification/reset/email change).
async fn update_auth_record(
    app: &App,
    collection: &Collection,
    record_id: &str,
    assignments: Vec<(&str, SqlValue)>,
) -> Result<(), String> {
    let table = quote_identifier(&collection.name);
    // Go's OTP hook deletes every pending OTP of the record as soon as
    // `tokenKey` changes (password reset / verification / email change).
    let rotates_token_key = assignments.iter().any(|(column, _)| *column == "tokenKey");
    let sets = assignments
        .iter()
        .map(|(column, _)| format!("`{column}` = ?"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("UPDATE {table} SET {sets} WHERE `id` = ?");
    let mut values: Vec<SqlValue> = assignments.into_iter().map(|(_, value)| value).collect();
    values.push(SqlValue::Text(record_id.to_owned()));
    let otp_collection_id = collection.id.clone();
    let otp_record_id = record_id.to_owned();
    let result = app
        .db()
        .with_write_transaction(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            if rotates_token_key {
                crate::records::delete_otps_for_record_conn(
                    conn,
                    &otp_collection_id,
                    &otp_record_id,
                )?;
            }
            Ok(())
        })
        .await
        .map(|_| ());
    if result.is_ok() {
        crate::records::unset_clients_auth_for_record(app, collection, record_id);
    }
    result.map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------

fn method_guard(request: &Request) -> Option<Response> {
    if request.method() == Method::OPTIONS {
        return Some(StatusCode::NO_CONTENT.into_response());
    }
    if request.method() != Method::POST {
        // PocketBase only registers POST: GET/HEAD fall through to the static
        // file catch-all (`File not found.`) while the other methods resolve
        // through the API router's catch-all.
        return Some(if matches!(*request.method(), Method::GET | Method::HEAD) {
            ApiError::file_not_found().into_response()
        } else {
            ApiError::not_found().into_response()
        });
    }
    None
}

async fn read_object(request: Request) -> Result<Map<String, Value>, ApiError> {
    // `BindBody` accepts JSON, `multipart/form-data` and
    // `application/x-www-form-urlencoded`; auth forms are plain text fields.
    let urlencoded = crate::request_body::is_urlencoded(&request);
    let bytes = to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|_| ApiError::bad_request(LOAD_ERROR))?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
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

/// Reads a string field; `None` signals PocketBase's JSON bind failure
/// (`An error occurred while loading the submitted data.`).
fn string_field(body: &Map<String, Value>, key: &str) -> Option<String> {
    match body.get(key) {
        None | Some(Value::Null) => Some(String::new()),
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => None,
    }
}

/// `RequireSameCollectionContextAuth` for `request-email-change`.
fn require_collection_auth(
    app: &App,
    request: &Request,
    collection_name: &str,
) -> Result<AuthContext, ApiError> {
    let Some(auth) = request.extensions().get::<AuthContext>().cloned() else {
        return Err(ApiError::unauthorized(UNAUTHORIZED_RECORD));
    };
    match app.collection(collection_name) {
        Some(collection) if collection.id == auth.record.collection_id => Ok(auth),
        _ => Err(ApiError::forbidden(format!(
            "The request requires auth record from {} collection.",
            auth.record.collection_name
        ))),
    }
}

fn validate_email(data: &mut Map<String, Value>, email: &str) {
    if email.is_empty() {
        data.insert("email".to_owned(), required_error());
    } else if email.len() > 255 {
        data.insert("email".to_owned(), length_error(1, 255));
    } else if !is_valid_email(email) {
        data.insert("email".to_owned(), is_email_error());
    }
}

fn password_min(collection: &Collection) -> i64 {
    collection
        .field("password")
        .and_then(|field| field.as_password().ok())
        .map(|options| options.min)
        .filter(|min| *min > 0)
        .unwrap_or(1)
}

/// Runs the plain-text checks of the collection `password` field validator
/// (min/max rune length and optional pattern). PocketBase surfaces these from
/// `Save`, i.e. after form validation and with the "Failed to set new password."
/// message.
fn password_field_error(collection: &Collection, password: &str) -> Option<Value> {
    let field = collection.field("password")?;
    if field.field_type != FieldType::Password {
        return None;
    }
    let options = field.as_password().ok()?;
    // Go's password field keeps the bcrypt error for >72-byte plain values and
    // `ValidateValue` surfaces it before the rune length check (the API renders
    // a plain error as `validation_invalid_value` / "Invalid value.").
    if password.len() > ferrobase_auth::password::MAX_PASSWORD_BYTES {
        return Some(validation_item(
            "validation_invalid_value",
            "Invalid value.",
        ));
    }
    let length = i64::try_from(password.chars().count()).unwrap_or(i64::MAX);
    if options.min > 0 && length < options.min {
        return Some(validation_item(
            "validation_min_text_constraint",
            &format!("Must be at least {} character(s).", options.min),
        ));
    }
    let max = if options.max > 0 {
        options.max
    } else {
        ferrobase_schema::DEFAULT_PASSWORD_FIELD_MAX
    };
    if length > max {
        return Some(validation_item(
            "validation_max_text_constraint",
            &format!("Must be less than {max} character(s)."),
        ));
    }
    if !options.pattern.is_empty()
        && let Ok(pattern) = regex::Regex::new(&options.pattern)
        && !pattern.is_match(password)
    {
        return Some(validation_item(
            "validation_invalid_format",
            "Invalid value format.",
        ));
    }
    None
}

/// Bcrypt cost configured on the collection `password` field (0 = Go default).
fn password_cost(collection: &Collection) -> u32 {
    collection
        .field("password")
        .and_then(|field| field.as_password().ok())
        .map(|options| options.cost)
        .filter(|cost| *cost > 0)
        .and_then(|cost| u32::try_from(cost).ok())
        .unwrap_or(ferrobase_auth::password::DEFAULT_COST)
}

fn validation_item(code: &str, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

fn required_error() -> Value {
    validation_item("validation_required", "Cannot be blank.")
}

/// ozzo's `validation.Length` error, including its resolved `params` (the wire
/// format exposes `{"min":..,"max":..}` alongside code/message).
fn length_error(min: i64, max: i64) -> Value {
    json!({
        "code": "validation_length_out_of_range",
        "message": format!("The length must be between {min} and {max}."),
        "params": { "min": min, "max": max },
    })
}

fn is_email_error() -> Value {
    validation_item("validation_is_email", "Must be a valid email address.")
}

fn invalid_token_error() -> Value {
    validation_item("validation_invalid_token", "Invalid or expired token.")
}

fn collection_mismatch_error() -> Value {
    validation_item(
        "validation_token_collection_mismatch",
        "The provided token is for different auth collection.",
    )
}

fn validation_error(data: Map<String, Value>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, VALIDATE_ERROR, Value::Object(data))
}

/// Loose port of ozzo-validation's `is.EmailFormat` (govalidator `IsEmail`),
/// identical to the one used by `request-otp`.
///
/// Public so the CLI's `superuser otp` validates emails exactly like the HTTP
/// handlers do.
pub fn is_valid_email(value: &str) -> bool {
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
    use ferrobase_auth::jwt::Claims;
    use ferrobase_auth::password::hash_password;
    use ferrobase_core::ChainEvent;
    use ferrobase_jobs::mailer::{Mailer, MemoryMailer};
    use ferrobase_schema::EmailTemplate;
    use http_body_util::BodyExt;
    use serde_json::json;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tower::ServiceExt;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    struct TestServer {
        app: Arc<App>,
        router: axum::Router,
    }

    async fn test_server() -> TestServer {
        let (server, _mailer) = test_server_with_mailer().await;
        server
    }

    async fn test_server_with_mailer() -> (TestServer, Arc<MemoryMailer>) {
        test_server_with_mailer_hooks(|_| {}).await
    }

    async fn test_server_with_mailer_hooks<F>(setup: F) -> (TestServer, Arc<MemoryMailer>)
    where
        F: FnOnce(&mut App),
    {
        let id = next_id();
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-email-test-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        setup(&mut app);
        let app = Arc::new(app);
        let mailer = Arc::new(MemoryMailer::new());
        app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);
        let router = crate::router::router(Arc::clone(&app));
        (TestServer { app, router }, mailer)
    }

    /// One request sent by the email test helpers.
    ///
    /// Bundled so [`send`] stays a single input without an allow; the field
    /// order mirrors the former argument order.
    struct SendRequest<'a> {
        router: &'a axum::Router,
        method: Method,
        uri: &'a str,
        body: &'a str,
        token: Option<&'a str>,
    }

    async fn send(request: SendRequest<'_>) -> (StatusCode, Value, usize) {
        let SendRequest {
            router,
            method,
            uri,
            body,
            token,
        } = request;
        let mut builder = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header("authorization", token);
        }
        let request = builder.body(Body::from(body.to_owned())).unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value, bytes.len())
    }

    async fn post(router: &axum::Router, uri: &str, body: &str) -> (StatusCode, Value, usize) {
        send(SendRequest {
            router,
            method: Method::POST,
            uri,
            body,
            token: None,
        })
        .await
    }

    async fn post_auth(
        router: &axum::Router,
        uri: &str,
        body: &str,
        token: &str,
    ) -> (StatusCode, Value, usize) {
        send(SendRequest {
            router,
            method: Method::POST,
            uri,
            body,
            token: Some(token),
        })
        .await
    }

    /// Seeds an auth record through SQL (bypassing the record create rules).
    async fn seed_auth_record(
        app: &App,
        collection_name: &str,
        email: &str,
        verified: bool,
        password: &str,
    ) -> String {
        let id = format!("u{:014}", next_id());
        let hash = hash_password(password).expect("hash");
        let token_key = ferrobase_auth::random::random_string(50);
        let now = now_timestamp();
        let sql = format!(
            "INSERT INTO {} (`id`, `password`, `tokenKey`, `email`, `emailVisibility`, `verified`, `created`, `updated`)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?6)",
            quote_identifier(collection_name)
        );
        let values = [
            SqlValue::Text(id.clone()),
            SqlValue::Text(hash),
            SqlValue::Text(token_key),
            SqlValue::Text(email.to_owned()),
            SqlValue::Integer(i64::from(verified)),
            SqlValue::Text(now),
        ];
        app.db()
            .with_write(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
            .await
            .expect("seed auth record");
        id
    }

    async fn db_i64(app: &App, sql: &str, id: &str) -> i64 {
        let sql = sql.to_owned();
        let id = id.to_owned();
        app.db()
            .with_conn(move |conn| conn.query_row(&sql, [id], |row| row.get::<_, i64>(0)))
            .await
            .expect("query i64")
    }

    async fn db_text(app: &App, sql: &str, id: &str) -> String {
        let sql = sql.to_owned();
        let id = id.to_owned();
        app.db()
            .with_conn(move |conn| conn.query_row(&sql, [id], |row| row.get::<_, String>(0)))
            .await
            .expect("query text")
    }

    async fn verified(app: &App, collection_name: &str, id: &str) -> bool {
        db_i64(
            app,
            &format!(
                "SELECT `verified` FROM {} WHERE id = ?1",
                quote_identifier(collection_name)
            ),
            id,
        )
        .await
            != 0
    }

    async fn stored_email(app: &App, collection_name: &str, id: &str) -> String {
        db_text(
            app,
            &format!(
                "SELECT `email` FROM {} WHERE id = ?1",
                quote_identifier(collection_name)
            ),
            id,
        )
        .await
    }

    async fn token_key(app: &App, collection_name: &str, id: &str) -> String {
        let collection = app.collection(collection_name).expect("collection");
        crate::auth::load_token_key(app, &collection, id)
            .await
            .expect("token key")
    }

    /// Seeds a pending `_otps` row so token-key rotation tests can assert it is
    /// deleted (finding F4).
    async fn seed_otp(app: &App, collection_name: &str, record_id: &str) {
        let collection = app.collection(collection_name).expect("collection");
        let collection_id = collection.id.clone();
        let record_id = record_id.to_owned();
        let otp_id = ferrobase_auth::random::random_string(15);
        let now = now_timestamp();
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `_otps`
                        (id, collectionRef, recordRef, password, sentTo, created, updated)
                     VALUES (?1, ?2, ?3, '', '', ?4, ?4)",
                    rusqlite::params![otp_id, collection_id, record_id, now],
                )?;
                Ok(())
            })
            .await
            .expect("seed otp");
    }

    async fn otp_count_for_record(app: &App, collection_name: &str, record_id: &str) -> i64 {
        let collection = app.collection(collection_name).expect("collection");
        let collection_id = collection.id.clone();
        let record_id = record_id.to_owned();
        app.db()
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM `_otps` WHERE collectionRef = ?1 AND recordRef = ?2",
                    rusqlite::params![collection_id, record_id],
                    |row| row.get(0),
                )
            })
            .await
            .expect("otp count")
    }

    fn secret_for(collection: &Collection, kind: TokenType) -> String {
        let options = collection.options.as_auth().expect("auth options");
        let config = match kind {
            TokenType::Verification => &options.verification_token,
            TokenType::PasswordReset => &options.password_reset_token,
            TokenType::EmailChange => &options.email_change_token,
            TokenType::Auth => &options.auth_token,
            TokenType::File => &options.file_token,
        };
        config.secret.clone()
    }

    async fn sign_claims(
        app: &App,
        collection_name: &str,
        record_id: &str,
        claims: Claims,
        kind: TokenType,
    ) -> String {
        let collection = app.collection(collection_name).expect("collection");
        let token_key = crate::auth::load_token_key(app, &collection, record_id)
            .await
            .expect("token key");
        jwt::sign_record_token(
            claims,
            &token_key,
            &secret_for(&collection, kind),
            Duration::from_secs(3_600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign token")
    }

    async fn sign_expired(
        app: &App,
        collection_name: &str,
        record_id: &str,
        mut claims: Claims,
        kind: TokenType,
    ) -> String {
        let collection = app.collection(collection_name).expect("collection");
        let token_key = crate::auth::load_token_key(app, &collection, record_id)
            .await
            .expect("token key");
        claims.exp = ferrobase_auth::now_unix() - 60;
        jwt::sign(
            &claims,
            &format!("{token_key}{}", secret_for(&collection, kind)),
        )
        .expect("sign expired token")
    }

    async fn auth_header(app: &App, collection_name: &str, record_id: &str) -> String {
        let collection = app.collection(collection_name).expect("collection");
        let token_key = crate::auth::load_token_key(app, &collection, record_id)
            .await
            .expect("token key");
        jwt::sign_record_token(
            jwt::auth_claims(record_id.to_owned(), collection.id.clone()),
            &token_key,
            &secret_for(&collection, TokenType::Auth),
            Duration::from_secs(3_600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign auth token")
    }

    fn users(app: &App) -> Arc<Collection> {
        app.collection("users").expect("users")
    }

    fn users_id(app: &App) -> String {
        users(app).id.clone()
    }

    async fn set_password_auth(app: &App, enabled: bool) {
        let mut collection = (*users(app)).clone();
        let old = collection.clone();
        collection
            .options
            .as_auth_mut()
            .expect("auth options")
            .password_auth
            .enabled = enabled;
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("save collection");
    }

    fn assert_validation(status: StatusCode, body: &Value, message: &str) {
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["status"], 400);
        assert_eq!(body["message"], message);
    }

    fn assert_item(body: &Value, field: &str, code: &str) {
        assert_eq!(body["data"][field]["code"], code, "body: {body}");
    }

    /// Extracts the token embedded after `prefix` in a rendered email body.
    fn token_from(html: &str, prefix: &str) -> String {
        let start = html
            .find(prefix)
            .unwrap_or_else(|| panic!("{prefix} missing from {html}"))
            + prefix.len();
        let rest = &html[start..];
        let end = rest.find(['"', '<', ' ']).unwrap_or(rest.len());
        rest[..end].to_owned()
    }

    // ------------------------------------------------------------------
    // request-verification
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn request_verification_contract() {
        let TestServer { app, router } = test_server().await;

        let (status, body, _) = post(
            &router,
            "/api/collections/_otps/request-verification",
            r#"{"email":"a@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body["message"],
            "Missing or invalid auth collection context."
        );

        let (status, body, _) = post(
            &router,
            "/api/collections/_superusers/request-verification",
            r#"{"email":"a@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "All superusers are verified by default.");

        let (status, body, _) =
            post(&router, "/api/collections/users/request-verification", "").await;
        assert_validation(
            status,
            &body,
            "An error occurred while validating the submitted data.",
        );
        assert_item(&body, "email", "validation_required");
        assert_eq!(body["data"]["email"]["message"], "Cannot be blank.");

        let (status, body, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"not-an-email"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "email", "validation_is_email");

        let long_email = format!("{}@example.com", "a".repeat(250));
        let (status, body, _) = post(
            &router,
            "/api/collections/users/request-verification",
            &json!({ "email": long_email }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "email", "validation_length_out_of_range");
        assert_eq!(
            body["data"]["email"]["message"],
            "The length must be between 1 and 255."
        );
        assert_eq!(
            body["data"]["email"]["params"],
            json!({"min": 1, "max": 255})
        );

        // Non-string JSON values fail the bind step, like Go's BindBody.
        let (status, body, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":123}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], LOAD_ERROR);
        assert_eq!(body["data"], json!({}));

        // Unknown emails are a silent 204 (enumeration protection).
        let (status, body, len) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"missing@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);

        let user_id =
            seed_auth_record(&app, "users", "test@example.com", false, "1234567890").await;
        let (status, _, len) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"test@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(len, 0);

        // Already verified records are also 204.
        app.db()
            .with_write(move |conn| {
                conn.execute("UPDATE users SET verified = 1 WHERE id = ?1", [user_id])
            })
            .await
            .unwrap();
        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"test@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, body, _) = send(SendRequest {
            router: &router,
            method: Method::GET,
            uri: "/api/collections/users/request-verification",
            body: "",
            token: None,
        })
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "File not found.");

        // Non-GET methods hit the API router catch-all instead.
        let (status, body, _) = send(SendRequest {
            router: &router,
            method: Method::DELETE,
            uri: "/api/collections/users/request-verification",
            body: "",
            token: None,
        })
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "The requested resource wasn't found.");
    }

    // ------------------------------------------------------------------
    // outgoing auth emails
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn request_verification_sends_the_template_and_token() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let user_id =
            seed_auth_record(&app, "users", "verify@example.com", false, "1234567890").await;

        let (status, body, len) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"verify@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);

        assert_eq!(mailer.count(), 1);
        let message = mailer.last().expect("verification email");
        assert_eq!(message.to.len(), 1);
        assert_eq!(message.to[0].address, "verify@example.com");
        assert_eq!(message.from.name, "Support");
        assert_eq!(message.from.address, "support@example.com");
        assert_eq!(message.subject, "Verify your Acme email");
        assert!(message.html.starts_with("\n<!DOCTYPE html"));
        assert!(
            message
                .html
                .contains("http://localhost:8090/_/#/auth/confirm-verification/")
        );
        assert!(!message.html.contains("{TOKEN}"), "{}", message.html);

        // The embedded token is a valid verification token for the record.
        let token = token_from(&message.html, "/auth/confirm-verification/");
        let (status, _, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": token }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(verified(&app, "users", &user_id).await);
    }

    #[tokio::test]
    async fn record_auth_mail_fires_on_mailer_send_and_still_sends() {
        type Seen = Arc<Mutex<Vec<(Vec<String>, String)>>>;
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let seen_hook = Arc::clone(&seen);

        let (TestServer { app, router }, mailer) = test_server_with_mailer_hooks(move |app| {
            app.hooks_mut().on_mailer_send.bind(move |event| {
                let seen = Arc::clone(&seen_hook);
                let recipients = event
                    .message
                    .to
                    .iter()
                    .map(|address| address.address.clone())
                    .collect::<Vec<_>>();
                let subject = event.message.subject.clone();
                Box::pin(async move {
                    seen.lock().unwrap().push((recipients, subject));
                    // The transport send is the chain's terminal default.
                    event.next().await
                })
            });
        })
        .await;

        seed_auth_record(&app, "users", "hooked@example.com", false, "1234567890").await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"hooked@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);

        // The auth flow still delivers through the transport, and the hook saw
        // the same rendered message exactly once.
        assert_eq!(mailer.count(), 1);
        let sent = mailer.last().expect("verification email");
        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, vec!["hooked@example.com".to_owned()]);
        assert_eq!(events[0].1, "Verify your Acme email");
        assert_eq!(events[0].1, sent.subject);
    }

    #[tokio::test]
    async fn request_password_reset_sends_the_template_and_token() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let user_id =
            seed_auth_record(&app, "users", "reset@example.com", false, "1234567890").await;

        let (status, body, len) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"reset@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);

        assert_eq!(mailer.count(), 1);
        let message = mailer.last().expect("password reset email");
        assert_eq!(message.to[0].address, "reset@example.com");
        assert_eq!(message.subject, "Reset your Acme password");
        assert!(
            message
                .html
                .contains("http://localhost:8090/_/#/auth/confirm-password-reset/")
        );
        assert!(!message.html.contains("{TOKEN}"), "{}", message.html);

        let token = token_from(&message.html, "/auth/confirm-password-reset/");
        let (status, _, _) = post(
            &router,
            "/api/collections/users/confirm-password-reset",
            &json!({
                "token": token,
                "password": "newpass1234",
                "passwordConfirm": "newpass1234",
            })
            .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let hash = db_text(&app, "SELECT password FROM users WHERE id = ?1", &user_id).await;
        assert!(verify_password("newpass1234", &hash));
    }

    // ------------------------------------------------------------------
    // resend limiter
    // ------------------------------------------------------------------

    #[test]
    fn resend_keys_match_pocketbase() {
        // Go concatenates the collection id and record id without a separator.
        assert_eq!(
            verification_resend_key("col123", "rec456"),
            "@limitVerificationEmail_col123rec456"
        );
        assert_eq!(
            password_reset_resend_key("col123", "rec456"),
            "@limitPasswordResetEmail_col123rec456"
        );
    }

    #[tokio::test]
    async fn request_verification_is_limited_for_two_minutes() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let user_id =
            seed_auth_record(&app, "users", "verify@example.com", false, "1234567890").await;
        let resend_key = verification_resend_key(&users_id(&app), &user_id);

        let (status, body, len) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"verify@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);
        assert_eq!(mailer.count(), 1);

        // The key is armed for the full Go window.
        let ttl = app.store().ttl(&resend_key).expect("resend key");
        assert!(ttl <= AUTH_RESEND_TTL);
        assert!(ttl > AUTH_RESEND_TTL - Duration::from_secs(5));

        // A second request inside the window is a silent 204: no mail and no
        // tokenKey rotation, so the first emailed token remains valid.
        let token_key_before = token_key(&app, "users", &user_id).await;
        let (status, body, len) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"verify@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);
        assert_eq!(mailer.count(), 1);
        assert_eq!(token_key(&app, "users", &user_id).await, token_key_before);
        assert!(app.store().has(&resend_key));
    }

    #[tokio::test]
    async fn request_verification_limiter_expires() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let user_id =
            seed_auth_record(&app, "users", "verify@example.com", false, "1234567890").await;
        let resend_key = verification_resend_key(&users_id(&app), &user_id);

        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"verify@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(mailer.count(), 1);

        // Shorten the window instead of waiting two minutes; the handler only
        // consults the store deadline.
        app.store().set(&resend_key, Duration::from_millis(20));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!app.store().has(&resend_key));

        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"verify@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(mailer.count(), 2);
        assert!(app.store().has(&resend_key));
    }

    #[tokio::test]
    async fn resend_limiter_is_per_record() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let first = seed_auth_record(&app, "users", "first@example.com", false, "1234567890").await;
        let second =
            seed_auth_record(&app, "users", "second@example.com", false, "1234567890").await;

        for email in ["first@example.com", "second@example.com"] {
            let (status, _, _) = post(
                &router,
                "/api/collections/users/request-verification",
                &json!({ "email": email }).to_string(),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        assert_eq!(mailer.count(), 2);
        assert!(
            app.store()
                .has(&verification_resend_key(&users_id(&app), &first))
        );
        assert!(
            app.store()
                .has(&verification_resend_key(&users_id(&app), &second))
        );

        // Limiting one record leaves the other record's window untouched.
        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"first@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(mailer.count(), 2);
    }

    #[tokio::test]
    async fn request_password_reset_is_limited_for_two_minutes() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let user_id =
            seed_auth_record(&app, "users", "reset@example.com", false, "1234567890").await;
        let resend_key = password_reset_resend_key(&users_id(&app), &user_id);

        let (status, body, len) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"reset@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);
        assert_eq!(mailer.count(), 1);
        let ttl = app.store().ttl(&resend_key).expect("resend key");
        assert!(ttl <= AUTH_RESEND_TTL);
        assert!(ttl > AUTH_RESEND_TTL - Duration::from_secs(5));

        let (status, body, len) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"reset@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);
        assert_eq!(mailer.count(), 1);
        assert!(app.store().has(&resend_key));
    }

    #[tokio::test]
    async fn failed_password_reset_send_does_not_arm_the_limiter() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let user_id =
            seed_auth_record(&app, "users", "reset@example.com", false, "1234567890").await;
        let resend_key = password_reset_resend_key(&users_id(&app), &user_id);

        // Go's reset handler returns from the background goroutine before
        // `Store().Set`, so a transport failure starts no cooldown.
        mailer.fail_with("smtp down");
        let (status, body, len) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"reset@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);
        assert!(mailer.is_empty());
        assert!(!app.store().has(&resend_key));

        // Once the transport recovers the next request sends immediately.
        mailer.clear_failure();
        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"reset@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(mailer.count(), 1);
        assert!(app.store().has(&resend_key));
    }

    #[tokio::test]
    async fn failed_verification_send_still_arms_the_limiter_like_go() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let user_id =
            seed_auth_record(&app, "users", "verify@example.com", false, "1234567890").await;
        let resend_key = verification_resend_key(&users_id(&app), &user_id);

        // Go logs the send error but still executes `Store().Set` afterwards.
        mailer.fail_with("smtp down");
        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"verify@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(mailer.is_empty());
        assert!(app.store().has(&resend_key));

        // The cooldown therefore also applies to the retry.
        mailer.clear_failure();
        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"verify@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(mailer.is_empty());
    }

    #[tokio::test]
    async fn request_email_change_sends_to_the_new_address() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let user_id = seed_auth_record(&app, "users", "old@example.com", false, "1234567890").await;
        let auth = auth_header(&app, "users", &user_id).await;

        let (status, body, len) = post_auth(
            &router,
            "/api/collections/users/request-email-change",
            r#"{"newEmail":"new@example.com"}"#,
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);

        assert_eq!(mailer.count(), 1);
        let message = mailer.last().expect("email change email");
        assert_eq!(message.to[0].address, "new@example.com");
        assert_eq!(message.subject, "Confirm your Acme new email address");
        assert!(
            message
                .html
                .contains("http://localhost:8090/_/#/auth/confirm-email-change/")
        );
        assert!(!message.html.contains("{TOKEN}"), "{}", message.html);

        let token = token_from(&message.html, "/auth/confirm-email-change/");
        let (status, _, _) = post(
            &router,
            "/api/collections/users/confirm-email-change",
            &json!({ "token": token, "password": "1234567890" }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            stored_email(&app, "users", &user_id).await,
            "new@example.com"
        );
    }

    #[tokio::test]
    async fn request_email_change_send_failure_uses_the_go_envelope() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;
        let user_id = seed_auth_record(&app, "users", "old@example.com", false, "1234567890").await;
        let auth = auth_header(&app, "users", &user_id).await;
        mailer.fail_with("smtp down");

        let (status, body, _) = post_auth(
            &router,
            "/api/collections/users/request-email-change",
            r#"{"newEmail":"new@example.com"}"#,
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["status"], 400);
        assert_eq!(body["message"], "Failed to request email change.");
        assert_eq!(body["data"], json!({}));
        assert!(mailer.is_empty());
        // The change is only applied by confirm-email-change.
        assert_eq!(
            stored_email(&app, "users", &user_id).await,
            "old@example.com"
        );
    }

    #[tokio::test]
    async fn request_emails_skip_unknown_and_already_verified_records() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;

        // Unknown emails are silent (enumeration protection) and send nothing.
        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"missing@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"missing@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(mailer.is_empty());

        // Already verified records are not emailed either.
        seed_auth_record(&app, "users", "verified@example.com", true, "1234567890").await;
        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"verified@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(mailer.is_empty());

        // None of the skipped paths arms a resend limiter key.
        assert!(app.store().is_empty());
    }

    #[tokio::test]
    async fn rendered_templates_use_system_and_record_placeholders() {
        let (TestServer { app, router }, mailer) = test_server_with_mailer().await;

        let mut collection = (*users(&app)).clone();
        let old = collection.clone();
        collection
            .options
            .as_auth_mut()
            .expect("auth options")
            .verification_template = EmailTemplate {
            subject: "{APP_NAME} verify {RECORD:name}".to_owned(),
            body: "<p>{APP_URL} {RECORD:name} {TOKEN}</p>".to_owned(),
        };
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("save collection");

        let user_id = seed_auth_record(
            &app,
            "users",
            "placeholders@example.com",
            false,
            "1234567890",
        )
        .await;
        let id = user_id.clone();
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "UPDATE users SET name = ?1 WHERE id = ?2",
                    ["<Alice & Bob>", id.as_str()],
                )
            })
            .await
            .expect("set name");

        let (status, _, _) = post(
            &router,
            "/api/collections/users/request-verification",
            r#"{"email":"placeholders@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let message = mailer.last().expect("verification email");
        // Values are HTML-escaped like Go's `resolveEmailTemplate`.
        assert_eq!(message.subject, "Acme verify &lt;Alice &amp; Bob&gt;");
        assert!(message.html.contains("http://localhost:8090"));
        assert!(message.html.contains("&lt;Alice &amp; Bob&gt;"));
        assert!(!message.html.contains("{RECORD:name}"));
        assert!(!message.html.contains("{APP_NAME}"));
    }

    // ------------------------------------------------------------------
    // confirm-verification
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn confirm_verification_contract() {
        let TestServer { app, router } = test_server().await;
        let collection_id = users_id(&app);
        let user_id =
            seed_auth_record(&app, "users", "test@example.com", false, "1234567890").await;

        let (status, body, _) =
            post(&router, "/api/collections/users/confirm-verification", "{}").await;
        assert_validation(
            status,
            &body,
            "An error occurred while validating the submitted data.",
        );
        assert_item(&body, "token", "validation_required");

        // Malformed tokens and tokens without the `email` claim share the
        // missing-claim error (PocketBase parses claims before the signature).
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            r#"{"token":"abc"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token_claims");

        let no_email = jwt::Claims::new(TokenType::Verification, user_id.clone())
            .with_collection_id(collection_id.clone());
        let no_email_token =
            sign_claims(&app, "users", &user_id, no_email, TokenType::Verification).await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": no_email_token }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token_claims");

        // Expired token.
        let expired = sign_expired(
            &app,
            "users",
            &user_id,
            jwt::verification_claims(user_id.clone(), collection_id.clone(), "test@example.com"),
            TokenType::Verification,
        )
        .await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": expired }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token");

        // Token of another type.
        let wrong_type = sign_claims(
            &app,
            "users",
            &user_id,
            jwt::password_reset_claims(user_id.clone(), collection_id.clone(), "test@example.com"),
            TokenType::PasswordReset,
        )
        .await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": wrong_type }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token");

        // Record email doesn't match the token claim.
        let wrong_email = sign_claims(
            &app,
            "users",
            &user_id,
            jwt::verification_claims(user_id.clone(), collection_id.clone(), "other@example.com"),
            TokenType::Verification,
        )
        .await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": wrong_email }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_token_email_mismatch");

        // Happy path -> 204 with no body; the record becomes verified.
        let token = sign_claims(
            &app,
            "users",
            &user_id,
            jwt::verification_claims(user_id.clone(), collection_id.clone(), "test@example.com"),
            TokenType::Verification,
        )
        .await;
        let (status, body, len) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": token }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);
        assert!(verified(&app, "users", &user_id).await);

        // Reusing the token is still 204 because verification doesn't rotate
        // the token key when password auth is enabled.
        let (status, _, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": token }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Already verified record.
        let other_id =
            seed_auth_record(&app, "users", "verified@example.com", true, "1234567890").await;
        let token = sign_claims(
            &app,
            "users",
            &other_id,
            jwt::verification_claims(
                other_id.clone(),
                collection_id.clone(),
                "verified@example.com",
            ),
            TokenType::Verification,
        )
        .await;
        let (status, _, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": token }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(verified(&app, "users", &other_id).await);
    }

    #[tokio::test]
    async fn confirm_verification_without_password_auth_rotates_the_token_key() {
        let TestServer { app, router } = test_server().await;
        set_password_auth(&app, false).await;
        let collection = users(&app);
        let user_id =
            seed_auth_record(&app, "users", "test@example.com", false, "1234567890").await;
        let before = token_key(&app, "users", &user_id).await;
        seed_otp(&app, "users", &user_id).await;
        assert_eq!(otp_count_for_record(&app, "users", &user_id).await, 1);

        let token = sign_claims(
            &app,
            "users",
            &user_id,
            jwt::verification_claims(user_id.clone(), collection.id.clone(), "test@example.com"),
            TokenType::Verification,
        )
        .await;
        let (status, _, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": token }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(verified(&app, "users", &user_id).await);
        let after = token_key(&app, "users", &user_id).await;
        assert_ne!(before, after, "random password must rotate tokenKey");
        assert_eq!(
            otp_count_for_record(&app, "users", &user_id).await,
            0,
            "rotating tokenKey must delete every pending OTP of the record (F4)"
        );

        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-verification",
            &json!({ "token": token }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token");
    }

    // ------------------------------------------------------------------
    // request-password-reset
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn request_password_reset_contract() {
        let TestServer { app, router } = test_server().await;

        let (status, body, _) = post(
            &router,
            "/api/collections/_otps/request-password-reset",
            r#"{"email":"a@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body["message"],
            "Missing or invalid auth collection context."
        );

        let (status, body, _) =
            post(&router, "/api/collections/users/request-password-reset", "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "email", "validation_required");

        let (status, body, _) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"bad"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "email", "validation_is_email");

        let (status, _, len) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"missing@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(len, 0);

        seed_auth_record(&app, "users", "test@example.com", false, "1234567890").await;
        let (status, _, len) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"test@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(len, 0);

        set_password_auth(&app, false).await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/request-password-reset",
            r#"{"email":"test@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "The collection is not configured to allow password authentication."
        );
    }

    // ------------------------------------------------------------------
    // confirm-password-reset
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn confirm_password_reset_contract() {
        let TestServer { app, router } = test_server().await;
        let collection_id = users_id(&app);
        let user_id =
            seed_auth_record(&app, "users", "test@example.com", false, "1234567890").await;

        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-password-reset",
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_required");
        assert_item(&body, "password", "validation_required");
        assert_item(&body, "passwordConfirm", "validation_required");

        let token = sign_claims(
            &app,
            "users",
            &user_id,
            jwt::password_reset_claims(user_id.clone(), collection_id.clone(), "test@example.com"),
            TokenType::PasswordReset,
        )
        .await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-password-reset",
            &json!({"token": token, "password": "123", "passwordConfirm": "123"}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "password", "validation_length_out_of_range");
        assert_eq!(
            body["data"]["password"]["message"],
            "The length must be between 8 and 255."
        );
        assert_eq!(
            body["data"]["password"]["params"],
            json!({"min": 8, "max": 255})
        );

        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-password-reset",
            &json!({"token": token, "password": "1234567890", "passwordConfirm": "1234567891"})
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "passwordConfirm", "validation_values_mismatch");

        // Longer than the bcrypt limit fails during the record save.
        let too_long = "a".repeat(72);
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-password-reset",
            &json!({"token": token, "password": too_long, "passwordConfirm": too_long}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Failed to set new password.");
        assert_item(&body, "password", "validation_max_text_constraint");
        assert_eq!(
            body["data"]["password"]["message"],
            "Must be less than 71 character(s)."
        );

        // Expired token.
        let expired = sign_expired(
            &app,
            "users",
            &user_id,
            jwt::password_reset_claims(user_id.clone(), collection_id.clone(), "test@example.com"),
            TokenType::PasswordReset,
        )
        .await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-password-reset",
            &json!({"token": expired, "password": "1234567890", "passwordConfirm": "1234567890"})
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token");

        // Token from another auth collection.
        let (status, body, _) = post(
            &router,
            "/api/collections/_superusers/confirm-password-reset",
            &json!({"token": token, "password": "1234567890", "passwordConfirm": "1234567890"})
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_token_collection_mismatch");

        // Happy path.
        let before = token_key(&app, "users", &user_id).await;
        let (status, body, len) = post(
            &router,
            "/api/collections/users/confirm-password-reset",
            &json!({"token": token, "password": "newpass1234", "passwordConfirm": "newpass1234"})
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);
        assert!(verified(&app, "users", &user_id).await);
        let after = token_key(&app, "users", &user_id).await;
        assert_ne!(before, after, "password change must rotate tokenKey");

        let hash = db_text(&app, "SELECT `password` FROM users WHERE id = ?1", &user_id).await;
        assert!(verify_password("newpass1234", &hash));

        // Reused token: the rotated token key invalidates it.
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-password-reset",
            &json!({"token": token, "password": "newpass1234", "passwordConfirm": "newpass1234"})
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token");
    }

    #[tokio::test]
    async fn confirm_password_reset_does_not_verify_a_foreign_email_token() {
        let TestServer { app, router } = test_server().await;
        let collection_id = users_id(&app);
        let user_id =
            seed_auth_record(&app, "users", "test@example.com", false, "1234567890").await;

        let token = sign_claims(
            &app,
            "users",
            &user_id,
            jwt::password_reset_claims(user_id.clone(), collection_id, "other@example.com"),
            TokenType::PasswordReset,
        )
        .await;
        let (status, _, _) = post(
            &router,
            "/api/collections/users/confirm-password-reset",
            &json!({"token": token, "password": "newpass1234", "passwordConfirm": "newpass1234"})
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!verified(&app, "users", &user_id).await);
    }

    // ------------------------------------------------------------------
    // request-email-change
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn request_email_change_contract() {
        let TestServer { app, router } = test_server().await;
        let user_id =
            seed_auth_record(&app, "users", "test@example.com", false, "1234567890").await;
        let auth = auth_header(&app, "users", &user_id).await;

        // Guest -> 401 from the same-collection auth guard.
        let (status, body, _) = post(
            &router,
            "/api/collections/users/request-email-change",
            r#"{"newEmail":"new@example.com"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body["message"],
            "The request requires valid record authorization token."
        );

        // Record from another auth collection -> 403.
        let (status, body, _) = post_auth(
            &router,
            "/api/collections/_superusers/request-email-change",
            r#"{"newEmail":"new@example.com"}"#,
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["message"],
            "The request requires auth record from users collection."
        );

        // Superuser token against the users collection -> 403.
        let super_id =
            seed_auth_record(&app, "_superusers", "root@example.com", true, "1234567890").await;
        let super_auth = auth_header(&app, "_superusers", &super_id).await;
        let (status, body, _) = post_auth(
            &router,
            "/api/collections/users/request-email-change",
            r#"{"newEmail":"new@example.com"}"#,
            &super_auth,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["message"],
            "The request requires auth record from _superusers collection."
        );

        // Superuser collection with a superuser token -> 400.
        let (status, body, _) = post_auth(
            &router,
            "/api/collections/_superusers/request-email-change",
            r#"{"newEmail":"new@example.com"}"#,
            &super_auth,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "All superusers can change their emails directly."
        );

        let (status, body, _) = post_auth(
            &router,
            "/api/collections/users/request-email-change",
            "{}",
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "newEmail", "validation_required");

        let (status, body, _) = post_auth(
            &router,
            "/api/collections/users/request-email-change",
            r#"{"newEmail":"bad"}"#,
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "newEmail", "validation_is_email");

        let (status, body, _) = post_auth(
            &router,
            "/api/collections/users/request-email-change",
            r#"{"newEmail":"test@example.com"}"#,
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "newEmail", "validation_not_in_invalid");
        assert_eq!(body["data"]["newEmail"]["message"], "Must not be in list.");

        seed_auth_record(&app, "users", "other@example.com", false, "1234567890").await;
        let (status, body, _) = post_auth(
            &router,
            "/api/collections/users/request-email-change",
            r#"{"newEmail":"other@example.com"}"#,
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "newEmail", "validation_invalid_new_email");
        assert_eq!(
            body["data"]["newEmail"]["message"],
            "Invalid new email address."
        );

        let (status, body, len) = post_auth(
            &router,
            "/api/collections/users/request-email-change",
            r#"{"newEmail":"new@example.com"}"#,
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);
    }

    // ------------------------------------------------------------------
    // confirm-email-change
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn confirm_email_change_contract() {
        let TestServer { app, router } = test_server().await;
        let collection_id = users_id(&app);
        let user_id =
            seed_auth_record(&app, "users", "test@example.com", false, "1234567890").await;
        seed_auth_record(&app, "users", "taken@example.com", false, "1234567890").await;
        let token = sign_claims(
            &app,
            "users",
            &user_id,
            jwt::email_change_claims(
                user_id.clone(),
                collection_id.clone(),
                "test@example.com",
                "new@example.com",
            ),
            TokenType::EmailChange,
        )
        .await;

        let (status, body, _) =
            post(&router, "/api/collections/users/confirm-email-change", "{}").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_required");
        assert_item(&body, "password", "validation_required");

        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-email-change",
            &json!({"token": token, "password": "wrong-password"}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "password", "validation_invalid_password");
        assert_eq!(
            body["data"]["password"]["message"],
            "Missing or invalid auth record password."
        );

        let long_password = "a".repeat(101);
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-email-change",
            &json!({"token": token, "password": long_password}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "password", "validation_length_out_of_range");
        assert_eq!(
            body["data"]["password"]["message"],
            "The length must be between 1 and 100."
        );
        assert_eq!(
            body["data"]["password"]["params"],
            json!({"min": 1, "max": 100})
        );

        // A verification token has no `newEmail` claim.
        let verification = sign_claims(
            &app,
            "users",
            &user_id,
            jwt::verification_claims(user_id.clone(), collection_id.clone(), "test@example.com"),
            TokenType::Verification,
        )
        .await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-email-change",
            &json!({"token": verification, "password": "1234567890"}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token_payload");
        assert_item(&body, "password", "validation_invalid_password");

        // Duplicate target email.
        let duplicate = sign_claims(
            &app,
            "users",
            &user_id,
            jwt::email_change_claims(
                user_id.clone(),
                collection_id.clone(),
                "test@example.com",
                "taken@example.com",
            ),
            TokenType::EmailChange,
        )
        .await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-email-change",
            &json!({"token": duplicate, "password": "1234567890"}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token_email");

        // Token from another auth collection is rejected by the handler guard.
        let (status, body, _) = post(
            &router,
            "/api/collections/_superusers/confirm-email-change",
            &json!({"token": token, "password": "1234567890"}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "All superusers can change their emails directly."
        );

        // Expired token.
        let expired = sign_expired(
            &app,
            "users",
            &user_id,
            jwt::email_change_claims(
                user_id.clone(),
                collection_id.clone(),
                "test@example.com",
                "new@example.com",
            ),
            TokenType::EmailChange,
        )
        .await;
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-email-change",
            &json!({"token": expired, "password": "1234567890"}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token");

        // Happy path.
        let before = token_key(&app, "users", &user_id).await;
        let (status, body, len) = post(
            &router,
            "/api/collections/users/confirm-email-change",
            &json!({"token": token, "password": "1234567890"}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(len, 0);
        assert_eq!(
            stored_email(&app, "users", &user_id).await,
            "new@example.com"
        );
        assert!(verified(&app, "users", &user_id).await);
        let after = token_key(&app, "users", &user_id).await;
        assert_ne!(before, after, "email change must rotate tokenKey");

        // Reused token: invalidated by the token-key rotation.
        let (status, body, _) = post(
            &router,
            "/api/collections/users/confirm-email-change",
            &json!({"token": token, "password": "1234567890"}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_item(&body, "token", "validation_invalid_token");
    }

    #[test]
    fn email_change_claims_are_signed_with_the_email_change_secret() {
        let collection = Collection::new(CollectionType::Auth, "users");
        let options = collection.options.as_auth().expect("auth options");
        assert_eq!(
            secret_for(&collection, TokenType::EmailChange),
            options.email_change_token.secret
        );
        assert_eq!(
            secret_for(&collection, TokenType::PasswordReset),
            options.password_reset_token.secret
        );
        assert_eq!(
            secret_for(&collection, TokenType::Verification),
            options.verification_token.secret
        );
    }
}
