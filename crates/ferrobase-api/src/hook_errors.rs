//! PocketBase's hook-abort error envelopes.
//!
//! PocketBase has no single "hook error" shape: the handler that triggered the
//! hook decides how the error is rendered. Three distinct envelopes exist, and
//! every call site in this crate must pick the one that belongs to its stage.
//! Keeping them here makes that mapping inspectable instead of copy-pasted.
//!
//! | Stage | Status | Message |
//! |---|---|---|
//! | request hooks (record/collection/auth/batch/settings/otp/email) | `400` | [`GENERIC_HOOK_MESSAGE`] |
//! | record model stage (`OnRecord*`, `OnModel*`) | `400` | [`record_hook_error`] |
//! | collection model stage (`OnModel*` for a collection) | `400` | [`collection_hook_error`] |
//! | single-record query (`OnRecord{View,Update,Delete}Query`) | `404` | PocketBase's `recordFetchError` |
//! | enrich (`OnRecordEnrich`) | `500` | `Failed to enrich record(s).` |
//!
//! # Typed errors win over the stage table
//!
//! A handler may return [`ferrobase_core::Error::Api`] (Go's
//! `e.ForbiddenError()` / `router.NewApiError(status, message, data)`) to pick
//! the exact envelope. Every trigger point routes its handler error through
//! [`hook_error`], which renders that variant verbatim — status, message and
//! `data` — before falling back to the stage's default. A hook that returns a
//! plain [`ferrobase_core::Error::Hook`] keeps the stage envelope, so the typed
//! path is purely additive.
//!
//! # Two extra channels on the API error
//!
//! The record/model error events expose both the pipeline message and the
//! original driver text (PocketBase assigns the raw `error` to `event.Error`).
//! The [`crate::error::ApiError`] carries the pieces on `raw_data` (the value
//! the request log records as `details`), encoded so the two can never be
//! confused:
//!
//! - a **hook abort** stores its raw handler text under the `hook_error` key of
//!   a JSON object ([`hook_abort_text`]);
//! - a **pipeline failure** stores the driver error text as the plain string
//!   ([`with_driver_error`] / [`driver_error_text`]), matching Go's
//!   `BadRequestError(message, err)` whose `RawData()` is the error text.
//!
//! # Why the split exists in Go
//!
//! `tools/router/error.go`'s `ToApiError` turns any error a handler returns
//! that is not already an `*ApiError` into `NewBadRequestError("", err)`: a
//! `400` whose message falls back to the status default, with an empty `data`
//! object. The record CRUD and collection handlers wrap the *model-stage*
//! error explicitly instead of letting it reach the router bare:
//!
//! - record create — `apis/record_crud.go:380`
//!   `firstApiError(err, BadRequestError("Failed to create record", err))`
//! - record update — `apis/record_crud.go:521`
//!   `BadRequestError("Failed to update record.", err)`
//! - record delete — `apis/record_crud.go:626`
//!   `BadRequestError("Failed to delete record. Make sure that the record is
//!   not part of a required relation reference.", err)`
//! - collection create — `apis/collection.go:109`
//!   `BadRequestError("Failed to create collection. Raw error: \n"+err, nil)`
//! - collection update — `apis/collection.go:141`
//!   `BadRequestError("Failed to update collection. Raw error: \n"+err, nil)`
//! - collection delete — `apis/collection.go:162` `BadRequestError(
//!   "Failed to delete collection"[, " probably due to existing reference in
//!   <names>"], err)`
//!
//! Every message additionally goes through Go's `inflector.Sentenize` (trim,
//! uppercase the first character, append a period unless the text already ends
//! with `.`, `?` or `!`), which [`crate::error::ApiError`] applies in its
//! constructor. [`record_hook_error`] and [`generic_hook_error`] therefore pass
//! already-sentenized text.

use std::fmt::Display;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use ferrobase_core::RecordAction;
use ferrobase_core::events::ResponseSlot;
use serde_json::{Map, Value};

use crate::error::ApiError;

/// PocketBase's default envelope message.
///
/// `router.NewApiError` uses the same text for both the generic `400`
/// (`defaultErrorMessage(400)`) and the internal `500` (`defaultErrorMessage(500)`),
/// so this is also the message of an unexpected internal failure.
pub(crate) const GENERIC_HOOK_MESSAGE: &str = "Something went wrong while processing your request.";

/// PocketBase's record-create abort message (`apis/record_crud.go:380`).
const RECORD_CREATE_HOOK_MESSAGE: &str = "Failed to create record.";

/// PocketBase's record-update abort message (`apis/record_crud.go:521`).
const RECORD_UPDATE_HOOK_MESSAGE: &str = "Failed to update record.";

/// PocketBase's record-delete abort message (`apis/record_crud.go:626`).
const RECORD_DELETE_HOOK_MESSAGE: &str = "Failed to delete record. Make sure that the record is not part of a required relation reference.";

/// The `400` every request-phase hook abort renders as.
///
/// Go returns the handler error untouched, so the router's `ToApiError`
/// produces the default `400` message with no raw data.
pub(crate) fn generic_hook_error() -> ApiError {
    ApiError::bad_request(GENERIC_HOOK_MESSAGE)
}

/// The message PocketBase's record CRUD handlers wrap a model-stage abort with.
pub(crate) fn record_hook_message(action: RecordAction) -> &'static str {
    match action {
        RecordAction::Create => RECORD_CREATE_HOOK_MESSAGE,
        RecordAction::Update => RECORD_UPDATE_HOOK_MESSAGE,
        RecordAction::Delete => RECORD_DELETE_HOOK_MESSAGE,
    }
}

/// The `400` a record model-stage hook abort renders as.
///
/// Covers PocketBase's `OnRecord{Create,Update,Delete}`,
/// `OnRecordValidate` (inside `App.Save`), the `OnRecord*Execute` slots and the
/// record-domain `OnModel*` slots, because all of them fire while the record is
/// inside `App.Save`/`App.Delete` — the stage the HTTP handlers wrap.
pub(crate) fn record_hook_error(action: RecordAction) -> ApiError {
    ApiError::bad_request(record_hook_message(action))
}

/// The `400` a collection model-stage hook abort renders as.
///
/// `message` is the handler's own prefix (`Failed to create collection.` /
/// `Failed to update collection.`). Go concatenates the raw Go error text after
/// `" Raw error: \n"`, then `Sentenize` adds the final period:
/// `Failed to create collection. Raw error: \nblocked collection.`
pub(crate) fn collection_hook_error(message: &str, hook_message: &str) -> ApiError {
    ApiError::bad_request(format!("{message} Raw error: \n{hook_message}"))
}

/// Key under which a hook abort keeps its raw handler text on `raw_data`.
const HOOK_ERROR_KEY: &str = "hook_error";

/// The stage fallback a hook abort renders as when the handler did not return a
/// typed [`ferrobase_core::Error::Api`].
///
/// The variants match the table in the module docs; every trigger point names
/// its stage so the default envelope stays inspectable in one place.
#[derive(Debug, Clone)]
pub(crate) enum HookStage {
    /// Request-phase hooks (record/collection/auth/batch/settings/otp/email/
    /// file/realtime): PocketBase's generic `400`.
    Request,
    /// Record/model lifecycle stage for `action`: the operation's `400`.
    Record(RecordAction),
    /// Collection model stage: the handler's own message prefix.
    Collection(String),
    /// Single-record query hook: PocketBase's normal `404`.
    Query,
    /// Enrich: the `500` with the given envelope message.
    Enrich(&'static str),
}

/// Renders a hook handler error through the unified stage mapping.
///
/// This is the single entry point every trigger point uses:
///
/// 1. [`ferrobase_core::Error::Api`] is rendered verbatim (`status`, message,
///    `data`), so a hook can answer `403` with its own `data` exactly like
///    PocketBase's `e.ForbiddenError()`;
/// 2. any other error keeps the stage default from [`HookStage`].
///
/// A record/model-stage abort additionally records its raw handler text for the
/// after-error events and the request log ([`hook_abort_text`]).
pub(crate) fn hook_error(stage: HookStage, error: &ferrobase_core::Error) -> ApiError {
    if let Some(typed) = typed_hook_error(error) {
        return match stage {
            // A typed abort is still a hook abort: the after-error events and
            // the request log should see the handler's message, not the
            // operation envelope.
            HookStage::Record(_) => with_hook_text(typed, hook_error_text(error)),
            _ => typed,
        };
    }
    let text = hook_error_text(error);
    match stage {
        HookStage::Request => generic_hook_error(),
        HookStage::Record(action) => with_hook_text(record_hook_error(action), text),
        HookStage::Collection(message) => collection_hook_error(&message, &text),
        HookStage::Query => ApiError::not_found_row(),
        HookStage::Enrich(message) => {
            ApiError::internal(message).with_raw_data(Value::String(text))
        }
    }
}

/// Renders [`ferrobase_core::Error::Api`] verbatim, or `None` for any other
/// error.
///
/// Call sites that hold a core [`ferrobase_core::Error`] and do their own
/// wrapping (the collection CRUD handlers) use this before their stage default:
/// a typed hook error must reach the client unchanged.
pub(crate) fn typed_hook_error(error: &ferrobase_core::Error) -> Option<ApiError> {
    match error {
        ferrobase_core::Error::Api {
            status,
            message,
            data,
        } => Some(ApiError::new(
            status_code(*status),
            message.clone(),
            data.clone(),
        )),
        _ => None,
    }
}

/// The text a hook abort exposes to the after-error events and the request log.
///
/// [`ferrobase_core::Error::Hook`]'s `Display` prefixes `hook error: `, which is
/// stripped so the payload is the value the handler returned. For a typed
/// [`ferrobase_core::Error::Api`] the envelope message is the equivalent of
/// Go's `ApiError.Error()`.
pub(crate) fn hook_error_text(error: &ferrobase_core::Error) -> String {
    match error {
        ferrobase_core::Error::Hook(message) => message.clone(),
        ferrobase_core::Error::Api { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// Attaches the raw handler text of a model-stage hook abort.
fn with_hook_text(error: ApiError, text: impl Into<String>) -> ApiError {
    let mut raw = Map::new();
    raw.insert(HOOK_ERROR_KEY.to_owned(), Value::String(text.into()));
    error.with_raw_data(Value::Object(raw))
}

/// Returns the raw handler text of a model-stage hook abort, when the error is
/// one.
///
/// The record/model error events pass the original handler error to their
/// subscribers (PocketBase's `event.Error = err`), while the HTTP response keeps
/// the operation envelope; this is how the two are told apart.
pub(crate) fn hook_abort_text(error: &ApiError) -> Option<&str> {
    error
        .raw_data
        .as_ref()?
        .as_object()?
        .get(HOOK_ERROR_KEY)?
        .as_str()
}

/// Attaches the original driver error text to a failed pipeline operation.
///
/// The record CRUD handlers wrap the write failure with
/// `BadRequestError(message, err)`, so Go's `RawData()` is the driver error and
/// the request log records its text. The error events additionally expose it
/// through [`crate::record_hooks::error_event_raw`].
pub(crate) fn with_driver_error(error: ApiError, driver: impl Display) -> ApiError {
    error.with_raw_data(Value::String(driver.to_string()))
}

/// Returns the driver error text a failed pipeline operation kept, if any.
pub(crate) fn driver_error_text(error: &ApiError) -> Option<&str> {
    error.raw_data.as_ref()?.as_str()
}

/// Converts a core status code into an axum status.
///
/// [`ferrobase_core::Error::Api`] stores the raw `u16`; an out-of-range value
/// (impossible through the public HTTP status space, but constructible by a
/// plugin) is reported as an internal error rather than panicking on the
/// response path.
fn status_code(status: u16) -> StatusCode {
    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

/// Takes the response a hook handler stored in an event's opaque slot.
///
/// # Approximation: `e.Written()`
///
/// PocketBase handlers write the response directly (`e.JSON`, `e.String`, ...)
/// and the default handler checks `e.Written()` to skip its own logic.
/// Ferrobase's core cannot name an axum response, so request/auth events carry
/// it in an opaque [`HookResponse`](ferrobase_core::events::HookResponse) slot;
/// this helper is the single place that downcasts it back.
///
/// Returns `None` when the handler chain did not store a response. Only
/// request/auth hooks that have a default response expose the slot, so an
/// event of any other kind never reaches this helper. A slot that does not hold
/// an `axum::response::Response` (a handler stored some other type) is a
/// programming error the API cannot render: it is logged and treated as "no
/// override", never as a panic.
pub(crate) fn response_override(event: &mut impl ResponseSlot) -> Option<Response> {
    let slot = event.take_response()?;
    // `set_response` stores the value inside a `Mutex` so the opaque slot stays
    // `Send + Sync` even though `axum`'s `Body` is not `Sync`. The slot is the
    // only owner of its `Arc` (it exposes no borrow), so the failure branches
    // below only trigger on a leaked clone or a poisoned lock; both are logged
    // and treated as "no override" rather than a panic on the response path.
    let slot = match slot.downcast::<std::sync::Mutex<Response>>() {
        Ok(slot) => slot,
        Err(_) => {
            tracing::warn!(
                "hook response slot does not hold an axum response; ignoring the response override"
            );
            return None;
        }
    };
    let slot = match Arc::try_unwrap(slot) {
        Ok(slot) => slot,
        Err(_) => {
            tracing::warn!("hook response slot was cloned; ignoring the response override");
            return None;
        }
    };
    match slot.into_inner() {
        Ok(response) => Some(response),
        Err(_) => {
            tracing::warn!("hook response slot was poisoned; ignoring the response override");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_error_is_a_generic_400() {
        let error = generic_hook_error();
        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(error.message, GENERIC_HOOK_MESSAGE);
        assert_eq!(error.data, serde_json::json!({}));
    }

    #[test]
    fn record_actions_use_pocketbase_wording() {
        assert_eq!(
            record_hook_error(RecordAction::Create).message,
            "Failed to create record."
        );
        assert_eq!(
            record_hook_error(RecordAction::Update).message,
            "Failed to update record."
        );
        assert_eq!(
            record_hook_error(RecordAction::Delete).message,
            "Failed to delete record. Make sure that the record is not part of a required relation reference."
        );
        for action in [
            RecordAction::Create,
            RecordAction::Update,
            RecordAction::Delete,
        ] {
            assert_eq!(
                record_hook_error(action).status,
                axum::http::StatusCode::BAD_REQUEST
            );
        }
    }

    #[test]
    fn collection_error_appends_the_raw_hook_message() {
        let error = collection_hook_error("Failed to create collection.", "blocked collection");
        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(
            error.message,
            "Failed to create collection. Raw error: \nblocked collection."
        );
        // An already-terminated message is not double-punctuated.
        let error = collection_hook_error("Failed to update collection.", "boom.");
        assert_eq!(
            error.message,
            "Failed to update collection. Raw error: \nboom."
        );
    }

    #[test]
    fn typed_api_errors_render_verbatim() {
        let typed = ferrobase_core::Error::api(403, "nope", serde_json::json!({"reason": "x"}));

        let request = hook_error(HookStage::Request, &typed);
        assert_eq!(request.status, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(request.message, "Nope.");
        assert_eq!(request.data, serde_json::json!({"reason": "x"}));
        assert_eq!(hook_abort_text(&request), None);

        // A record-stage abort keeps its status/data and still marks itself as a
        // hook abort for the after-error events.
        let record = hook_error(HookStage::Record(RecordAction::Create), &typed);
        assert_eq!(record.status, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(record.message, "Nope.");
        assert_eq!(record.data, serde_json::json!({"reason": "x"}));
        assert_eq!(hook_abort_text(&record), Some("nope"));

        // Every stage honours the typed error before its default.
        for stage in [
            HookStage::Collection("Failed to create collection.".to_owned()),
            HookStage::Query,
            HookStage::Enrich("Failed to enrich record."),
        ] {
            let mapped = hook_error(stage, &typed);
            assert_eq!(mapped.status, axum::http::StatusCode::FORBIDDEN);
            assert_eq!(mapped.message, "Nope.");
            assert_eq!(mapped.data, serde_json::json!({"reason": "x"}));
        }
    }

    #[test]
    fn plain_hook_errors_keep_the_stage_default() {
        let plain = ferrobase_core::Error::Hook("boom".to_owned());

        let request = hook_error(HookStage::Request, &plain);
        assert_eq!(request.status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(request.message, GENERIC_HOOK_MESSAGE);
        assert_eq!(request.data, serde_json::json!({}));
        assert_eq!(hook_abort_text(&request), None);

        let record = hook_error(HookStage::Record(RecordAction::Update), &plain);
        assert_eq!(record.status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(record.message, "Failed to update record.");
        assert_eq!(record.data, serde_json::json!({}));
        assert_eq!(hook_abort_text(&record), Some("boom"));

        let query = hook_error(HookStage::Query, &plain);
        assert_eq!(query.status, axum::http::StatusCode::NOT_FOUND);

        let enrich = hook_error(HookStage::Enrich("Failed to enrich record."), &plain);
        assert_eq!(enrich.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(enrich.message, "Failed to enrich record.");
        assert_eq!(hook_abort_text(&enrich), None);

        let collection = hook_error(
            HookStage::Collection("Failed to create collection.".to_owned()),
            &plain,
        );
        assert_eq!(
            collection.message,
            "Failed to create collection. Raw error: \nboom."
        );
    }

    #[test]
    fn driver_text_is_what_the_request_log_records() {
        use axum::response::IntoResponse;

        let error = with_driver_error(
            ApiError::bad_request("Failed to create record."),
            "sqlite error: UNIQUE constraint failed: posts.title",
        );
        let response = error.into_response();
        let log = response
            .extensions()
            .get::<crate::error::ErrorLogData>()
            .expect("the request logger reads the details extension");
        assert_eq!(
            log.details,
            serde_json::json!("sqlite error: UNIQUE constraint failed: posts.title"),
            "the driver text stays the logged `details` value, like Go's RawData"
        );
        assert_eq!(log.message, "Failed to create record.");
    }

    #[test]
    fn driver_text_and_hook_text_never_share_an_encoding() {
        let failed = with_driver_error(
            ApiError::bad_request("Failed to create record."),
            "sqlite error: UNIQUE constraint failed: posts.title",
        );
        assert_eq!(
            driver_error_text(&failed),
            Some("sqlite error: UNIQUE constraint failed: posts.title")
        );
        assert_eq!(hook_abort_text(&failed), None);

        let abort = hook_error(
            HookStage::Record(RecordAction::Create),
            &ferrobase_core::Error::Hook("boom".to_owned()),
        );
        assert_eq!(driver_error_text(&abort), None);
        assert_eq!(hook_abort_text(&abort), Some("boom"));
    }
}
