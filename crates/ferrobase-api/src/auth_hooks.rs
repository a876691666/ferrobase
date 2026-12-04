//! Shared `on_record_auth_*` hook trigger points.
//!
//! PocketBase fires the record-auth hooks from the HTTP auth handlers (they are
//! *request* hooks: `App.Save` never triggers them). Ferrobase keeps the same
//! placement and triggers them from `auth_api.rs`, `otp_api.rs` and
//! `oauth2_api.rs`; this module owns the shared plumbing (event building,
//! actor/request-context hydration, record hydration and the tag matcher).
//!
//! # Stages
//!
//! | Slot | Trigger point |
//! |---|---|
//! | `on_record_auth_with_password_request` | after the identity lookup (the record may be absent), before the password comparison and the `authRule` check |
//! | `on_record_auth_request` | after a method authenticated the record and the token was signed, before the MFA decision and the `{token, record}` serialization |
//! | `on_record_auth_refresh_request` | after the `authRule` check, before the token renewal |
//! | `on_record_request_otp_request` | after the identity lookup and the plaintext OTP generation, before the `_otps` row is inserted and mailed |
//! | `on_record_auth_with_otp_request` | after the OTP row/code/expiry/rate-limit validation, before the OTP row is deleted and the record is marked verified |
//! | `on_record_auth_with_oauth2_request` | after the provider user info was fetched and the existing record resolved, before the record is created/updated and the external-auth link is inserted |
//!
//! The six password-reset/verification/email-change slots are triggered from
//! `email_api.rs`.
//!
//! # Tags
//!
//! Record-domain hooks match both acceptable tags (PocketBase's
//! `baseRecordEventData.Tags()`), so every trigger calls
//! [`AsyncHook::trigger_chain_tagged_any`](ferrobase_core::AsyncHook::trigger_chain_tagged_any)
//! with `[collection.name, collection.id]`. A handler bound to either value
//! observes the event exactly once.
//!
//! # Read-back
//!
//! The default chain handler reads the flow's mutable fields back from the
//! event and acts on them. Every slot has its own event struct (see
//! [`ferrobase_core::AuthFlow`] for the field/flow matrix):
//!
//! | Flow | Read back |
//! |---|---|
//! | `Auth` | `token` (and `meta`, where the response carries a `meta` member — OAuth2) |
//! | `WithPassword` | `password`, `record` (a replaced record id re-resolves the verified row); `identity`/`identity_field` are informational — PocketBase keeps the row the pre-hook lookup found |
//! | `WithOtp` | `otp` (the `_otps` row that is deleted and whose `sentTo` decides the verified upgrade) |
//! | `RequestOtp` | `password` (the plaintext that is hashed into `_otps` and mailed), `record` |
//! | `WithOAuth2` | `record` (a replaced record id switches the flow from create to update), `is_new_record` (the response `meta.isNew`), `meta` (the response `meta`) |
//! | `Refresh` | `record` (a replaced record id is the one that gets the new token) |
//!
//! # Chain
//!
//! Every slot goes through [`trigger`], which runs the registered handlers as
//! [`AsyncHook::trigger_chain_tagged_any`](ferrobase_core::AsyncHook::trigger_chain_tagged_any)
//! and the flow's default work as the chain's terminal element. The default
//! runs *inside* `e.Next()` (PocketBase's `handlers[i](event)`), so the token
//! issue, session/`_otps` write, mail send and record writes complete during
//! the call: a handler can edit the event before `next()` to change what the
//! default acts on, while an edit made after `next()` is too late to change
//! what was already persisted (or the status the default already stored). A
//! handler that returns without `next()` skips the default — no token, no
//! write, no mail — and answers `200 OK` with an empty body.
//!
//! # A written response on the auth-response flows
//!
//! PocketBase's `recordAuthResponse` returns before writing its `{token,
//! record}` JSON when the response writer is already written
//! (`apis/record_helpers.go:72`). The password, OTP, OAuth2 and refresh flows
//! funnel their default into that function, so a handler that writes a response
//! and then calls `next()` still runs the default's side effects (credential
//! verification, token signing, row writes) but the client receives the
//! handler's response unchanged: no token and no serialized record are
//! appended. The OTP-request and email flows have no such check in PocketBase
//! and keep Go's `net/http` append order — see
//! [`crate::hook_response`].
//!
//! # Documented deviations from PocketBase
//!
//! - Ferrobase declares one event struct per hook like PocketBase, but every
//!   struct carries the union field set of the twelve flows; only the fields
//!   listed for the flow are honored (see [`ferrobase_core::AuthFlow`]).
//! - `OnRecordAuthWithPasswordRequest`: PocketBase honors a handler-replaced
//!   `Record` through its in-memory password field, while Ferrobase re-resolves
//!   a replaced record id and compares against the hash stored in the row. A
//!   handler therefore cannot inject a password hash; `password` is the
//!   supported way to change what is verified. Ferrobase deliberately matches
//!   PocketBase on `identity`/`identity_field`: rewriting them does **not**
//!   re-run the lookup. The row resolved before the hook fired (or a replaced
//!   `record` id) is the one whose password is verified and whose token is
//!   signed, exactly like Go's callback reading `e.Record`/`e.Password`.
//! - `OnRecordRequestOTPRequest` with an unknown email: PocketBase writes the
//!   dummy `200 {"otpId":...}` response inside the hook callback when
//!   `Record == nil` and then returns an error. Ferrobase triggers the hook
//!   first and writes the same dummy `200` after it returns, so an aborting
//!   handler answers the generic `400` envelope in both implementations and the
//!   dummy response is not visible to the handler.
//! - Auth records hydrated for the event do not carry the `password`/`tokenKey`
//!   columns (the API row decoder hides them, like every other record read).
//! - `AuthFlow::Auth`'s `meta` is only part of the OAuth2 `{meta, record,
//!   token}` response; the shared `{token, record}` response has no `meta`
//!   member, so a `meta` replacement is informational for the password/OTP/
//!   refresh/impersonate flows.
//!
//! # Fast path
//!
//! [`trigger`] always builds the event because the default must run even when
//! no handler is bound (the chain's empty path runs the terminal directly), but
//! record hydration stays lazy: [`load_for_hook`] performs the lookup only when
//! a handler is bound. An application without auth hooks therefore pays no
//! extra query.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;

use axum::response::{IntoResponse, Response};
use ferrobase_core::events::ResponseSlot;
use ferrobase_core::{
    App, AppHandle, AsyncHook, ChainEvent, RecordAuthRefreshRequestEvent, RecordAuthRequestEvent,
    RecordAuthWithOAuth2RequestEvent, RecordAuthWithOtpRequestEvent,
    RecordAuthWithPasswordRequestEvent, RecordConfirmEmailChangeRequestEvent,
    RecordConfirmPasswordResetRequestEvent, RecordConfirmVerificationRequestEvent,
    RecordRequestEmailChangeRequestEvent, RecordRequestOtpRequestEvent,
    RecordRequestPasswordResetRequestEvent, RecordRequestVerificationRequestEvent,
};
use ferrobase_record::Record;
use ferrobase_schema::Collection;
use serde_json::{Map, Value};

use crate::error::ApiError;
use crate::hook_errors::{GENERIC_HOOK_MESSAGE, HookStage, hook_error as map_hook_error};
use crate::record_hooks::stored_record;
use crate::records::query_one_by_id;

/// Re-export of the record-level actor hydration helper.
///
/// Auth events carry the same neutral [`ferrobase_record::Actor`] as the record
/// events, derived from the API [`AuthContext`](crate::auth::AuthContext).
pub(crate) use crate::record_hooks::actor_from_auth;

/// Re-export of the record-level request-context helper.
///
/// Turns an HTTP [`RequestInfo`](crate::records::RequestInfo) into the
/// [`ferrobase_record::RequestContext`] the event exposes to filter/rule
/// macros; `None` keeps PocketBase's `default` context.
pub(crate) use crate::record_hooks::request_context;

/// Extracts the framework-neutral HTTP request snapshot of an auth event.
///
/// PocketBase's auth handlers receive the surrounding `*core.RequestEvent`, so
/// the event exposes `e.Request`; Ferrobase's [`RequestInfo`] carries the
/// snapshot ([`crate::records::RequestInfo::hook_request`]) and this helper
/// hands it to the event. `None` keeps the event without an HTTP request (the
/// Rust service path).
pub(crate) fn hook_request(
    request: Option<&crate::records::RequestInfo>,
) -> Option<Arc<ferrobase_core::RequestContext>> {
    request.and_then(|info| info.hook_request.clone())
}

/// The mutation seam shared by the twelve typed auth request events.
///
/// [`trigger`] is generic over this trait so it can install the running app
/// handle on any slot's payload without knowing which flow fired. The concrete
/// fields stay on the event structs, which is what PocketBase's per-flow
/// structs expose to handlers.
pub(crate) trait AuthEventPayload {
    /// Returns the auth record the flow resolved, when any.
    fn record(&self) -> Option<&Record>;

    /// Installs the running app's weak handle before the hook chain runs.
    fn set_app(&mut self, app: Option<AppHandle>);

    /// Whether a handler-written response suppresses the flow's default body.
    ///
    /// PocketBase's `recordAuthResponse` returns before serializing
    /// `{token, record}` (and before the MFA decision) when the shared
    /// `ResponseWriter` is already written (`apis/record_helpers.go:72`). The
    /// password, OTP, OAuth2 and refresh flows funnel their default into that
    /// same function, so a write by **any** of their hooks reaches the check.
    /// Ferrobase keeps one response slot per event, so the equivalent signal is
    /// "this flow's response belongs to the auth-response chain"; the
    /// `OnRecordRequestOTPRequest` and email flows have no such check in
    /// PocketBase and keep Go's append rule.
    fn written_stops_default_body(&self) -> bool;
}

macro_rules! impl_auth_event_payload {
    ($($event:ty => $written_stops:expr),* $(,)?) => {
        $(
            impl AuthEventPayload for $event {
                fn record(&self) -> Option<&Record> {
                    self.record.as_ref()
                }

                fn set_app(&mut self, app: Option<AppHandle>) {
                    self.app = app;
                }

                fn written_stops_default_body(&self) -> bool {
                    $written_stops
                }
            }
        )*
    };
}

impl_auth_event_payload!(
    RecordAuthRequestEvent => true,
    RecordAuthWithPasswordRequestEvent => true,
    RecordAuthWithOtpRequestEvent => true,
    RecordAuthRefreshRequestEvent => true,
    RecordAuthWithOAuth2RequestEvent => true,
    RecordRequestOtpRequestEvent => false,
    RecordRequestPasswordResetRequestEvent => false,
    RecordRequestVerificationRequestEvent => false,
    RecordRequestEmailChangeRequestEvent => false,
    RecordConfirmPasswordResetRequestEvent => false,
    RecordConfirmVerificationRequestEvent => false,
    RecordConfirmEmailChangeRequestEvent => false,
);

/// The boxed future a flow's default chain handler returns.
///
/// The default produces the endpoint's response (token issue, session/row
/// write, mail send, confirmation) instead of returning the mutated event, so
/// `trigger` can return that response directly.
pub(crate) type BoxAuthHookFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Response, ApiError>> + Send + 'a>>;

/// Triggers one auth request hook slot as a chain and runs the flow's default.
///
/// `default` is the endpoint work that used to follow the trigger (verify the
/// credentials, issue the token, consume the OTP, send the mail, apply the
/// confirmation, build the response). It is the chain's terminal element and
/// runs *inside* `e.Next()`, exactly like PocketBase's
/// `handlers[i](event)`: a handler that reaches the end of the chain through
/// [`ChainEvent::next`](ferrobase_core::ChainEvent::next) (`e.Next()`) runs it;
/// one that returns without `next()` does not.
///
/// # Observable contract
///
/// * tag semantics are unchanged: the event matches a handler bound to the
///   collection **name** or **id** (PocketBase's `baseRecordEventData.Tags()`),
///   and a matching handler runs exactly once;
/// * a handler that never calls `next()` skips the default: no token, no row
///   write, no mail — the request answers `200 OK` with an empty body (or the
///   response the handler stored),
///   [`ferrobase_core::HookOutcome::skip_default`] is derived from "the
///   terminal was not reached";
/// * the default's own answer (a token, a stored record, a mail flow) is
///   written and stored **during** `next()`, so a handler's post-`next()` code
///   can no longer change what was persisted — PocketBase's ordering;
/// * a handler that aborts before `next()` is rendered verbatim (PocketBase's
///   generic `400` for a plain hook error, the typed status/message/data for
///   [`ferrobase_core::Error::Api`]) and the default never runs;
/// * on the auth-response flows (`OnRecordAuthRequest` and the password/OTP/
///   OAuth2/refresh slots whose default funnels into `recordAuthResponse`) a
///   handler that wrote a response and then calls `next()` still runs the
///   default for its side effects, but its answer is **not** appended: the
///   handler's response is returned unchanged, so no token and no serialized
///   record leak into the hook's answer. That is PocketBase's `e.Written()`
///   check in `apis/record_helpers.go:72`;
/// * the `OnRecordRequestOTPRequest` and email flows keep Go's `net/http` write
///   order instead: the handler's status/headers win and the default body is
///   appended after the handler's bytes, the same merge the record chain
///   applies;
/// * a stored response wins over a handler error returned **without**
///   `next()` — Go's response is already on the wire — see
///   [`crate::hook_errors::response_override`].
pub(crate) async fn trigger<E, F>(
    app: &App,
    hook: &AsyncHook<E>,
    collection: &Collection,
    build: impl FnOnce() -> E,
    default: F,
) -> Result<Response, ApiError>
where
    E: AuthEventPayload + ResponseSlot + ChainEvent + 'static,
    F: for<'a> FnOnce(&'a mut E) -> BoxAuthHookFuture<'a> + Send + 'static,
{
    let mut event = build();
    event.set_app(app.handle());

    // One-shot slot: the chain stores its terminal element as an `Fn`, while
    // the endpoint default is consumed by its single call — the same one-shot
    // shape as PocketBase's `Trigger(event, oneOffHandlerFuncs...)`.
    let slot = Arc::new(Mutex::new(Some(default)));

    let tags = [collection.name.as_str(), collection.id.as_str()];
    let chain = hook
        .trigger_chain_tagged_any(&tags, &mut event, move |event| {
            let slot = Arc::clone(&slot);
            // Written inline so the higher-ranked `Fn` bound of the chain
            // trigger drives the closure's inference.
            Box::pin(async move {
                // PocketBase always runs the default body after `e.Next()`
                // (`e.Written()` never stops the *chain*), but the auth-response
                // default checks `e.Written()` and returns before writing its
                // `{token, record}` JSON (`apis/record_helpers.go:72`). Take the
                // handler's response aside so the default's own write cannot
                // drop it, run the default, then either merge both (Go's
                // `net/http` append) or, on the auth-response flows, keep the
                // handler's answer alone.
                let hook_response = crate::hook_errors::response_override(event);
                let written_stops_default = event.written_stops_default_body();
                let Some(default) = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                else {
                    // A second `next()` (impossible through the chain cursor):
                    // leave the first response in place.
                    if let Some(hook_response) = hook_response {
                        ResponseSlot::set_response(event, Arc::new(Mutex::new(hook_response)));
                    }
                    return Ok(());
                };
                // The default body runs inside `e.Next()`, like PocketBase's
                // terminal `handlers[i](event)`; its answer goes to the same
                // response slot handlers use for `e.Written()`.
                let response = match default(event).await {
                    Ok(response) => response,
                    Err(error) => error.into_response(),
                };
                let merged = if written_stops_default && hook_response.is_some() {
                    // The auth-response short-circuit: the default ran for its
                    // side effects (credential check, token signing, row write),
                    // but its response is dropped and the handler's answer is
                    // what the client receives.
                    hook_response
                } else {
                    crate::hook_response::merge_default_response(hook_response, Some(response))
                };
                let merged = merged.expect("the default body always answers with a response");
                ResponseSlot::set_response(event, Arc::new(Mutex::new(merged)));
                Ok(())
            })
        })
        .await;

    // A stored response (the default's own answer included) wins.
    if let Some(response) = crate::hook_errors::response_override(&mut event) {
        return Ok(response);
    }
    match chain {
        // No handler let the chain reach the terminal: the default never ran,
        // so nothing was written and the request answers the un-written
        // `200 OK` with an empty body.
        Ok(()) => Ok(crate::record_hooks::default_skipped_response()),
        Err(handler_error) => {
            tracing::warn!(
                %handler_error,
                collection = %collection.name,
                record = event.record().map_or("", Record::id),
                "auth request hook failed"
            );
            Err(map_hook_error(HookStage::Request, &handler_error))
        }
    }
}

/// Hydrates an API record map into the [`Record`] an auth event carries.
///
/// The map is the output of `query_one_by_id`/`query_one_map`;
/// `collectionId`/`collectionName` are API-only helper keys and are stripped.
/// A map that cannot be hydrated logs a warning and yields `None`, so the event
/// carries `record: None` instead of failing the request.
pub(crate) fn record_from_map(
    collection: &Collection,
    values: &Map<String, Value>,
) -> Option<Record> {
    stored_record(collection, values)
}

/// Loads an API record map by id.
///
/// Shared by the auth handlers that let a hook replace the event record and
/// then need the row again (the OTP request flow). A lookup failure becomes the
/// generic internal error, like every other auth read.
pub(crate) async fn load_record_map(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Result<Option<Map<String, Value>>, ApiError> {
    let id = record_id.to_owned();
    let collection_for_query = Arc::new(collection.clone());
    app.db()
        .with_conn_retry(move |conn| query_one_by_id(conn, &collection_for_query, &id))
        .await
        .map_err(|error| {
            tracing::warn!(
                %error,
                collection = %collection.name,
                "auth hook record load failed"
            );
            ApiError::internal(GENERIC_HOOK_MESSAGE)
        })
}

/// Loads the record of an auth slot, but only when a handler is bound.
///
/// Returns `None` when the slot has no handler (keeping the [`trigger`] fast
/// path cheap), when `record_id` is `None` (the flow resolved no record yet) or
/// when the row cannot be hydrated. A lookup failure is logged (by
/// [`load_record_map`]) and treated like a missing row.
pub(crate) async fn load_for_hook<E>(
    app: &App,
    hook: &AsyncHook<E>,
    collection: &Collection,
    record_id: Option<&str>,
) -> Option<Record> {
    let record_id = record_id?;
    if hook.is_empty() {
        return None;
    }

    match load_record_map(app, collection, record_id).await {
        Ok(record) => record
            .as_ref()
            .and_then(|values| record_from_map(collection, values)),
        Err(_) => None,
    }
}
