//! Plain-data lifecycle events for the async hook layer.
//!
//! The payload fields deliberately contain only owned, serializable-in-principle
//! data: no `&App`, no database handle and no API type. That keeps the payload
//! independent from `ferrobase-api` (which depends on this crate, never the
//! other way around) while still carrying the model the handler needs.
//!
//! The one exception is the transient chain cursor (`next`/`next_called`,
//! PocketBase's embedded `hook.Event`): it exists only while
//! [`AsyncHook::trigger_chain`](crate::async_hooks::AsyncHook::trigger_chain)
//! runs, is never serialized and never takes part in event comparisons.
//!
//! Trigger points are documented on the matching [`crate::AppHooks`] fields.
//! The `at` timestamp is taken when the event is constructed, right before the
//! hook chain runs.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use ferrobase_dbx::{RawExpr, SelectQuery};
use ferrobase_jobs::mailer::Message;
use ferrobase_record::{Actor, Record, RequestContext as RecordRequestContext};
use ferrobase_schema::{Collection, OwnedRecordFilterResolver};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::async_hooks::{ChainEvent, NextFn};
use crate::settings::SharedSettings;

/// An API response a request-level hook handler wrote into the event.
///
/// # Approximation: `e.Written()` — a Ferrobase extension
///
/// PocketBase request handlers write the response directly (`e.JSON`,
/// `e.String`, ...) into the `net/http` writer. Ferrobase's core must not
/// depend on axum, so it cannot name a `Response`. The event instead carries
/// the response in this opaque `Any` slot: the API layer stores its
/// `axum::response::Response` through the event's `set_response`, and the
/// trigger helper downcasts the slot back once the handler chain returns.
///
/// A stored response is merged with the endpoint's default body in Go's write
/// order: when the chain reaches `event.next()`, the first response keeps its
/// status and headers and the default bytes are **appended** after the stored
/// body (`net/http` semantics). A first response that streams keeps the stream
/// and the later body is discarded, because a stream cannot be concatenated. A
/// handler that writes and returns without `event.next()` skips the default
/// logic entirely. PocketBase's record-auth chain is the one place where the
/// default is also skipped after a write: its terminal returns early on
/// `e.Written()` (`apis/record_helpers.go:72`).
///
/// Only request/auth hooks that have a default response expose the slot. A
/// handler that writes a response and then returns an error still wins: the
/// stored response is returned and the error is logged, matching Go where the
/// response is already on the wire. The slot is event-local, holds one value
/// and never takes part in event comparisons.
///
/// The slot is `Send + Sync` even though the stored `axum` response is not:
/// `Response` carries a [`Body`](https://docs.rs/axum/latest/axum/body/struct.Body.html)
/// that is `Send` but not `Sync`, so `set_response` stores it inside a
/// [`Mutex`]. The lock is taken once, by the API-layer `take_response`, and the
/// slot value itself stays opaque to core.
///
/// # Reading the written response (PocketBase `e.Written()`)
///
/// A handler can observe what an earlier handler wrote **without consuming
/// it**: [`ResponseSlot::written`] answers PocketBase's `e.Written()` and
/// [`ResponseSlot::response`] borrows the slot value. The value is an opaque
/// `Any` because core cannot name an `axum::response::Response`; the API layer
/// documents the concrete shape and adds read-only accessors
/// (`ferrobase_api::hook_response::HookResponseRead`: `status`, `headers`,
/// `body_bytes`). The consuming side is unchanged: the API takes the response
/// out with [`ResponseSlot::take_response`] after the chain returns and merges
/// it with the default body (or returns it alone when the chain never reached
/// the default).
///
/// # Residual: `e.Written()` short-circuits only the record-auth default
///
/// Go checks `e.Written()` before its default body only in the record-auth
/// terminal (`apis/record_helpers.go:72`) and the JSVM bridge. Ferrobase's
/// request chains merge instead (see above); the observe-only short-circuit
/// endpoints keep the "written response answers the request" behaviour. That
/// precedence is unchanged by the read accessors.
///
/// [`Mutex`]: std::sync::Mutex
pub type HookResponse = std::sync::Arc<dyn std::any::Any + Send + Sync>;

/// Read/write access to an event's [`HookResponse`] slot.
///
/// One generic short-circuit helper can then take the response out of any
/// request-level event without a per-event downcast, and one API-layer blanket
/// extension-trait impl can store one without repeating the builder per event.
/// A handler uses the read side ([`written`](ResponseSlot::written) /
/// [`response`](ResponseSlot::response)) to observe what it or an earlier
/// handler wrote; only the API layer knows how to downcast the opaque value
/// (`set_response` takes the already-wrapped [`HookResponse`]).
pub trait ResponseSlot {
    /// Takes the stored response out of the event, leaving the slot empty.
    fn take_response(&mut self) -> Option<HookResponse>;

    /// Stores a response in the event, replacing any previous value.
    ///
    /// The caller supplies the already-wrapped [`HookResponse`]: the API layer
    /// wraps its `axum::response::Response` in a `Mutex` (so the slot stays
    /// `Send + Sync` even though `axum`'s `Body` is not `Sync`) before handing
    /// it over. Handlers normally use the event's own inherent `set_response`,
    /// which performs that wrapping for them.
    fn set_response(&mut self, response: HookResponse);

    /// Borrows the stored response, if a handler already wrote one.
    ///
    /// This is the non-consuming half of [`take_response`](Self::take_response):
    /// a handler can inspect what an earlier handler wrote (PocketBase's
    /// `e.Written()` plus a read of the bytes it wrote) and the endpoint's
    /// default can still be replaced by the same value afterwards. `None` means
    /// nothing was written yet.
    ///
    /// The value is opaque here because core cannot name an `axum` response;
    /// the API layer adds the read-only accessors through
    /// `ferrobase_api::hook_response::HookResponseRead`.
    ///
    /// The default answers `None` so a foreign `ResponseSlot` implementation
    /// written before this method existed keeps compiling and reports an
    /// unwritten slot; every in-tree event overrides it with its own field.
    #[must_use]
    fn response(&self) -> Option<&HookResponse> {
        None
    }

    /// Whether a handler already wrote the response (PocketBase's
    /// `e.Written()`, `tools/router/event.go:51`).
    ///
    /// This is the non-consuming form of `take_response().is_some()`: it
    /// borrows the slot instead of emptying it, so a handler can ask *and* a
    /// later reader can still inspect the content. The consumption semantics of
    /// [`take_response`](Self::take_response) are unchanged — the endpoint still
    /// takes the response out once, after the chain returns.
    ///
    /// PocketBase's `Written` reports `false` when the response writer does not
    /// expose the tracker (`getWritten` returns `false` for writers that do not
    /// implement it); Ferrobase's slot is tracker and writer in one, so the
    /// answer is exactly "the slot has a value".
    #[must_use]
    fn written(&self) -> bool {
        self.response().is_some()
    }

    /// The HTTP request this hook fired for (PocketBase's `e.Request`).
    ///
    /// PocketBase embeds `*router.Event` in `*RequestEvent`, so every event
    /// that carries a response slot can also read the request that triggered
    /// it. Ferrobase keeps the two slots separate but exposes both through
    /// this one trait, which lets a generic response helper
    /// (`HookResponseExt`) stay a single blanket impl: an event that has no
    /// request (a direct bootstrap event, or [`HookOutcome`]) keeps the
    /// default `None` instead of needing a parallel trait.
    ///
    /// `None` means the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event); a request-dependent
    /// writer then behaves as if no conditional or range header was present.
    fn request_snapshot(&self) -> Option<&RequestContext> {
        None
    }
}

/// The short-circuit outcome of a request-level hook chain.
///
/// PocketBase's request handlers decide what happens next from two signals:
/// whether the handler already wrote the response (`e.Written()`) and whether
/// it returned without calling `e.Next()`. Ferrobase stores only the response;
/// each event's `outcome()` accessor derives the second signal from the chain
/// cursor ([`ChainEvent::next_called`]) and packs both into this value so the
/// API layer applies one evaluation order:
///
/// 1. a stored [`HookOutcome::response`] keeps its status/headers and the
///    default body is appended when the chain reached the default (Go's
///    `net/http` write order); the record-auth terminal is the exception and
///    returns the stored response alone (`apis/record_helpers.go:72`),
/// 2. otherwise a derived skip (the handler returned without `event.next()`)
///    answers `200 OK` with an empty body — Go writes `200` for a handler that
///    returns without writing, never `204`,
/// 3. otherwise the endpoint's default logic runs.
///
/// # Residual: only the record-auth terminal short-circuits
///
/// PocketBase only checks `e.Written()` in `apis/record_helpers.go:72` and the
/// JSVM bridge; for every other endpoint Go's default still runs and
/// `net/http` appends its body. See [`HookResponse`].
///
/// The response stays opaque for the same reason as [`HookResponse`]: core
/// cannot name an `axum::response::Response`. The API layer downcasts it through
/// [`ResponseSlot::take_response`]. A handler that wants to *read* the response
/// instead of consuming it uses [`ResponseSlot::written`] and
/// [`ResponseSlot::response`].
pub struct HookOutcome {
    /// Response a handler wrote, if any (PocketBase's `e.Written()`).
    pub response: Option<HookResponse>,
    /// Whether the handler returned without reaching `event.next()`
    /// (PocketBase's `return` without `e.Next()`).
    ///
    /// This is a **derived value**, not an event field: `outcome()` computes it
    /// as `!next_called`, so the chain cursor is the only switch. There is no
    /// public flag to set; a handler that wants the endpoint's default work
    /// calls `event.next()`.
    pub skip_default: bool,
}

impl ResponseSlot for HookOutcome {
    fn take_response(&mut self) -> Option<HookResponse> {
        self.response.take()
    }

    fn set_response(&mut self, response: HookResponse) {
        self.response = Some(response);
    }

    fn response(&self) -> Option<&HookResponse> {
        self.response.as_ref()
    }
}

/// Generates the [`ResponseSlot`] impl for a request event.
///
/// Every event that carries the opaque response slot (`response`) and the
/// request snapshot (`request`) exposes the same pieces: take the response,
/// store one, borrow it for a read ([`ResponseSlot::response`]) and report the
/// request the hook fired for ([`ResponseSlot::request_snapshot`]). Written
/// once here so the record, collection, batch, settings, auth, file and realtime
/// events cannot drift; events without a request slot ([`HookOutcome`])
/// implement the same read side by hand.
macro_rules! response_slot_impl {
    ($($event:ident),* $(,)?) => {
        $(
            impl ResponseSlot for $event {
                fn take_response(&mut self) -> Option<HookResponse> {
                    self.response.take()
                }

                fn set_response(&mut self, response: HookResponse) {
                    self.response = Some(response);
                }

                fn response(&self) -> Option<&HookResponse> {
                    self.response.as_ref()
                }

                fn request_snapshot(&self) -> Option<&RequestContext> {
                    self.request.as_deref()
                }
            }
        )*
    };
}

/// Generates the inherent `set_response` writer for the events whose API layer
/// returns a stored response: file download/token and realtime connect/
/// subscribe.
///
/// [`response_slot_impl!`] already defines the **trait** method, but it takes the
/// pre-wrapped [`HookResponse`] because that is the shape the API layer passes
/// around. A handler holds an `axum::response::Response`, not that wrapper, so
/// this macro adds the same convenience the record and auth events expose
/// (`event.set_response(response)` performs the wrapping) and every request
/// event that can answer a request on its own is written the same way.
macro_rules! event_set_response {
    ($($event:ident),* $(,)?) => {
        $(
            impl $event {
                /// Stores the API response this request should return.
                ///
                /// # Approximation: `e.Written()`
                ///
                /// PocketBase's `e.JSON`/`e.String` write the HTTP response in
                /// place; a Ferrobase core event cannot hold one, so it holds it
                /// opaquely. After the handler chain returns, the API downcasts
                /// the slot to `axum::response::Response` and merges it with the
                /// endpoint's default body (streaming the file bytes, signing
                /// the `{"token": ...}` JSON, registering and streaming the
                /// realtime client, applying the subscription list): the first
                /// status/headers win and the default bytes are appended, except
                /// in the record-auth terminal, which returns the stored
                /// response alone (`apis/record_helpers.go:72`).
                ///
                /// The stored response wins even when the handler then returns
                /// an error: once the slot has a value the API returns that
                /// response and ignores the error, matching Go where the bytes
                /// are already on the wire and `ErrorHandler` short-circuits on
                /// `Written()` (`tools/router/router.go:166`).
                pub fn set_response<R: std::any::Any + Send>(&mut self, response: R) {
                    self.response =
                        Some(std::sync::Arc::new(std::sync::Mutex::new(response)));
                }
            }
        )*
    };
}

/// Generates the PocketBase-style `e.App` accessor for event structs that
/// carry the `app: Option<AppHandle>` slot.
///
/// Every core event exposes the same `app()` getter, so a handler writes
/// `event.app()` instead of `event.app.clone().unwrap().upgrade()`. The field
/// stays public and `AppHandle::upgrade` stays public; the accessor is pure
/// convenience over the same weak handle.
///
/// The twelve record-auth events get this through
/// [`auth_request_event`](macro@auth_request_event), which expands the macro
/// for its own struct, so a new auth event inherits the accessor for free.
macro_rules! event_app_accessor {
    ($($event:ident),* $(,)?) => {
        $(
            impl $event {
                /// Returns the running app (PocketBase's `e.App`).
                ///
                /// `None` only when the event carries no handle or the app is
                /// already gone. The missing-handle case is the direct
                /// bootstrap one: an app built as a bare [`crate::App`] without
                /// a router has no composition root to call
                /// [`crate::App::install_self_handle`], so every event it fires
                /// reports `None` here (the field's own rustdoc states the same
                /// for `app`).
                ///
                /// # Examples
                ///
                /// A handler upgrades the handle and works with the app:
                ///
                /// ```text
                /// if let Some(app) = event.app() {
                ///     let settings = app.settings();
                /// }
                /// ```
                #[must_use]
                pub fn app(&self) -> Option<std::sync::Arc<crate::App>> {
                    self.app.as_ref()?.upgrade()
                }

                /// Returns the running app or an error, the `?`-friendly twin
                /// of [`Self::app`].
                ///
                /// The error is [`crate::Error::hook`] with a message naming
                /// this event, so a handler that treats a missing handle as a
                /// failure can write `let app = event.try_app()?;` instead of
                /// the three-line `let Some(..) else` skip.
                ///
                /// # Errors
                ///
                /// Returns an error when the event carries no handle (a bare
                /// [`crate::App`] construction, or a pre-router lifecycle
                /// window) or when the app was already dropped.
                pub fn try_app(&self) -> crate::Result<std::sync::Arc<crate::App>> {
                    self.app().ok_or_else(|| {
                        crate::Error::hook(concat!(
                            stringify!($event),
                            ": no app handle installed (pre-router lifecycle event or bare App construction), or the app was dropped"
                        ))
                    })
                }

                /// Like [`Self::app`], but panics instead of returning `None`.
                ///
                /// Use it on handler paths where the app is structurally
                /// present (record, file, auth, settings, mailer events fired
                /// by the router); keep [`Self::app`]/[`Self::try_app`] on the
                /// pre-router lifecycle events.
                ///
                /// # Panics
                ///
                /// Panics when the event carries no handle or the app was
                /// dropped; the message says which of the two happened.
                #[must_use]
                #[track_caller]
                pub fn app_required(&self) -> std::sync::Arc<crate::App> {
                    match &self.app {
                        Some(handle) => handle.upgrade().unwrap_or_else(|| {
                            panic!(concat!(
                                stringify!($event),
                                ": app handle points at an already dropped app"
                            ))
                        }),
                        None => panic!(concat!(
                            stringify!($event),
                            ": no app handle installed (pre-router lifecycle event or bare App construction)"
                        )),
                    }
                }
            }

            impl crate::hook_ctx::AppAccess for $event {
                fn app_value(&self) -> Option<std::sync::Arc<crate::App>> {
                    self.app()
                }
            }
        )*
    };
}

/// Generates the request-outcome accessor shared by every request-level event
/// that carries a response slot.
///
/// The event stores one signal, the response slot (PocketBase's `e.Written()`);
/// the other one, whether the handler reached `event.next()` (`e.Next()`), is
/// read from the chain cursor. `outcome()` takes the stored response out of the
/// opaque slot and derives the skip from `next_called`, packing both into a
/// [`HookOutcome`] that the API layer evaluates: response wins, then the
/// derived skip's empty `200`, then the default logic.
///
/// The response-wins precedence is a Ferrobase extension over PocketBase; the
/// skipped default (a handler that returns without `next()`) is PocketBase
/// parity. See [`HookResponse`] for the Go evidence.
macro_rules! request_outcome {
    ($($event:ident),* $(,)?) => {
        $(
            impl $event {
                /// Packs the handler's response override and the derived
                /// default-skip decision into a [`HookOutcome`].
                ///
                /// Takes the stored response out of the opaque slot, leaving it
                /// empty, exactly like [`ResponseSlot::take_response`].
                #[must_use]
                pub fn outcome(&mut self) -> HookOutcome {
                    // `next_called` is the only switch: PocketBase has no
                    // `skip_default` field. A handler that returns without
                    // calling `e.Next()` skips the default; one that calls it
                    // runs the default.
                    HookOutcome {
                        response: self.take_response(),
                        skip_default: !self.next_called,
                    }
                }
            }
        )*
    };
}

/// Generates the [`ChainEvent`] plumbing for the request events that carry a
/// chain cursor.
///
/// PocketBase embeds `hook.Event` in every event struct, which is where `next`
/// and `Next()` come from (`tools/hook/event.go:24`). Rust has no embedding, so
/// each request event declares the two fields (`next`, `next_called`) and this
/// macro writes the single impl that moves them; the cursor type itself lives
/// in [`crate::async_hooks`].
///
/// The set is the twelve record-auth events (through
/// [`auth_request_event!`](macro@auth_request_event)), the six request events
/// listed after it, `CollectionsImportRequestEvent`, the two record query
/// events ([`RecordQueryEvent`], [`RecordsListQueryEvent`]), and the lifecycle
/// events whose trigger owns the operation's remainder as its terminal default:
/// [`ModelEvent`], [`RecordEvent`], [`CollectionEvent`], [`MailerEvent`],
/// [`MailerRecordEvent`], [`FileEvent`], [`RealtimeConnectEvent`],
/// [`RealtimeSubscribeEvent`] and [`RealtimeMessageEvent`]. The
/// import event takes it because the import plan is its chain's terminal
/// default. The query events take it because the endpoint's SQL read is their
/// chain's terminal element. Error events never carry the cursor: they have no
/// default work to gate.
macro_rules! chain_event_impl {
    ($($event:ident),* $(,)?) => {
        $(
            impl ChainEvent for $event {
                fn set_next(&mut self, next: Option<NextFn<Self>>) {
                    self.next = next;
                }

                fn take_next(&mut self) -> Option<NextFn<Self>> {
                    self.next.take()
                }

                fn mark_next_called(&mut self) {
                    self.next_called = true;
                }

                fn next_called(&self) -> bool {
                    self.next_called
                }
            }
        )*
    };
}

// Every event struct below carries `app: Option<crate::AppHandle>` and gets the
// same accessor. The twelve record-auth events are generated by
// `auth_request_event!`, which invokes `event_app_accessor!` for its struct.
event_app_accessor!(
    SettingsEvent,
    BackupEvent,
    CollectionEvent,
    RecordEvent,
    RecordRequestEvent,
    ModelEvent,
    ModelErrorEvent,
    RecordErrorEvent,
    RecordEnrichEvent,
    RecordQueryEvent,
    RecordsListQueryEvent,
    MailerEvent,
    MailerRecordEvent,
    CollectionRequestEvent,
    CollectionsListRequestEvent,
    CollectionsImportRequestEvent,
    CollectionErrorEvent,
    BatchRequestEvent,
    SettingsListRequestEvent,
    SettingsUpdateRequestEvent,
    FileEvent,
    RealtimeConnectEvent,
    RealtimeSubscribeEvent,
    RealtimeMessageEvent,
);

/// Framework-neutral snapshot of the HTTP request that triggered a hook.
///
/// PocketBase's request events embed the `*router.Event`, so a handler can read
/// `e.Request` (method, URL, headers, cookies, remote address, body, multipart
/// files) and keep small values on the event store (`e.Set`/`e.Get`).
/// Ferrobase's core must not depend on an HTTP stack, so the API layer builds
/// this owned snapshot once per request and the request-level events carry it as
/// `Option<Arc<RequestContext>>` (see each event's `request` field and
/// `request()` accessor).
///
/// # Approximation: `e.Request` is a read-only snapshot
///
/// PocketBase handlers can read the live `*http.Request` at any point, including
/// a body that was not decoded yet, and `BindBody` can be called from the hook.
/// Ferrobase snapshots what the API layer already has when it builds the event:
///
/// * method, path, query, headers, cookies and the connection's remote IP are
///   always available;
/// * the body is captured when the handler read the bytes before the hook ran
///   (settings update, batch, OAuth2). The record create/update handlers parse
///   the body inside the chain's default element, so their request context
///   carries `body: None`; a handler cannot re-bind it;
/// * staged uploads are exposed for the endpoints that already parsed their
///   multipart form (batch).
///
/// The KV bag is interior-mutable so a handler can `set` a value on the shared
/// context and a later handler (or the API layer) can `get` it, matching
/// PocketBase's event store while the events themselves hold the context behind
/// an [`Arc`].
pub struct RequestContext {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    /// First value of every header, keyed by lowercased name (Go's
    /// `Header.Get` view, the shape most callers need).
    headers: BTreeMap<String, String>,
    /// Every value of every header, in submission order, keyed by lowercased
    /// name (Go's `http.Header`, `map[string][]string`).
    header_values: BTreeMap<String, Vec<String>>,
    cookies: BTreeMap<String, String>,
    remote_ip: Option<String>,
    body: Option<Vec<u8>>,
    uploads: Vec<UploadDescriptor>,
    store: Mutex<BTreeMap<String, Value>>,
}

impl Default for RequestContext {
    fn default() -> Self {
        Self {
            method: "GET".to_owned(),
            path: "/".to_owned(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            header_values: BTreeMap::new(),
            cookies: BTreeMap::new(),
            remote_ip: None,
            body: None,
            uploads: Vec::new(),
            store: Mutex::new(BTreeMap::new()),
        }
    }
}

impl Clone for RequestContext {
    fn clone(&self) -> Self {
        Self {
            method: self.method.clone(),
            path: self.path.clone(),
            query: self.query.clone(),
            headers: self.headers.clone(),
            header_values: self.header_values.clone(),
            cookies: self.cookies.clone(),
            remote_ip: self.remote_ip.clone(),
            body: self.body.clone(),
            uploads: self.uploads.clone(),
            store: Mutex::new(self.store().clone()),
        }
    }
}

impl std::fmt::Debug for RequestContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestContext")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("query", &self.query)
            .field("headers", &self.headers)
            .field("cookies", &self.cookies)
            .field("remote_ip", &self.remote_ip)
            .field("body_len", &self.body.as_ref().map(Vec::len))
            .field("uploads", &self.uploads)
            .field("store_keys", &self.store().keys().collect::<Vec<_>>())
            .finish()
    }
}

impl RequestContext {
    /// Builds a snapshot from the parts the API layer captured.
    ///
    /// `headers` is keyed by lowercased name (the API layer normalizes them);
    /// any key that is not lowercase is normalized here as well so
    /// [`RequestContext::header`] always works. Each name carries exactly one
    /// value; a transport that can deliver repeated header lines (a proxy
    /// appending a second `X-Forwarded-For`) uses
    /// [`RequestContext::new_with_header_values`] instead. `body` is the raw
    /// submitted bytes when the caller already read them.
    #[must_use]
    pub fn new(
        method: impl Into<String>,
        path: impl Into<String>,
        query: BTreeMap<String, String>,
        headers: BTreeMap<String, String>,
        cookies: BTreeMap<String, String>,
        remote_ip: Option<String>,
        body: Option<Vec<u8>>,
    ) -> Self {
        let header_values = headers
            .into_iter()
            .map(|(name, value)| (name, vec![value]))
            .collect();
        Self::new_with_header_values(method, path, query, header_values, cookies, remote_ip, body)
    }

    /// Builds a snapshot with every header line preserved.
    ///
    /// Go's `http.Header` is `map[string][]string`: repeating a header name is
    /// not merged, and `Header.Values(name)` returns every line in submission
    /// order. This constructor mirrors that shape so a hook (and
    /// [`RequestContext::real_ip`] in particular) can pick the same line
    /// PocketBase picks. `new` is the single-value convenience over it.
    ///
    /// `headers` is keyed by lowercased name; any key that is not lowercase is
    /// normalized here. The per-name order is preserved exactly as submitted.
    #[must_use]
    pub fn new_with_header_values(
        method: impl Into<String>,
        path: impl Into<String>,
        query: BTreeMap<String, String>,
        headers: BTreeMap<String, Vec<String>>,
        cookies: BTreeMap<String, String>,
        remote_ip: Option<String>,
        body: Option<Vec<u8>>,
    ) -> Self {
        let header_values: BTreeMap<String, Vec<String>> = headers
            .into_iter()
            .map(|(name, values)| (name.to_ascii_lowercase(), values))
            .collect();
        // The `Header.Get` view: the first line of every name.
        let headers = header_values
            .iter()
            .filter_map(|(name, values)| values.first().map(|value| (name.clone(), value.clone())))
            .collect();
        Self {
            method: method.into(),
            path: path.into(),
            query,
            headers,
            header_values,
            cookies,
            remote_ip,
            body,
            uploads: Vec::new(),
            store: Mutex::new(BTreeMap::new()),
        }
    }

    /// Attaches the raw request body bytes.
    #[must_use]
    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// The staged uploads submitted under the multipart field `field`
    /// (PocketBase's `e.FindUploadedFiles(field)`).
    ///
    /// Matching is by [`UploadDescriptor::field`], so every file of a multi-file
    /// field is returned in submission order and a descriptor whose field is
    /// unknown (`None`) never matches.
    ///
    /// # Approximation: missing field
    ///
    /// PocketBase returns `http.ErrMissingFile` when the request has no part
    /// under `field`; Ferrobase has no error channel here and returns an empty
    /// list instead.
    #[must_use]
    pub fn find_uploaded_files(&self, field: &str) -> Vec<&UploadDescriptor> {
        self.uploads
            .iter()
            .filter(|upload| upload.field.as_deref() == Some(field))
            .collect()
    }

    /// Attaches the staged uploads the request already parsed
    /// (PocketBase's `e.FindUploadedFiles`).
    #[must_use]
    pub fn with_uploads(mut self, uploads: Vec<UploadDescriptor>) -> Self {
        self.uploads = uploads;
        self
    }

    /// HTTP method (`GET`, `POST`, ...).
    #[must_use]
    pub fn method(&self) -> &str {
        &self.method
    }

    /// Request path, for example `/api/collections/posts/records`.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// First value of a query parameter.
    #[must_use]
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }

    /// Every captured query parameter (first value per name).
    #[must_use]
    pub fn query_params(&self) -> &BTreeMap<String, String> {
        &self.query
    }

    /// First header value, looked up case-insensitively (Go's `Header.Get`).
    ///
    /// A repeated header keeps every line in [`RequestContext::header_values`];
    /// this returns the first one, like Go's `Header.Get`.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// Every value of `name`, in submission order (Go's `Header.Values`).
    ///
    /// Repeating a header name is not merged: a proxy that appends a second
    /// `X-Forwarded-For` line produces two entries here, exactly like Go's
    /// `http.Header`. An absent header answers an empty slice.
    #[must_use]
    pub fn header_values(&self, name: &str) -> &[String] {
        self.header_values
            .get(&name.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }

    /// Every captured header (lowercased name, first value per name) — Go's
    /// `Header.Get` view.
    ///
    /// [`RequestContext::header_values`] exposes every repetition of a name for
    /// the walk PocketBase's `e.RealIP()` performs.
    #[must_use]
    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    /// Cookie value by name.
    #[must_use]
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.cookies.get(name).map(String::as_str)
    }

    /// Every captured cookie.
    #[must_use]
    pub fn cookies(&self) -> &BTreeMap<String, String> {
        &self.cookies
    }

    /// IP address of the connection that sent the request, when known
    /// (PocketBase's `e.RemoteIP()`).
    ///
    /// This is the TCP peer address the API layer read from
    /// `ConnectInfo<SocketAddr>`, rendered like Go's
    /// `netip.Addr.StringExpanded`: IPv4 stays dotted and IPv6 is expanded to
    /// all eight zero-padded groups (`2001:db8::1` becomes
    /// `2001:0db8:0000:0000:0000:0000:0000:0001`).
    ///
    /// Forwarded headers are deliberately **not** consulted; PocketBase's
    /// `e.RealIP()` is [`RequestContext::real_ip`], which honours
    /// `settings.trusted_proxy`.
    #[must_use]
    pub fn remote_ip(&self) -> Option<&str> {
        self.remote_ip.as_deref()
    }

    /// The "real" client IP resolved through the configured trusted proxy
    /// headers (PocketBase's `e.RealIP()`).
    ///
    /// Walked exactly like `core/event_request.go:41-75`:
    ///
    /// * `settings.trusted_proxy.headers` are tried in order;
    /// * every repetition of the header is read (`Header.Values`) and only the
    ///   **last** line is used — PocketBase assumes the nearest proxy appended
    ///   it; the other lines are ignored, not merged;
    /// * the last line is split on `,` and each entry is trimmed and parsed as
    ///   an IP address; entries that do not parse are skipped;
    /// * `use_leftmost_ip` picks the first parseable entry, otherwise the last
    ///   one;
    /// * the answer is rendered like Go's `netip.Addr.StringExpanded`, so a
    ///   forwarded IPv6 address is expanded to all eight zero-padded groups
    ///   (`2001:db8::1` becomes `2001:0db8:0000:0000:0000:0000:0000:0001`).
    ///
    /// When no header is configured no forwarded header is trusted at all, and
    /// when none of the configured headers yields an address the connection
    /// address from [`RequestContext::remote_ip`] is the fallback — `""` when
    /// even that is unknown, so a caller always gets a stable string. The
    /// connection address is already stored expanded (the API layer renders it
    /// from `ConnectInfo<SocketAddr>`), so it is returned verbatim.
    #[must_use]
    pub fn real_ip(&self, config: &crate::settings::TrustedProxyConfig) -> String {
        if !config.headers.is_empty() {
            for header in &config.headers {
                // Go reads `Header.Values(h)` and takes the last value: that is
                // the line the nearest trusted proxy appended. An empty line is
                // skipped without consulting the other repetitions.
                let Some(raw) = self.header_values(header).last() else {
                    continue;
                };
                if raw.is_empty() {
                    continue;
                }
                let candidates = raw.split(',').map(str::trim);
                let found = if config.use_leftmost_ip {
                    candidates.filter_map(parse_ip).next()
                } else {
                    candidates.rev().filter_map(parse_ip).next()
                };
                if let Some(ip) = found {
                    return string_expanded(ip);
                }
            }
        }
        self.remote_ip().unwrap_or_default().to_owned()
    }

    /// Raw submitted body bytes, when the API layer captured them.
    #[must_use]
    pub fn body_bytes(&self) -> Option<&[u8]> {
        self.body.as_deref()
    }

    /// Decodes the captured body as `T` (PocketBase's `e.BindBody`).
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::Hook`] when the request context has no body
    /// snapshot (the endpoint parsed it inside the default chain element) or
    /// when the bytes are not valid JSON for `T`. A hook that propagates it
    /// answers the stage's generic `400`, exactly like any other hook error.
    pub fn json<T: DeserializeOwned>(&self) -> crate::Result<T> {
        let body = self.body.as_deref().ok_or_else(|| {
            crate::Error::Hook("request body is not available for this event".to_owned())
        })?;
        serde_json::from_slice(body).map_err(|error| {
            crate::Error::Hook(format!("failed to bind the request body: {error}"))
        })
    }

    /// Every staged upload the request already parsed.
    #[must_use]
    pub fn uploads(&self) -> &[UploadDescriptor] {
        &self.uploads
    }

    /// Stores a value on the request-scoped event store (PocketBase's `e.Set`).
    ///
    /// The store is shared by every handler that observes this request and is
    /// interior-mutable, so `set` only needs `&self`.
    pub fn set(&self, key: impl Into<String>, value: Value) {
        self.store().insert(key.into(), value);
    }

    /// Reads a value from the request-scoped event store (PocketBase's
    /// `e.Get`), cloning it out.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Value> {
        self.store().get(key).cloned()
    }

    fn store(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Value>> {
        self.store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Parses one trusted-proxy candidate, like Go's `netip.ParseAddr`.
///
/// PocketBase validates every comma-separated entry with `netip.ParseAddr` and
/// skips the ones that fail (`core/event_request.go:31-60`).
fn parse_ip(raw: &str) -> Option<std::net::IpAddr> {
    raw.parse().ok()
}

/// Renders an address like Go's `netip.Addr.StringExpanded`.
///
/// IPv4 stays dotted; IPv6 (including an IPv4-mapped address) expands to all
/// eight zero-padded lowercase groups with no `::` compression, matching
/// `net/netip.Addr.StringExpanded` (`2001:db8::1` becomes
/// `2001:0db8:0000:0000:0000:0000:0000:0001`). PocketBase applies the same
/// rendering in `RequestEvent.RealIP` (`core/event_request.go:66`).
fn string_expanded(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(ipv4) => ipv4.to_string(),
        std::net::IpAddr::V6(ipv6) => {
            let segments = ipv6.segments();
            let mut rendered = String::with_capacity(39);
            for (index, segment) in segments.iter().enumerate() {
                if index > 0 {
                    rendered.push(':');
                }
                rendered.push_str(&format!("{segment:04x}"));
            }
            rendered
        }
    }
}

/// Generates the PocketBase-style `e.Request` accessors for request events.
///
/// Every request-level event carries `request: Option<Arc<RequestContext>>`
/// and exposes the same read accessor plus the same builder, so a handler can
/// write `event.request().and_then(|request| request.header("x-token"))`
/// without knowing which slot fired. The record-auth events are generated by
/// `auth_request_event!`, which invokes this macro for its struct.
macro_rules! event_request_accessor {
    ($($event:ty),* $(,)?) => {
        $(
            impl $event {
                /// The HTTP request that triggered this hook
                /// (PocketBase's `e.Request`).
                ///
                /// `None` when the event was built without an HTTP request (the
                /// Rust service path or a directly constructed event).
                #[must_use]
                pub fn request(&self) -> Option<&RequestContext> {
                    self.request.as_deref()
                }

                /// The client IP resolved through the configured trusted
                /// proxy headers (PocketBase's `RequestEvent.RealIP`).
                ///
                /// Reads `settings().trusted_proxy` through the event's app
                /// handle and asks the request snapshot, which walks the
                /// configured headers and falls back to
                /// [`RequestContext::remote_ip`]. `None` when the event has no
                /// HTTP request, no app handle (the direct bootstrap path), or
                /// the app is already gone.
                #[must_use]
                pub fn real_ip(&self) -> Option<String> {
                    let request = self.request.as_deref()?;
                    let app = self.app()?;
                    let settings = app.settings();
                    Some(request.real_ip(&settings.trusted_proxy))
                }

                /// Replaces the request body snapshot with `body`.
                ///
                /// The API layer calls this after it parses a JSON body, so a
                /// hook can read the submitted payload through
                /// `request().json::<T>()` even when the body was consumed by
                /// the extractor (PocketBase's `e.RequestInfo.Body`).
                pub fn set_request_body(&mut self, body: impl Into<Vec<u8>>) {
                    if let Some(request) = self.request.as_ref() {
                        self.request = Some(Arc::new(request.as_ref().clone().with_body(body)));
                    }
                }

                /// Attaches the framework-neutral HTTP request snapshot.
                ///
                /// The API layer builds one context per request and shares it
                /// through the returned [`Arc`]; `None` leaves the event without
                /// a request (the service path).
                #[must_use]
                pub fn with_request(mut self, request: Option<Arc<RequestContext>>) -> Self {
                    self.request = request;
                    self
                }
            }
        )*
    };
}

// Every request-level event below carries `request` and gets the same
// `request()`/`with_request()` pair. The twelve record-auth events are
// generated by `auth_request_event!`, which invokes this macro for its struct.
event_request_accessor!(
    RecordRequestEvent,
    RecordQueryEvent,
    RecordsListQueryEvent,
    CollectionRequestEvent,
    CollectionsListRequestEvent,
    CollectionsImportRequestEvent,
    BatchRequestEvent,
    SettingsListRequestEvent,
    SettingsUpdateRequestEvent,
    FileEvent,
    RealtimeConnectEvent,
    RealtimeSubscribeEvent,
    RealtimeMessageEvent,
);

/// What caused a settings reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsReloadSource {
    /// The initial settings load inside [`crate::App::bootstrap`].
    ///
    /// PocketBase's bootstrap calls `ReloadSettings`, which triggers
    /// `OnSettingsReload`, so Ferrobase fires the hook here too.
    Bootstrap,
    /// [`crate::App::reload_settings`] (for example after another process
    /// changed the `.notify` marker).
    Reload,
    /// [`crate::App::save_settings`] (a `PATCH /api/settings` request or a
    /// plugin save).
    Save,
}

/// Event fired after a new settings snapshot is published.
///
/// `old` is the snapshot that was active before the call; for bootstrap it is
/// the process default. `new` is the snapshot now returned by
/// [`crate::App::settings`].
#[derive(Debug, Clone)]
pub struct SettingsEvent {
    /// Snapshot in use before this reload.
    pub old: SharedSettings,
    /// Snapshot published by this reload.
    pub new: SharedSettings,
    /// What triggered the reload.
    pub source: SettingsReloadSource,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl SettingsEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(old: SharedSettings, new: SharedSettings, source: SettingsReloadSource) -> Self {
        Self {
            old,
            new,
            source,
            app: None,
            at: Utc::now(),
        }
    }
}

/// The backup operation an event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackupAction {
    /// A backup archive was created.
    Create,
    /// A backup archive was restored.
    Restore,
}

/// Event fired around a backup archive creation or restore.
///
/// `name` is the archive key (the file name stored by the backups filesystem),
/// which is the same value PocketBase exposes as `BackupEvent.Name`.
///
/// `exclude` is PocketBase's `BackupEvent.Exclude`: the root `pb_data` entries
/// the archive must skip. It is pre-filled with PocketBase's defaults
/// ([`BackupEvent::default_create_excludes`] for a create,
/// [`BackupEvent::default_restore_excludes`] for a restore) before the hook
/// runs, a handler may append its own entries (`e.Exclude = append(...)`, for
/// example the PITR extension's directories), and the archive/restore then uses
/// the resulting list.
#[derive(Debug, Clone)]
pub struct BackupEvent {
    /// Archive key, for example `pb_backup_acme_20260101000000.zip`.
    pub name: String,
    /// Whether the archive was created or restored.
    pub action: BackupAction,
    /// Root `pb_data` entries to exclude from the archive/restore
    /// (PocketBase's `e.Exclude`).
    pub exclude: Vec<String>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl BackupEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(name: impl Into<String>, action: BackupAction) -> Self {
        let exclude = match action {
            BackupAction::Create => Self::default_create_excludes(),
            BackupAction::Restore => Self::default_restore_excludes(),
        };
        Self {
            name: name.into(),
            action,
            exclude,
            app: None,
            at: Utc::now(),
        }
    }

    /// PocketBase's default `e.Exclude` for a backup create
    /// (`core/backup_create.go:82-88`).
    #[must_use]
    pub fn default_create_excludes() -> Vec<String> {
        ferrobase_jobs::backup::CREATE_EXCLUDES
            .iter()
            .map(|name| (*name).to_string())
            .collect()
    }

    /// PocketBase's default `e.Exclude` for a backup restore
    /// (`core/backup_restore.go:63`).
    #[must_use]
    pub fn default_restore_excludes() -> Vec<String> {
        ferrobase_jobs::backup::RESTORE_EXCLUDES
            .iter()
            .map(|name| (*name).to_string())
            .collect()
    }

    /// Adds one root entry to the exclusion list (PocketBase's
    /// `e.Exclude = append(e.Exclude, name)`).
    pub fn exclude_entry(&mut self, name: impl Into<String>) {
        self.exclude.push(name.into());
    }
}

/// The collection lifecycle action an event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CollectionAction {
    /// A new collection was persisted.
    Create,
    /// An existing collection was persisted.
    Update,
    /// A collection (and its table) was deleted.
    Delete,
}

/// Event fired at a collection model stage (validate / create / update /
/// delete / execute / after-success).
///
/// PocketBase's `core.CollectionEvent`: the collection hooks are proxies of the
/// model hooks, so the same payload is reused at each stage and `action` tells
/// the handler which one fired. The collection is mutable: a handler's change
/// is synced back into the model and reaches the write.
///
/// The event carries the PocketBase chain cursor (see [`ChainEvent`]); the
/// collection lifecycle triggers in this wave stay observe-only, so
/// `event.next().await` is a no-op there and the cursor exists for the model
/// pipeline that nests them.
#[derive(Clone)]
pub struct CollectionEvent {
    /// The collection at this stage. For a delete this is the collection about
    /// to be removed; for after-success it is the committed value.
    pub collection: Collection,
    /// The completed action.
    pub action: CollectionAction,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the model-save chain and consumed by [`ChainEvent::next`];
    /// `None` outside a chain trigger, where `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl CollectionEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(collection: Collection, action: CollectionAction) -> Self {
        Self {
            collection,
            action,
            app: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }
}

impl std::fmt::Debug for CollectionEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CollectionEvent")
            .field("collection", &self.collection)
            .field("action", &self.action)
            .field("app", &self.app)
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// The record lifecycle action an event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordAction {
    /// A record was created.
    Create,
    /// An existing record was updated.
    Update,
    /// A record was deleted.
    Delete,
}

/// Event fired around a record create/update/delete through the shared record
/// pipeline (HTTP record endpoints, internal writes and the Rust record service
/// `RecordService`).
///
/// The same payload is used for the before hook and the after-success hook;
/// the slot that ran identifies the phase. `record` is the submitted record for
/// the before hook and the hydrated stored record (including `expand`) for the
/// success hook.
///
/// The event carries the PocketBase chain cursor (see [`ChainEvent`]). The
/// record lifecycle triggers are owned by the API record pipeline, which still
/// triggers them observe-only in this wave; the cursor is shared with the
/// collection-backed model pipeline so both model families have the same shape.
#[derive(Clone)]
pub struct RecordEvent {
    /// The record the operation is about.
    pub record: Record,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata. For HTTP requests it is built from the request method,
    /// context, headers and submitted body; the service path has no HTTP
    /// request, so it uses the default context (PocketBase's
    /// `@request.context = default`).
    pub context: RecordRequestContext,
    /// The lifecycle action.
    pub action: RecordAction,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by a chain trigger and consumed by [`ChainEvent::next`]; `None`
    /// outside a chain trigger, where `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
    /// The stored row before this write (PocketBase's `e.Record.Original()`).
    ///
    /// Populated by the record pipeline for update/delete success events; a
    /// create has no previous row and some paths (an internal save that never
    /// loaded one) have no snapshot, so [`RecordEvent::original_str`] and
    /// [`RecordEvent::original_json`] return `None` there.
    ///
    /// This is **not** [`RecordEvent::record`]`.original()`: a success event's
    /// record is rebuilt from the written row, so its own snapshot holds the
    /// new values. PocketBase's `Original()` spelling on a success event is
    /// this accessor (or [`RecordEvent::original_str`] /
    /// [`RecordEvent::original_json`]).
    original: Option<Record>,
}

impl RecordEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        record: Record,
        actor: Option<Actor>,
        context: RecordRequestContext,
        action: RecordAction,
    ) -> Self {
        Self {
            record,
            actor,
            context,
            action,
            app: None,
            next: None,
            next_called: false,
            at: Utc::now(),
            original: None,
        }
    }

    /// Attaches the pre-write row (PocketBase's `Record.originalData`).
    ///
    /// The record pipeline calls this on update/delete success events; a manual
    /// caller may use it to reproduce the same view.
    pub fn set_original(&mut self, record: Record) {
        self.original = Some(record);
    }

    /// The stored row before this write, or `None` on create/no snapshot.
    ///
    /// On a success event use this, not `event.record.original()`: the event
    /// record was rebuilt from the written row and its snapshot is the new
    /// state (see the field docs).
    #[must_use]
    pub fn original(&self) -> Option<&Record> {
        self.original.as_ref()
    }

    /// One field of the pre-write row, or `None` when there is no snapshot.
    ///
    /// Missing fields read as the empty string, like PocketBase's
    /// `e.Record.Original().GetString(name)`.
    #[must_use]
    pub fn original_str(&self, field: &str) -> Option<String> {
        self.original.as_ref().map(|record| record.get_str(field))
    }

    /// The full pre-write row as JSON, or `None` when there is no snapshot.
    #[must_use]
    pub fn original_json(&self) -> Option<Value> {
        self.original.as_ref().map(Record::json)
    }
}

impl std::fmt::Debug for RecordEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordEvent")
            .field("record", &self.record)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("action", &self.action)
            .field("app", &self.app)
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .field("original", &self.original)
            .finish()
    }
}

/// Event fired around an API record request, before the handler runs its
/// body parsing / query / row load.
///
/// This is PocketBase's API-layer request hook family
/// (`OnRecordCreateRequest`, `OnRecordUpdateRequest`, `OnRecordDeleteRequest`,
/// `OnRecordsListRequest`, `OnRecordViewRequest`), distinct from the model
/// lifecycle events ([`RecordEvent`] / [`RecordErrorEvent`]) that fire inside
/// the shared record pipeline. The slot that fired identifies the operation.
///
/// `record` is `None` for a list request and for a create request (no row
/// exists yet); for update/delete/view it carries the target id when the path
/// was already parsed. `collection` is the resolved collection the request
/// addressed and `context` is built from the HTTP request metadata. A handler
/// error aborts the request before any body is parsed, query executed or row
/// loaded; the API maps it to PocketBase's generic `400` envelope.
///
/// # Approximation: `e.Written()`
///
/// A handler may answer the request itself instead of letting the default
/// logic run: [`RecordRequestEvent::set_response`] stores an `axum` response in
/// the opaque [`HookResponse`] slot and the API returns it, skipping body
/// parsing, the query/row load and the write. Only request hooks with a default
/// response expose the slot; see [`HookResponse`].
#[derive(Clone)]
pub struct RecordRequestEvent {
    /// The resolved collection the request addressed.
    pub collection: Collection,
    /// Known target record, or `None` when no row is identified yet.
    pub record: Option<Record>,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (method, context, headers, submitted body).
    pub context: RecordRequestContext,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`RecordRequestEvent::request`]; [`RequestContext`] exposes the method, path, query,
    /// headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote (PocketBase's `e.Written()` approximation).
    ///
    /// `None` means no handler wrote a response and the API runs its default
    /// logic. Handlers fill it through [`RecordRequestEvent::set_response`]; the
    /// API layer takes it through [`ResponseSlot::take_response`]. See
    /// [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by [`crate::async_hooks::AsyncHook::trigger_chain`] and consumed by
    /// [`ChainEvent::next`]; `None` outside a chain trigger, where
    /// `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    ///
    /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
    /// handler let the chain proceed.
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RecordRequestEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        collection: Collection,
        record: Option<Record>,
        actor: Option<Actor>,
        context: RecordRequestContext,
    ) -> Self {
        Self {
            collection,
            record,
            actor,
            context,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Stores the API response this request should return.
    ///
    /// # Approximation: `e.Written()`
    ///
    /// PocketBase's `e.JSON`/`e.String` write the HTTP response in place; a
    /// Ferrobase core event cannot hold one, so it holds it opaquely. After the
    /// handler chain returns, the API downcasts the slot to
    /// `axum::response::Response` and returns it instead of running the default
    /// logic. Only request/auth hooks that have a default response expose this
    /// slot.
    pub fn set_response<R: std::any::Any + Send>(&mut self, response: R) {
        self.response = Some(std::sync::Arc::new(std::sync::Mutex::new(response)));
    }

    /// Takes the response a handler stored, leaving the slot empty.
    pub fn take_response(&mut self) -> Option<HookResponse> {
        self.response.take()
    }
}

response_slot_impl!(RecordRequestEvent);

impl std::fmt::Debug for RecordRequestEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordRequestEvent")
            .field("collection", &self.collection)
            .field("record", &self.record)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// The model lifecycle action a model event refers to.
///
/// PocketBase's `ModelEvent` has no action field (the hook slot identifies the
/// phase); Ferrobase keeps the action explicit so the shared
/// [`crate::AppHooks::on_model_validate`] slot can distinguish a create from an
/// update or delete without inspecting the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelAction {
    /// A model was created.
    Create,
    /// An existing model was updated.
    Update,
    /// A model was deleted.
    Delete,
}

impl From<RecordAction> for ModelAction {
    fn from(action: RecordAction) -> Self {
        match action {
            RecordAction::Create => Self::Create,
            RecordAction::Update => Self::Update,
            RecordAction::Delete => Self::Delete,
        }
    }
}

/// The model a model lifecycle hook observes.
///
/// Ferrobase has no reflection-based `core.Model`, so this public enum names the
/// concrete model values that can flow through a save pipeline. Records and
/// collections are wired through their save/delete pipelines; request activity
/// logs use [`ModelValue::Other`] (table `_logs`); other arbitrary tables are
/// addressed by physical name and can opt into the same lifecycle through
/// [`crate::App::write_other_model`].
///
/// The `Collection` variant is large, but boxing it would make the public
/// payload surprising for a short-lived event value; the enum is moved into one
/// hook call at a time.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum ModelValue {
    /// A record from the shared record pipeline.
    Record(Record),
    /// A collection model.
    Collection(Collection),
    /// Any other table row, addressed by physical table name.
    Other {
        /// Physical table name.
        table: String,
        /// Row values as stored/submitted JSON.
        value: serde_json::Value,
    },
}

impl ModelValue {
    /// Returns the physical table name of the model.
    ///
    /// This is also the tag used by [`crate::AsyncHook::trigger_tagged`], so
    /// `bind_tagged("posts", ..)` observes the `posts` record/collection.
    #[must_use]
    pub fn table_name(&self) -> &str {
        match self {
            Self::Record(record) => record.collection().table_name(),
            Self::Collection(collection) => collection.table_name(),
            Self::Other { table, .. } => table,
        }
    }

    /// Returns the model primary key when the model exposes one.
    #[must_use]
    pub fn model_id(&self) -> &str {
        match self {
            Self::Record(record) => record.id(),
            Self::Collection(collection) => &collection.id,
            Self::Other { value, .. } => value
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        }
    }

    /// Returns the record value when this is a [`ModelValue::Record`].
    #[must_use]
    pub fn as_record(&self) -> Option<&Record> {
        match self {
            Self::Record(record) => Some(record),
            _ => None,
        }
    }

    /// Returns the collection value when this is a [`ModelValue::Collection`].
    #[must_use]
    pub fn as_collection(&self) -> Option<&Collection> {
        match self {
            Self::Collection(collection) => Some(collection),
            _ => None,
        }
    }
}

/// Event fired around a model create/update/delete.
///
/// This is Ferrobase's counterpart of PocketBase's `core.ModelEvent`
/// (`AppHooks::OnModelValidate`/`OnModelCreate`/`OnModelCreateExecute`/...).
/// The slot that fired identifies the stage; [`ModelEvent::action`] identifies
/// the operation.
///
/// The payload is the model view only (no actor or request context): model
/// hooks live below the API record hooks, exactly like PocketBase's
/// `core.Model` layer, and the [`ModelEvent::model`] value carries the data a
/// handler needs. Before/validate/execute events carry the submitted model;
/// the after-success event carries the stored model.
///
/// The event carries the PocketBase chain cursor (see [`ChainEvent`]). For a
/// collection-backed model the create/update/delete slot is the chain's root:
/// its terminal default owns the rest of the operation (validation, execute,
/// SQL and the after-success slots), so a handler that returns without
/// `event.next()` saves nothing.
#[derive(Clone)]
pub struct ModelEvent {
    /// The model the operation is about.
    pub model: ModelValue,
    /// The lifecycle action.
    pub action: ModelAction,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the model-save chain and consumed by [`ChainEvent::next`];
    /// `None` outside a chain trigger, where `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl ModelEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(model: ModelValue, action: ModelAction) -> Self {
        Self {
            model,
            action,
            app: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Returns the model's physical table name (the hook tag).
    #[must_use]
    pub fn table_name(&self) -> &str {
        self.model.table_name()
    }
}

impl std::fmt::Debug for ModelEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelEvent")
            .field("model", &self.model)
            .field("action", &self.action)
            .field("app", &self.app)
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired after a model save/delete failed.
///
/// This is Ferrobase's counterpart of PocketBase's `core.ModelErrorEvent`
/// (`OnModelAfterCreateError`/`OnModelAfterUpdateError`/
/// `OnModelAfterDeleteError`). `error` is the already-prepared API error
/// message and `raw` the original driver text when the database rejected the
/// write; the model is the value the pipeline attempted to write (for an
/// update this includes the submitted patch, not the stored row).
#[derive(Debug, Clone)]
pub struct ModelErrorEvent {
    /// The model that could not be written/deleted.
    pub model: ModelValue,
    /// The lifecycle action that failed.
    pub action: ModelAction,
    /// Human readable error message, matching the API envelope message.
    pub error: String,
    /// Original driver error text when the failure came from the database.
    ///
    /// PocketBase assigns the raw Go `error` to `event.Error`, so a handler can
    /// read the SQLite message (`UNIQUE constraint failed: ...`). Ferrobase keeps
    /// the pipeline's prepared envelope in [`Self::error`] and adds the driver
    /// text here (Go's `saveErr` approximation); `None` for a hook abort, a
    /// validation failure or any error without a driver layer.
    pub raw: Option<String>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl ModelErrorEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(model: ModelValue, action: ModelAction, error: impl Into<String>) -> Self {
        Self {
            model,
            action,
            error: error.into(),
            raw: None,
            app: None,
            at: Utc::now(),
        }
    }

    /// Attaches the original driver error text (see [`Self::raw`]).
    #[must_use]
    pub fn with_raw(mut self, raw: impl Into<String>) -> Self {
        self.raw = Some(raw.into());
        self
    }

    /// Returns the model's physical table name (the hook tag).
    #[must_use]
    pub fn table_name(&self) -> &str {
        self.model.table_name()
    }
}

/// Event fired after a record save/delete failed.
///
/// `error` is the already-prepared API error message and `raw` the original
/// driver text when the database rejected the write. The record is the value
/// the pipeline attempted to write (for an update this includes the submitted
/// patch, not the stored row).
#[derive(Debug, Clone)]
pub struct RecordErrorEvent {
    /// The record that could not be written.
    pub record: Record,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// The lifecycle action that failed.
    pub action: RecordAction,
    /// Human readable error message, matching the API envelope message.
    pub error: String,
    /// Original driver error text when the failure came from the database.
    ///
    /// See [`ModelErrorEvent::raw`]: PocketBase exposes the raw `error` on the
    /// event (`event.Error = err`), so the SQLite text (`UNIQUE constraint
    /// failed: ...`) stays observable next to the pipeline message.
    pub raw: Option<String>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RecordErrorEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        record: Record,
        actor: Option<Actor>,
        context: RecordRequestContext,
        action: RecordAction,
        error: impl Into<String>,
    ) -> Self {
        Self {
            record,
            actor,
            context,
            action,
            error: error.into(),
            raw: None,
            app: None,
            at: Utc::now(),
        }
    }

    /// Attaches the original driver error text (see [`Self::raw`]).
    #[must_use]
    pub fn with_raw(mut self, raw: impl Into<String>) -> Self {
        self.raw = Some(raw.into());
        self
    }
}

/// Event fired before a record is serialized into an API response.
///
/// Ferrobase's counterpart of PocketBase's `OnRecordEnrich`
/// (`core.RecordEnrichEvent`). It fires after the record was hydrated and
/// expanded and immediately before the response body is built, for list, view,
/// create and update responses. Mutations made by a handler are visible in the
/// response only: the record is not persisted again (PocketBase's documented
/// enrich semantics).
#[derive(Debug, Clone)]
pub struct RecordEnrichEvent {
    /// The record about to be serialized. Handlers may mutate it.
    pub record: Record,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RecordEnrichEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(record: Record, actor: Option<Actor>, context: RecordRequestContext) -> Self {
        Self {
            record,
            actor,
            context,
            app: None,
            at: Utc::now(),
        }
    }
}

/// Event fired after a single-record query was built and before it runs.
///
/// Ferrobase's counterpart of PocketBase's `OnRecordViewQuery`,
/// `OnRecordUpdateQuery` and `OnRecordDeleteQuery` (`core.RecordQueryEvent`).
/// The slot that fired identifies the operation, so the shared payload needs no
/// action field.
///
/// The event carries the **real** [`SelectQuery`] the endpoint is about to
/// execute ([`RecordQueryEvent::query`]) and the owned field resolver it built
/// ([`RecordQueryEvent::resolver`]) — PocketBase's live `e.Query` and
/// `e.Query.Resolver()`. A handler may append conditions, re-order or change
/// `LIMIT`/`OFFSET`; after the handler chain the endpoint takes the query back.
/// When the handler changed it, that query is executed as-is; when it did not,
/// the endpoint replays its default statement (the same rule-scoped point read,
/// byte for byte). Either way a query that matches no row follows the normal
/// `404` path of the operation. The collection's view/update/delete rule is part of
/// the query the endpoint builds, so a handler cannot escape it by rewriting
/// the handle. Flow data still travels through the public
/// [`RecordQueryEvent::extra`] map (Go's `Extra`).
///
/// The event is not `Clone`: the built query is a one-shot handle the endpoint
/// must take back.
///
/// # Legacy condition/sort accessors
///
/// [`RecordQueryEvent::and_where`]/[`RecordQueryEvent::or_where`] and
/// [`RecordQueryEvent::set_sort`] predate the query handle and keep working:
/// the condition is always AND-ed into the query the endpoint executes, while
/// the legacy sort only applies when the handler did not mutate the handle.
/// Once the handle changes it owns the statement's ordering and paging
/// (`ORDER BY`/`LIMIT`/`OFFSET`); the condition still narrows it. New handlers
/// should mutate [`RecordQueryEvent::query_mut`] instead.
pub struct RecordQueryEvent {
    /// Collection the query targets.
    pub collection: Collection,
    /// The record the query is expected to address, when already loaded.
    pub record: Option<Record>,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`RecordQueryEvent::request`]; [`RequestContext`] exposes the method, path, query,
    /// headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Flow-specific extra data (PocketBase's `RecordQueryEvent.Extra`).
    pub extra: Map<String, Value>,
    /// The point-read query the endpoint built and is about to execute
    /// (PocketBase's `e.Query`).
    query: Option<SelectQuery>,
    /// Owned field resolver backing [`RecordQueryEvent::resolver`]
    /// (PocketBase's `e.Query.Resolver()`).
    resolver: Option<OwnedRecordFilterResolver>,
    /// Combined `AndWhere`/`OrWhere` condition; `None` while no handler added
    /// one. Handlers append through the methods so the expression order is the
    /// `AndWhere`/`OrWhere` call order.
    expression: Option<RawExpr>,
    /// Handler-set sort (PocketBase's `SelectQuery.OrderBy`), `None` while the
    /// handler did not change the query's ordering.
    sort: Option<String>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the record query chain trigger and consumed by
    /// [`ChainEvent::next`]. PocketBase triggers the query hooks **before** its
    /// own point read (`apis/record_crud.go:208`/`:480`), so the endpoint's read
    /// is the chain's terminal element: a handler that calls
    /// `event.next().await` lets it run, one that returns without it skips the
    /// read. `None` outside a chain trigger, where `next()` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    ///
    /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
    /// handler let the default read run.
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RecordQueryEvent {
    /// Builds an event without a query or condition, taking the timestamp now.
    #[must_use]
    pub fn new(
        collection: Collection,
        record: Option<Record>,
        actor: Option<Actor>,
        context: RecordRequestContext,
    ) -> Self {
        Self {
            collection,
            record,
            actor,
            context,
            request: None,
            extra: Map::new(),
            query: None,
            resolver: None,
            expression: None,
            sort: None,
            app: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Returns the point-read query the endpoint built (PocketBase's `e.Query`).
    ///
    /// After the hook chain the endpoint executes this handle only when a
    /// handler changed it (a mutated `WHERE` decides which row the operation
    /// addresses, and a query that matches no row follows the normal `404`);
    /// an untouched handle makes the endpoint replay its default statement,
    /// which is the same rule-scoped point read. `None` when the event was built
    /// without a query (a unit-test event or a non-record trigger).
    #[must_use]
    pub fn query(&self) -> Option<&SelectQuery> {
        self.query.as_ref()
    }

    /// Mutable access to the point-read query (PocketBase's `e.Query`).
    ///
    /// Appending `AND` conditions, re-ordering or changing `LIMIT`/`OFFSET`
    /// changes the row the operation addresses. The collection's
    /// view/update/delete rule is already part of the built query, so the handle
    /// cannot be used to escape it. This is the preferred way to influence the
    /// point read; [`RecordQueryEvent::and_where`] and
    /// [`RecordQueryEvent::set_sort`] remain available for handlers written
    /// against the previous approximation.
    ///
    /// The returned handle is the event's own [`SelectQuery`], so the builder's
    /// borrowing variants chain on it exactly like PocketBase's
    /// pointer-returning methods:
    /// `event.query_mut().expect(..).and_where_mut(expr).limit_mut(1);`.
    /// [`RecordQueryEvent::take_query`] moves the handle out instead.
    pub fn query_mut(&mut self) -> Option<&mut SelectQuery> {
        self.query.as_mut()
    }

    /// Takes the query out of the event, leaving `None`.
    ///
    /// The endpoint uses this after the hook chain to execute the handle the
    /// handler may have mutated.
    pub fn take_query(&mut self) -> Option<SelectQuery> {
        self.query.take()
    }

    /// Installs the point-read query the endpoint built for this request.
    ///
    /// The API layer calls this right before triggering the hook; it is public
    /// so a Rust caller that drives the trigger point itself can supply its own
    /// handle.
    pub fn set_query(&mut self, query: SelectQuery) {
        self.query = Some(query);
    }

    /// Returns the owned field resolver for this point read (PocketBase's
    /// `e.Query.Resolver()`).
    ///
    /// The returned type exposes PocketBase's method names:
    /// [`OwnedRecordFilterResolver::resolve`] returns a
    /// [`ferrobase_schema::ResolveResult`] (identifier, relation joins and bind
    /// parameters), and [`OwnedRecordFilterResolver::field`] registers a
    /// handler-provided column. The `filter::Resolver` trait methods
    /// (`resolve_macro`, and `resolve` through
    /// [`RecordQueryEvent::resolver_mut`]) remain the alias for the same
    /// resolution: [`OwnedRecordFilterResolver::resolve_field`] is the
    /// renderer-shaped form of [`OwnedRecordFilterResolver::resolve`].
    #[must_use]
    pub fn resolver(&self) -> Option<&OwnedRecordFilterResolver> {
        self.resolver.as_ref()
    }

    /// Mutable field resolver, usable from a handler.
    ///
    /// This is the trait-object form the handler calls (`resolve`,
    /// `resolve_macro`); values returned by it can be appended to the query
    /// through [`RecordQueryEvent::query_mut`]. It sees the columns registered
    /// through [`OwnedRecordFilterResolver::field`]. `None` when the event was
    /// built without a resolver.
    pub fn resolver_mut(&mut self) -> Option<&mut dyn ferrobase_filter::Resolver> {
        self.resolver
            .as_mut()
            .map(|resolver| resolver as &mut dyn ferrobase_filter::Resolver)
    }

    /// Installs the owned resolver the endpoint built for this request.
    ///
    /// The API layer calls this right before triggering the hook.
    pub fn set_resolver(&mut self, resolver: OwnedRecordFilterResolver) {
        self.resolver = Some(resolver);
    }

    /// Appends `expression` with `AND` (PocketBase's `AndWhere`).
    ///
    /// Chainable: returns the event so a PocketBase-style handler port keeps
    /// reading like Go, `event.and_where(expr).set_sort("-created");`.
    ///
    /// # Prefer [`RecordQueryEvent::query_mut`]
    ///
    /// The query handle is the endpoint's real statement; this accessor is the
    /// legacy facet and is AND-ed into the returned query after the hook. It
    /// stays without a `#[deprecated]` attribute so existing handlers keep
    /// compiling warning-free.
    pub fn and_where(&mut self, expression: RawExpr) -> &mut Self {
        self.expression = Some(combine(self.expression.take(), expression, "AND"));
        self
    }

    /// Appends `expression` with `OR` (PocketBase's `OrWhere`).
    ///
    /// Chainable like [`RecordQueryEvent::and_where`].
    ///
    /// # Prefer [`RecordQueryEvent::query_mut`]
    ///
    /// See [`RecordQueryEvent::and_where`] for the legacy/query-handle
    /// relationship.
    pub fn or_where(&mut self, expression: RawExpr) -> &mut Self {
        self.expression = Some(combine(self.expression.take(), expression, "OR"));
        self
    }

    /// Returns the combined condition, or `None` when no handler added one.
    #[must_use]
    pub fn condition(&self) -> Option<&RawExpr> {
        self.expression.as_ref()
    }

    /// Replaces the ordering the statement renders (PocketBase's
    /// `SelectQuery.OrderBy`).
    ///
    /// Chainable, so a PocketBase-style port keeps its call order:
    /// `event.and_where(expr).set_sort("-created");`.
    ///
    /// # Prefer [`RecordQueryEvent::query_mut`]
    ///
    /// The value uses PocketBase's `?sort=` syntax (`-created,title`,
    /// `@random`, `@rowid`). An empty string clears the ordering, which makes
    /// the statement fall back to SQLite's natural row order; not calling this
    /// leaves the point read's ordering alone. The sort only applies when the
    /// handler did not mutate the query handle: the live handle wins.
    pub fn set_sort(&mut self, sort: impl Into<String>) -> &mut Self {
        self.sort = Some(sort.into());
        self
    }

    /// Returns the handler-set sort, or `None` when the handler did not change
    /// the ordering.
    #[must_use]
    pub fn sort(&self) -> Option<&str> {
        self.sort.as_deref()
    }
}

impl std::fmt::Debug for RecordQueryEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordQueryEvent")
            .field("collection", &self.collection)
            .field("record", &self.record)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("extra", &self.extra)
            .field("query", &self.query)
            .field("resolver", &self.resolver)
            .field("expression", &self.expression)
            .field("sort", &self.sort)
            .field("app", &self.app)
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// PocketBase's initial search page (`search.NewProvider`,
/// `tools/search/provider.go:93`).
///
/// [`RecordsListQueryEvent::page`] reports it while the event has no page set.
pub const DEFAULT_PAGE: u32 = 1;
/// PocketBase's `search.DefaultPerPage` (`tools/search/provider.go:19`).
///
/// [`RecordsListQueryEvent::per_page`] reports it when no page size was set, and
/// the list endpoint clamps a requested `perPage <= 0` to it.
pub const DEFAULT_PER_PAGE: u32 = 30;
/// PocketBase's `search.MaxPerPage` (`tools/search/provider.go:28`).
///
/// The list endpoint never executes a page larger than this: a `perPage` above
/// the limit (from `?perPage=` or [`RecordsListQueryEvent::set_per_page`]) is
/// clamped to it right before the statement runs.
pub const MAX_PER_PAGE: u32 = 1000;

/// Event fired after the records-list query (page and count) was built and
/// before it runs.
///
/// Ferrobase's counterpart of PocketBase's `OnRecordsListQuery`
/// (`core.RecordsListEvent`). The event carries the **real** [`SelectQuery`] the
/// endpoint is about to execute in [`RecordsListQueryEvent::query`], so a
/// handler can inspect it, append conditions, re-order and change
/// `LIMIT`/`OFFSET`. After the handler chain the endpoint takes the query back,
/// runs [`SelectQuery::to_sql`] for the page and
/// [`SelectQuery::to_count_sql`] for `totalItems`, so narrowing the `WHERE`
/// narrows the page and the total together.
///
/// [`RecordsListQueryEvent::resolver`] exposes the same owned field resolver
/// the endpoint used, so an added condition can reference dotted relation paths
/// (`author.name`) and request macros (`@request.auth.id`) with the same joins
/// and bind order as the rest of the list request.
///
/// The event is not `Clone`: the built query is a one-shot handle that the
/// endpoint must take back.
///
/// # Paging (`e.Page()` / `e.PerPage()`)
///
/// [`RecordsListQueryEvent::page`]/[`RecordsListQueryEvent::per_page`] are
/// PocketBase's raw `search.Provider` values and
/// [`RecordsListQueryEvent::skip_total`] is its `skipTotal` — the exact values
/// `e.Page()`/`e.PerPage()`/`e.SkipTotal()` report before `Exec` runs. The
/// provider parses `?page=`/`?perPage=` with `strconv.Atoi` and stores the
/// result as-is (`tools/search/provider.go:137-151`: "Normalization on the
/// `page` value is done during `Exec()`"), so `?page=0` is visible to handlers
/// as `0` and `?perPage=5000` as `5000`.
///
/// The list endpoint converts them into the executed statement's
/// `LIMIT`/`OFFSET` exactly like `search.Provider.Exec`
/// (`tools/search/provider.go:297-350`):
///
/// - `per_page <= 0` → `DefaultPerPage` (30), `per_page > MaxPerPage` →
///   `MaxPerPage` (1000);
/// - `page <= 0` → 1;
/// - `LIMIT = per_page`, `OFFSET = per_page * (page - 1)`;
/// - the response's `page`/`perPage` are those normalized values and
///   `totalPages = ceil(totalItems / perPage)`; with `skipTotal` both totals
///   stay at PocketBase's `-1` sentinel.
///
/// A handler that returns without changing anything therefore keeps the
/// request's own `?page`/`?perPage`; a handler that calls
/// [`RecordsListQueryEvent::set_page`]/[`RecordsListQueryEvent::set_per_page`]
/// replaces them (even when it also appends a condition), and the replacement is
/// normalized by the endpoint exactly like `Exec` normalizes the provider.
///
/// # Query-handle precedence
///
/// The query handle is the endpoint's real statement, so a handler may still
/// write the window itself with
/// [`RecordsListQueryEvent::query_mut`] (`limit(..)`/`offset(..)`). When it
/// changes the handle's `LIMIT`/`OFFSET`, the handle wins over
/// `page`/`per_page`: the endpoint executes the window exactly as written and
/// reports the `page`/`perPage` that window encodes. That direct mutation is a
/// Ferrobase extension (PocketBase's event does not expose the query's paging),
/// so the portable form is the `page`/`per_page` provider view.
///
/// # Legacy condition/sort accessors
///
/// [`RecordsListQueryEvent::and_where`]/[`RecordsListQueryEvent::or_where`] and
/// [`RecordsListQueryEvent::set_sort`] predate the query handle and keep
/// working: the condition is always AND-ed into the query the endpoint
/// executes, while the legacy sort only applies when the handler did not mutate
/// the handle. Once the handle changes it owns the ordering (`ORDER BY`); the
/// paging follows the rules above, and the condition still narrows it. New
/// handlers should mutate [`RecordsListQueryEvent::query_mut`] instead.
pub struct RecordsListQueryEvent {
    /// Collection the list query targets.
    pub collection: Collection,
    /// Always `None` for a list query; present so the payload matches
    /// [`RecordQueryEvent`].
    pub record: Option<Record>,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`RecordsListQueryEvent::request`]; [`RequestContext`] exposes the method, path, query,
    /// headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Flow-specific extra data (PocketBase's `RecordsListEvent.Extra`).
    pub extra: Map<String, Value>,
    /// The page/count query the endpoint built and is about to execute
    /// (PocketBase's `e.Query`).
    query: Option<SelectQuery>,
    /// Owned field resolver backing [`RecordsListQueryEvent::resolver`]
    /// (PocketBase's `e.Query.Resolver()`).
    resolver: Option<OwnedRecordFilterResolver>,
    /// Combined `AndWhere`/`OrWhere` condition (see
    /// [`RecordsListQueryEvent::and_where`]).
    expression: Option<RawExpr>,
    /// Handler-set sort (PocketBase's `SelectQuery.OrderBy`), `None` while the
    /// handler did not change the list's ordering.
    sort: Option<String>,
    /// Requested page (PocketBase's `search.Provider.page`).
    ///
    /// This is the provider's **raw** value, exactly what `e.Page()` returns in
    /// Go: `?page=0` is `Some(0)`, `?page=-3` is `Some(-3)` and `?perPage`
    /// above `MaxPerPage` is kept as requested. `search.Provider` only
    /// normalizes these values when the query runs (`Exec`), which happens
    /// *after* the hook (`apis/record_crud.go:88-100`).
    ///
    /// `None` means the request did not provide the parameter at all;
    /// [`RecordsListQueryEvent::page`] then reports `search.NewProvider`'s
    /// default [`DEFAULT_PAGE`] (1).
    page: Option<i64>,
    /// Requested page size (PocketBase's `search.Provider.perPage`).
    ///
    /// Raw like [`RecordsListQueryEvent::page`]: `?perPage=0` is `Some(0)` and
    /// `?perPage=5000` is `Some(5000)`; the list endpoint clamps it to
    /// [`MAX_PER_PAGE`] when the statement runs. `None` means the request did
    /// not provide it and [`RecordsListQueryEvent::per_page`] reports
    /// [`DEFAULT_PER_PAGE`] (30).
    per_page: Option<i64>,
    /// Whether the total count is skipped (PocketBase's `SkipTotal`).
    skip_total: bool,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the list query chain trigger and consumed by
    /// [`ChainEvent::next`]. PocketBase triggers `OnRecordsListQuery` before
    /// `searchProvider.Exec` (`apis/record_crud.go:95`), so the page/count read
    /// is the chain's terminal element: a handler that calls
    /// `event.next().await` lets it run, one that returns without it skips both
    /// statements. `None` outside a chain trigger, where `next()` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    ///
    /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
    /// handler let the default read run.
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RecordsListQueryEvent {
    /// Builds an event without a condition or query, taking the timestamp now.
    ///
    /// `page`/`per_page` are the **raw** values `search.Provider.Parse` read
    /// from `?page=`/`?perPage=` (`strconv.Atoi`, no normalization): `None`
    /// only when the request did not send the parameter, in which case the
    /// provider default ([`DEFAULT_PAGE`] / [`DEFAULT_PER_PAGE`]) applies.
    #[must_use]
    pub fn new(
        collection: Collection,
        record: Option<Record>,
        actor: Option<Actor>,
        context: RecordRequestContext,
        page: Option<i64>,
        per_page: Option<i64>,
        skip_total: bool,
    ) -> Self {
        Self {
            collection,
            record,
            actor,
            context,
            request: None,
            extra: Map::new(),
            query: None,
            resolver: None,
            expression: None,
            sort: None,
            page,
            per_page,
            skip_total,
            app: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Returns the page/count query the list endpoint built (PocketBase's
    /// `e.Query`).
    ///
    /// The endpoint executes this handle after the hook chain, so every
    /// mutation made through [`RecordsListQueryEvent::query_mut`] reaches both
    /// the page rows and the total count. `None` when the event was built
    /// without a query (a unit-test event or a non-list trigger).
    #[must_use]
    pub fn query(&self) -> Option<&SelectQuery> {
        self.query.as_ref()
    }

    /// Mutable access to the page/count query (PocketBase's `e.Query`).
    ///
    /// Appending `AND` conditions or re-ordering changes the rows and
    /// `totalItems`; changing `LIMIT`/`OFFSET` also writes the page window, and
    /// that direct write takes precedence over
    /// [`RecordsListQueryEvent::page`]/[`RecordsListQueryEvent::per_page`]: the
    /// endpoint executes the window as set on the handle and reports the
    /// `perPage`/`page` it encodes. Without such a change the endpoint derives
    /// `LIMIT`/`OFFSET` from the provider view exactly like
    /// `search.Provider.Exec`. This is the preferred way to influence the list
    /// query; [`RecordsListQueryEvent::and_where`] and
    /// [`RecordsListQueryEvent::set_sort`] remain available for handlers
    /// written against the previous approximation.
    ///
    /// The returned handle is the event's own [`SelectQuery`], so the builder's
    /// borrowing variants chain on it exactly like PocketBase's
    /// pointer-returning methods:
    /// `event.query_mut().expect(..).and_where_mut(expr).limit_mut(10);`.
    /// [`RecordsListQueryEvent::take_query`] moves the handle out instead.
    pub fn query_mut(&mut self) -> Option<&mut SelectQuery> {
        self.query.as_mut()
    }

    /// Takes the query out of the event, leaving `None`.
    ///
    /// The list endpoint uses this after the hook chain to execute the handle
    /// the handler may have mutated.
    pub fn take_query(&mut self) -> Option<SelectQuery> {
        self.query.take()
    }

    /// Installs the query the endpoint built for this request.
    ///
    /// The API layer calls this right before triggering the hook; it is public
    /// so a Rust caller that drives the trigger point itself can supply its own
    /// handle.
    pub fn set_query(&mut self, query: SelectQuery) {
        self.query = Some(query);
    }

    /// Returns the owned field resolver for this list query (PocketBase's
    /// `e.Query.Resolver()`).
    ///
    /// The returned type exposes PocketBase's method names:
    /// [`OwnedRecordFilterResolver::resolve`] returns a
    /// [`ferrobase_schema::ResolveResult`] (identifier, relation joins and bind
    /// parameters), and [`OwnedRecordFilterResolver::field`] registers a
    /// handler-provided column. The `filter::Resolver` trait methods
    /// (`resolve_macro`, and `resolve` through
    /// [`RecordsListQueryEvent::resolver_mut`]) remain the alias for the same
    /// resolution: [`OwnedRecordFilterResolver::resolve_field`] is the
    /// renderer-shaped form of [`OwnedRecordFilterResolver::resolve`].
    #[must_use]
    pub fn resolver(&self) -> Option<&OwnedRecordFilterResolver> {
        self.resolver.as_ref()
    }

    /// Mutable field resolver, usable from a handler.
    ///
    /// This is the trait-object form the handler calls (`resolve`,
    /// `resolve_macro`); values returned by it can be appended to the query
    /// through [`RecordsListQueryEvent::query_mut`]. It sees the columns
    /// registered through [`OwnedRecordFilterResolver::field`]. `None` when the
    /// event was built without a resolver.
    pub fn resolver_mut(&mut self) -> Option<&mut dyn ferrobase_filter::Resolver> {
        self.resolver
            .as_mut()
            .map(|resolver| resolver as &mut dyn ferrobase_filter::Resolver)
    }

    /// Installs the owned resolver the endpoint built for this request.
    ///
    /// The API layer calls this right before triggering the hook.
    pub fn set_resolver(&mut self, resolver: OwnedRecordFilterResolver) {
        self.resolver = Some(resolver);
    }

    /// Appends `expression` with `AND` (PocketBase's `AndWhere`).
    ///
    /// Chainable: returns the event so a PocketBase-style handler port keeps
    /// reading like Go, `event.and_where(expr).set_page(2);`.
    ///
    /// # Prefer [`RecordsListQueryEvent::query_mut`]
    ///
    /// The query handle is the endpoint's real statement; this accessor is the
    /// legacy facet and is AND-ed into the returned query after the hook. It
    /// stays without a `#[deprecated]` attribute so existing handlers keep
    /// compiling warning-free.
    pub fn and_where(&mut self, expression: RawExpr) -> &mut Self {
        self.expression = Some(combine(self.expression.take(), expression, "AND"));
        self
    }

    /// Appends `expression` with `OR` (PocketBase's `OrWhere`).
    ///
    /// Chainable like [`RecordsListQueryEvent::and_where`].
    ///
    /// # Prefer [`RecordsListQueryEvent::query_mut`]
    ///
    /// See [`RecordsListQueryEvent::and_where`] for the legacy/query-handle
    /// relationship.
    pub fn or_where(&mut self, expression: RawExpr) -> &mut Self {
        self.expression = Some(combine(self.expression.take(), expression, "OR"));
        self
    }

    /// Returns the combined condition, or `None` when no handler added one.
    #[must_use]
    pub fn condition(&self) -> Option<&RawExpr> {
        self.expression.as_ref()
    }

    /// Returns the raw requested page (PocketBase's `e.Page()` →
    /// `search.Provider.CurrentPage()`).
    ///
    /// This is the provider's value *before* `search.Provider.Exec`
    /// normalization, exactly like Go: a request with `?page=0` reports `0`, one
    /// with `?page=-3` reports `-3`, and only the endpoint's execution turns
    /// those into page 1 (and into the response's `page`). When the request did
    /// not send the parameter, the provider default [`DEFAULT_PAGE`] (1) is
    /// reported.
    ///
    /// The value is the provider view the endpoint converts into the executed
    /// `LIMIT`/`OFFSET` (with the normalization above), unless the handler
    /// changed the query handle's `LIMIT`/`OFFSET` directly (see the type-level
    /// "Query-handle precedence" note). The setter is
    /// [`RecordsListQueryEvent::set_page`] (Go's `SetPage`); it is chainable.
    #[must_use]
    pub fn page(&self) -> i64 {
        self.page.unwrap_or(i64::from(DEFAULT_PAGE))
    }

    /// Replaces the requested page (PocketBase's `SetPage`).
    ///
    /// Chainable: returns the event, matching PocketBase's
    /// `func (e *RecordsListQueryEvent) SetPage(page int) *RecordsListQueryEvent`.
    /// Note the Rust name is the setter-only `set_page`: the raw provider view
    /// is the [`RecordsListQueryEvent::page`] getter (Go's `e.Page()`), and Rust
    /// cannot overload one method name by arity.
    ///
    /// Like Go's `search.Provider.Page`, this stores the value **as given**;
    /// normalization (`page <= 0` → 1) happens when the endpoint executes the
    /// statement, so a handler can observe `set_page(0)` as `0` and the response
    /// still reports page 1. The same value is used as the response's `page`
    /// once normalized. A handler that writes the handle's own
    /// `LIMIT`/`OFFSET` takes precedence over this setter.
    pub fn set_page(&mut self, page: i64) -> &mut Self {
        self.page = Some(page);
        self
    }

    /// Returns the raw requested page size (PocketBase's `e.PerPage()` →
    /// `search.Provider.CurrentPerPage()`).
    ///
    /// Raw like [`RecordsListQueryEvent::page`]: `?perPage=0` reports `0` and
    /// `?perPage=5000` reports `5000`; the endpoint clamps the value to
    /// [`MAX_PER_PAGE`] (1000) and falls back to [`DEFAULT_PER_PAGE`] (30) only
    /// when the statement runs. When the request did not send the parameter, 30
    /// is reported. The setter is
    /// [`RecordsListQueryEvent::set_per_page`] (Go's `SetPerPage`).
    #[must_use]
    pub fn per_page(&self) -> i64 {
        self.per_page.unwrap_or(i64::from(DEFAULT_PER_PAGE))
    }

    /// Replaces the requested page size (PocketBase's `SetPerPage`).
    ///
    /// Chainable like [`RecordsListQueryEvent::set_page`]; the raw provider view
    /// is the [`RecordsListQueryEvent::per_page`] getter (Go's `e.PerPage()`),
    /// and Rust cannot overload one method name by arity.
    ///
    /// Like Go's `search.Provider.PerPage`, the value is stored raw; the
    /// endpoint normalizes it when the query runs (`perPage <= 0` → 30,
    /// `perPage > 1000` → 1000) and reports that normalized value as the
    /// response's `perPage`. A handler that writes the handle's own
    /// `LIMIT`/`OFFSET` takes precedence over this setter.
    pub fn set_per_page(&mut self, per_page: i64) -> &mut Self {
        self.per_page = Some(per_page);
        self
    }

    /// Returns whether the total count is skipped (PocketBase's
    /// `e.SkipTotal()` → `search.Provider.CurrentSkipTotal()`).
    ///
    /// With `true` the list endpoint executes only the page statement and
    /// answers PocketBase's `-1` sentinel for `totalItems`/`totalPages`.
    #[must_use]
    pub fn skip_total(&self) -> bool {
        self.skip_total
    }

    /// Replaces the skip-total flag (PocketBase's `SetSkipTotal`).
    ///
    /// Chainable, matching PocketBase's
    /// `func (e *RecordsListQueryEvent) SetSkipTotal(bool) *RecordsListQueryEvent`:
    /// `event.and_where(expr).set_skip_total(true);`. The endpoint reads it when
    /// the chain reaches the read, so a handler may turn the count on or off
    /// even after appending conditions.
    pub fn set_skip_total(&mut self, skip_total: bool) -> &mut Self {
        self.skip_total = skip_total;
        self
    }

    /// Replaces the ordering the list statement renders (PocketBase's
    /// `SelectQuery.OrderBy`).
    ///
    /// Chainable like the other PocketBase-style builders.
    ///
    /// # Prefer [`RecordsListQueryEvent::query_mut`]
    ///
    /// The value uses PocketBase's `?sort=` syntax (`-created,title`,
    /// `@random`, `@rowid`); dotted relation paths append the resolver joins
    /// they need. An empty string clears the request's ordering, which makes
    /// the statement fall back to SQLite's natural row order; not calling this
    /// leaves the request's sort in place. When a handler also mutates the
    /// query handle, the handle's ordering wins.
    pub fn set_sort(&mut self, sort: impl Into<String>) -> &mut Self {
        self.sort = Some(sort.into());
        self
    }

    /// Returns the handler-set sort, or `None` when the handler did not change
    /// the ordering.
    #[must_use]
    pub fn sort(&self) -> Option<&str> {
        self.sort.as_deref()
    }
}

impl std::fmt::Debug for RecordsListQueryEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordsListQueryEvent")
            .field("collection", &self.collection)
            .field("record", &self.record)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("extra", &self.extra)
            .field("query", &self.query)
            .field("resolver", &self.resolver)
            .field("expression", &self.expression)
            .field("sort", &self.sort)
            .field("page", &self.page)
            .field("per_page", &self.per_page)
            .field("skip_total", &self.skip_total)
            .field("app", &self.app)
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Combines an optional existing condition with `expression` using `operator`.
///
/// `ferrobase_dbx`'s [`ferrobase_dbx::And`]/[`ferrobase_dbx::Or`] combinators
/// own boxed expressions that render to numbered placeholders, so an
/// already-built [`RawExpr`] cannot be nested into them without rebasing.
/// Concatenating the two fragments in parentheses keeps the anonymous `?`
/// order the raw execution path expects.
fn combine(previous: Option<RawExpr>, expression: RawExpr, operator: &str) -> RawExpr {
    let Some(previous) = previous else {
        return expression;
    };
    let mut params = previous.params().to_vec();
    params.extend(expression.params().iter().cloned());
    RawExpr::new(
        format!("({} {operator} {})", previous.sql(), expression.sql()),
        params,
    )
}

/// Event fired right before an outgoing mail message is handed to the
/// configured transport.
///
/// Mirrors PocketBase's `OnMailerSend` (`core/base.go:NewMailClient`): the
/// handler sees the fully rendered message and may replace it. The value left
/// in [`MailerEvent::message`] is the one the transport sends. Returning an
/// error aborts the send, and the error is returned to the caller (an auth
/// mail then follows its normal failure path; the settings test endpoint maps
/// it to PocketBase's `Failed to send the test email. Raw error: ...`
/// envelope).
///
/// # `e.Next()` and `skip_send`
///
/// PocketBase's `OnMailerSend` is a middleware-style hook: a handler that does
/// not call `e.Next()` takes over the default action (the transport send).
/// The event is a real chain: [`crate::App::send_mail`] passes the actual
/// transport send as the terminal default, so a handler that returns without
/// `event.next()` sends nothing. [`MailerEvent::skip_send`] keeps working as
/// the pre-chain approximation: a handler that sets it — with or without
/// `next()` — suppresses the transport even when the chain reaches the
/// default.
#[derive(Clone)]
pub struct MailerEvent {
    /// Message about to be sent. Handlers may replace it.
    pub message: Message,
    /// `true` when a handler already performed the send, so the default
    /// transport call is skipped (the pre-chain approximation of PocketBase's
    /// `e.Next()`; see the type-level note).
    ///
    /// Only the default send is affected: the hook chain still runs in the same
    /// order, a handler error still aborts the send, and the default `false`
    /// preserves the existing behaviour exactly.
    pub skip_send: bool,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the mailer chain and consumed by [`ChainEvent::next`]; `None`
    /// outside a chain trigger, where `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl MailerEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(message: Message) -> Self {
        Self {
            message,
            skip_send: false,
            app: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }
}

impl std::fmt::Debug for MailerEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailerEvent")
            .field("message", &self.message)
            .field("skip_send", &self.skip_send)
            .field("app", &self.app)
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// The record mail flow a [`MailerRecordEvent`] belongs to.
///
/// PocketBase declares five separate `OnMailerRecord*Send` hooks; Ferrobase
/// keeps one payload and this enum identifies which of them fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MailerRecordFlow {
    /// `OnMailerRecordPasswordResetSend`
    /// (`POST /api/collections/{collection}/request-password-reset`).
    PasswordReset,
    /// `OnMailerRecordVerificationSend`
    /// (`POST /api/collections/{collection}/request-verification`).
    Verification,
    /// `OnMailerRecordEmailChangeSend`
    /// (`POST /api/collections/{collection}/request-email-change`).
    EmailChange,
    /// `OnMailerRecordOTPSend`
    /// (`POST /api/collections/{collection}/request-otp`).
    Otp,
    /// `OnMailerRecordAuthAlertSend` (the alert mailed after a successful
    /// password auth from a new device/location).
    AuthAlert,
}

/// Event fired after a record mail was rendered and before it reaches the
/// configured transport.
///
/// Ferrobase's counterpart of PocketBase's five `OnMailerRecord*Send` hooks
/// (`core.MailerRecordEvent`). The tag is the record's collection name, so
/// `bind_tagged("users", ..)` only observes that collection's mails.
///
/// [`MailerRecordEvent::message`] and [`MailerRecordEvent::meta`] are mutable;
/// the values left in them are what the transport sends and what the template
/// sees. A handler error aborts the send and propagates to the caller (the auth
/// handler then follows its normal mail-failure path). This flow-specific hook
/// runs before the generic [`crate::AppHooks::on_mailer_send`] slot.
///
/// # `e.Next()` and `skip_send`
///
/// PocketBase's five `OnMailerRecord*Send` hooks are middleware-style: a
/// handler that does not call `e.Next()` replaces the default action (the
/// transport send) instead of extending it. The event is a real chain: the
/// record-mail funnel passes the default send as the terminal default, so a
/// handler that returns without `event.next()` sends nothing.
/// [`MailerRecordEvent::skip_send`] keeps working as the pre-chain
/// approximation — a handler that sets it (with or without `next()`) makes the
/// funnel return success without calling [`crate::App::send_mail`], so neither
/// the generic hook nor the transport runs.
#[derive(Clone)]
pub struct MailerRecordEvent {
    /// Which mail flow produced the message.
    pub flow: MailerRecordFlow,
    /// Rendered message about to be sent. Handlers may replace it.
    pub message: Message,
    /// `true` when a handler already performed the send, so the default send is
    /// skipped (the pre-chain approximation of PocketBase's `e.Next()`; see the
    /// type-level note).
    ///
    /// The caller still reports success: the handler is treated as having
    /// handled the mail. A handler error still aborts the send, and the default
    /// `false` preserves the existing behaviour exactly.
    pub skip_send: bool,
    /// The auth record the mail is about.
    pub record: Record,
    /// Flow-specific template data (PocketBase's `MailerRecordEvent.Meta`).
    pub meta: Map<String, Value>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the record-mail flow chain and consumed by
    /// [`ChainEvent::next`]; `None` outside a chain trigger, where
    /// `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl MailerRecordEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        flow: MailerRecordFlow,
        message: Message,
        record: Record,
        meta: Map<String, Value>,
    ) -> Self {
        Self {
            flow,
            message,
            skip_send: false,
            record,
            meta,
            app: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }
}

impl std::fmt::Debug for MailerRecordEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailerRecordEvent")
            .field("flow", &self.flow)
            .field("message", &self.message)
            .field("skip_send", &self.skip_send)
            .field("record", &self.record)
            .field("meta", &self.meta)
            .field("app", &self.app)
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired at the start of a collection API request, after binding and
/// before the write/response.
///
/// PocketBase's `OnCollection{View,Create,Update,Delete}Request` family
/// (`core.CollectionRequestEvent`). The slot that fired
/// identifies the operation. `collection` is the bound model for create/update,
/// the resolved collection for view/delete, and `None` only when the request
/// carries no model yet (e.g. a create whose body failed to bind, which aborts
/// before the hook). The hook is untagged (PocketBase declares these request
/// hooks as plain hooks), so it observes every collection.
///
/// A handler may replace [`CollectionRequestEvent::collection`]; the handler
/// then operates on the replacement (it reaches validation and the write for
/// create/update, and the delete target for delete). A handler error aborts the
/// request and the API maps it to PocketBase's generic `400` envelope.
///
/// # Approximation: `e.Written()`
///
/// A handler may answer the request itself: [`CollectionRequestEvent::set_response`]
/// stores an `axum` response in the opaque [`HookResponse`] slot and the API
/// returns it, skipping bind/save/delete and the default serialization. See
/// [`HookResponse`].
#[derive(Clone)]
pub struct CollectionRequestEvent {
    /// The addressed collection, or `None` for a create request.
    pub collection: Option<Collection>,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`CollectionRequestEvent::request`]; [`RequestContext`] exposes the method, path, query,
    /// headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote (PocketBase's `e.Written()` approximation).
    ///
    /// `None` means no handler wrote a response and the API runs its default
    /// logic. See [`CollectionRequestEvent::set_response`] and [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by [`crate::async_hooks::AsyncHook::trigger_chain`] and consumed by
    /// [`ChainEvent::next`]; `None` outside a chain trigger, where
    /// `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    ///
    /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
    /// handler let the chain proceed.
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl CollectionRequestEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        collection: Option<Collection>,
        actor: Option<Actor>,
        context: RecordRequestContext,
    ) -> Self {
        Self {
            collection,
            actor,
            context,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Stores the API response this request should return.
    ///
    /// # Approximation: `e.Written()`
    ///
    /// PocketBase's `e.JSON`/`e.String` write the HTTP response in place; a
    /// Ferrobase core event cannot hold one, so it holds it opaquely. After the
    /// handler chain returns, the API downcasts the slot to
    /// `axum::response::Response` and returns it instead of running the default
    /// logic (bind, validate, save or delete). Only request/auth hooks that
    /// have a default response expose this slot.
    pub fn set_response<R: std::any::Any + Send>(&mut self, response: R) {
        self.response = Some(std::sync::Arc::new(std::sync::Mutex::new(response)));
    }

    /// Takes the response a handler stored, leaving the slot empty.
    pub fn take_response(&mut self) -> Option<HookResponse> {
        self.response.take()
    }
}

response_slot_impl!(CollectionRequestEvent);

impl std::fmt::Debug for CollectionRequestEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CollectionRequestEvent")
            .field("collection", &self.collection)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired at the start of `GET /api/collections`.
///
/// Ferrobase's counterpart of PocketBase's `OnCollectionsListRequest`
/// (`core.CollectionsListRequestEvent`). The hook is untagged (PocketBase
/// declares it as a plain hook): it observes every list request regardless of
/// the collections involved. A handler error aborts the request before any row
/// is loaded, and the API maps it to PocketBase's `400` collections envelope.
///
/// The event carries the page that is about to be serialized: a handler may
/// replace [`CollectionsListRequestEvent::collections`] (the replacement is
/// what the response returns) and adjust the pagination fields (PocketBase's
/// `Collections` and `Result`).
///
/// # Approximation: `e.Written()`
///
/// A handler may answer the list request itself:
/// [`CollectionsListRequestEvent::set_response`] stores an `axum` response in
/// the opaque [`HookResponse`] slot and the API returns it instead of
/// serializing the (possibly edited) page. See [`HookResponse`].
#[derive(Clone)]
pub struct CollectionsListRequestEvent {
    /// Collections about to be returned. Handlers may replace the list.
    pub collections: Vec<Collection>,
    /// 1-based page number of the result (PocketBase's `Result.Page`).
    pub page: i64,
    /// Page size (PocketBase's `Result.PerPage`).
    pub per_page: i64,
    /// Total number of matching collections (PocketBase's
    /// `Result.TotalItems`).
    pub total_items: i64,
    /// Total number of pages (PocketBase's `Result.TotalPages`).
    pub total_pages: i64,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`CollectionsListRequestEvent::request`]; [`RequestContext`] exposes the method, path, query,
    /// headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote (PocketBase's `e.Written()` approximation).
    ///
    /// `None` means no handler wrote a response and the API serializes the
    /// page. See [`CollectionsListRequestEvent::set_response`] and
    /// [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by [`crate::async_hooks::AsyncHook::trigger_chain`] and consumed by
    /// [`ChainEvent::next`]; `None` outside a chain trigger, where
    /// `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    ///
    /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
    /// handler let the chain proceed.
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl CollectionsListRequestEvent {
    /// Builds an event with an empty result page, taking the timestamp now.
    #[must_use]
    pub fn new(actor: Option<Actor>, context: RecordRequestContext) -> Self {
        Self {
            collections: Vec::new(),
            page: 0,
            per_page: 0,
            total_items: 0,
            total_pages: 0,
            actor,
            context,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Stores the API response this request should return.
    ///
    /// # Approximation: `e.Written()`
    ///
    /// PocketBase's `e.JSON`/`e.String` write the HTTP response in place; a
    /// Ferrobase core event cannot hold one, so it holds it opaquely. After the
    /// handler chain returns, the API downcasts the slot to
    /// `axum::response::Response` and returns it instead of serializing the
    /// page. Only request/auth hooks that have a default response expose this
    /// slot.
    pub fn set_response<R: std::any::Any + Send>(&mut self, response: R) {
        self.response = Some(std::sync::Arc::new(std::sync::Mutex::new(response)));
    }

    /// Takes the response a handler stored, leaving the slot empty.
    pub fn take_response(&mut self) -> Option<HookResponse> {
        self.response.take()
    }
}

response_slot_impl!(CollectionsListRequestEvent);

impl std::fmt::Debug for CollectionsListRequestEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CollectionsListRequestEvent")
            .field("collections", &self.collections)
            .field("page", &self.page)
            .field("per_page", &self.per_page)
            .field("total_items", &self.total_items)
            .field("total_pages", &self.total_pages)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired at the start of `PUT /api/collections/import`, before the
/// submitted collections are applied.
///
/// Ferrobase's counterpart of PocketBase's `OnCollectionsImportRequest`
/// (`core.CollectionsImportRequestEvent`). The hook is untagged. Both fields are
/// mutable: a handler may replace [`CollectionsImportRequestEvent::collections`]
/// (the replacement is what gets imported) and
/// [`CollectionsImportRequestEvent::delete_missing`] (PocketBase's
/// `DeleteMissing`). A handler error aborts the import before anything is
/// written, and the API maps it to the collections error envelope.
///
/// # Approximation: `e.Written()`
///
/// A handler may answer the import request itself:
/// [`CollectionsImportRequestEvent::set_response`] stores an `axum` response in
/// the opaque [`HookResponse`] slot and the API returns it instead of planning
/// and applying the import (nothing is written). See [`HookResponse`].
#[derive(Clone)]
pub struct CollectionsImportRequestEvent {
    /// Collections about to be imported. Handlers may replace the list.
    pub collections: Vec<Collection>,
    /// Whether collections missing from the payload are deleted
    /// (PocketBase's `DeleteMissing`).
    pub delete_missing: bool,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`CollectionsImportRequestEvent::request`]; [`RequestContext`] exposes the method, path, query,
    /// headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote (PocketBase's `e.Written()` approximation).
    ///
    /// `None` means no handler wrote a response and the API plans and applies
    /// the import. See [`CollectionsImportRequestEvent::set_response`] and
    /// [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by [`crate::async_hooks::AsyncHook::trigger_chain`] and consumed by
    /// [`ChainEvent::next`]; `None` outside a chain trigger, where
    /// `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    ///
    /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
    /// handler let the chain proceed.
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl CollectionsImportRequestEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        collections: Vec<Collection>,
        delete_missing: bool,
        actor: Option<Actor>,
        context: RecordRequestContext,
    ) -> Self {
        Self {
            collections,
            delete_missing,
            actor,
            context,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Stores the API response this import request should return.
    ///
    /// # Approximation: `e.Written()`
    ///
    /// PocketBase's `e.JSON`/`e.String` write the HTTP response in place; a
    /// Ferrobase core event cannot hold one, so it holds it opaquely. After the
    /// handler chain returns, the API downcasts the slot to
    /// `axum::response::Response` and returns it instead of planning and
    /// applying the import, so nothing is written. Only request/auth hooks that
    /// have a default response expose this slot.
    pub fn set_response<R: std::any::Any + Send>(&mut self, response: R) {
        self.response = Some(std::sync::Arc::new(std::sync::Mutex::new(response)));
    }

    /// Takes the response a handler stored, leaving the slot empty.
    pub fn take_response(&mut self) -> Option<HookResponse> {
        self.response.take()
    }
}

response_slot_impl!(CollectionsImportRequestEvent);

impl std::fmt::Debug for CollectionsImportRequestEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CollectionsImportRequestEvent")
            .field("collections", &self.collections)
            .field("delete_missing", &self.delete_missing)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired after a collection write failed, before the error is returned.
///
/// Ferrobase's counterpart of PocketBase's
/// `OnCollectionAfter{Create,Update,Delete}Error` family
/// (`core.CollectionErrorEvent`). [`CollectionErrorEvent::action`] identifies
/// the failed operation and [`CollectionErrorEvent::message`] is the
/// already-prepared API error message. The hook is tagged by collection name.
/// Handler errors are logged only and never mask the original failure.
#[derive(Debug, Clone)]
pub struct CollectionErrorEvent {
    /// The collection the failed operation addressed.
    pub collection: Collection,
    /// The action that failed.
    pub action: CollectionAction,
    /// Human readable error message, matching the API envelope message.
    pub message: String,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl CollectionErrorEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        collection: Collection,
        action: CollectionAction,
        message: impl Into<String>,
    ) -> Self {
        Self {
            collection,
            action,
            message: message.into(),
            app: None,
            at: Utc::now(),
        }
    }
}

/// The record-auth flow a typed auth request event belongs to.
///
/// PocketBase declares one request event struct per hook, and Ferrobase does
/// the same: [`RecordAuthRequestEvent`] belongs to [`AuthFlow::Auth`],
/// [`RecordAuthWithPasswordRequestEvent`] to [`AuthFlow::WithPassword`], and so
/// on. The enum is the documentation index for the field/flow matrix below.
///
/// # Field/flow matrix
///
/// Every event struct carries the union field set of the twelve hooks; only the
/// fields listed for its flow are honored, the rest stay `None` (or the default
/// [`Value::Null`] for `meta`). Every listed field is **mutable** and the
/// handler reads the value back after the hook chain, like PocketBase's
/// per-flow structs.
///
/// | Flow | Event | Honored fields |
/// |---|---|---|
/// | [`AuthFlow::Auth`] | [`RecordAuthRequestEvent`] | `record`, `token` (the signed token), `meta`, `actor` |
/// | [`AuthFlow::WithPassword`] | [`RecordAuthWithPasswordRequestEvent`] | `password`, `record` (set once resolved); `identity`/`identity_field` are informational — PocketBase never re-resolves them after the hook |
/// | [`AuthFlow::WithOtp`] | [`RecordAuthWithOtpRequestEvent`] | `otp` (the `_otps` record), `record` (set once resolved) |
/// | [`AuthFlow::WithOAuth2`] | [`RecordAuthWithOAuth2RequestEvent`] | `provider`, `is_new_record`, `meta` (the provider user info), `record` (set once resolved) |
/// | [`AuthFlow::Refresh`] | [`RecordAuthRefreshRequestEvent`] | `record`, `token` |
/// | [`AuthFlow::RequestOtp`] | [`RecordRequestOtpRequestEvent`] | `identity`, `password`, `record` |
/// | [`AuthFlow::RequestPasswordReset`] | [`RecordRequestPasswordResetRequestEvent`] | `identity`, `record` |
/// | [`AuthFlow::RequestVerification`] | [`RecordRequestVerificationRequestEvent`] | `identity`, `record` |
/// | [`AuthFlow::RequestEmailChange`] | [`RecordRequestEmailChangeRequestEvent`] | `new_email`, `identity`, `record` |
/// | [`AuthFlow::ConfirmPasswordReset`] | [`RecordConfirmPasswordResetRequestEvent`] | `token`, `password`, `record` |
/// | [`AuthFlow::ConfirmVerification`] | [`RecordConfirmVerificationRequestEvent`] | `token`, `record` |
/// | [`AuthFlow::ConfirmEmailChange`] | [`RecordConfirmEmailChangeRequestEvent`] | `token`, `new_email`, `record` |
///
/// A handler error aborts the flow before the credential check, token creation,
/// mail send or confirmation, and the API maps it to PocketBase's generic `400`
/// error envelope. [`AuthFlow::Auth`] fires after a successful auth, so its
/// error aborts the token response only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthFlow {
    /// `OnRecordAuthRequest`: fired after a successful auth, before the token
    /// response.
    Auth,
    /// `OnRecordAuthWithPasswordRequest`: fired before the identity/password
    /// check.
    WithPassword,
    /// `OnRecordAuthWithOTPRequest`: fired before the OTP code is verified.
    /// [`RecordAuthWithOtpRequestEvent::otp`] carries the `_otps` record the
    /// submitted id resolved to.
    WithOtp,
    /// `OnRecordAuthRefreshRequest`: fired before the token is refreshed.
    Refresh,
    /// `OnRecordAuthWithOAuth2Request`: fired after the provider user info was
    /// fetched and before the external-auth record is created or updated.
    WithOAuth2,
    /// `OnRecordRequestOTPRequest`: fired before a new OTP is created/mailed.
    RequestOtp,
    /// `OnRecordRequestPasswordResetRequest`: fired before the reset token and
    /// mail are created.
    RequestPasswordReset,
    /// `OnRecordConfirmPasswordResetRequest`: fired before the new password is
    /// applied.
    ConfirmPasswordReset,
    /// `OnRecordRequestVerificationRequest`: fired before the verification
    /// token and mail are created.
    RequestVerification,
    /// `OnRecordConfirmVerificationRequest`: fired before the record is marked
    /// verified.
    ConfirmVerification,
    /// `OnRecordRequestEmailChangeRequest`: fired before the change token and
    /// mail are created.
    RequestEmailChange,
    /// `OnRecordConfirmEmailChangeRequest`: fired before the new email is
    /// applied.
    ConfirmEmailChange,
}

/// Defines one typed record-auth request event struct.
///
/// PocketBase declares a dedicated Go struct per record-auth hook; each
/// expansion below is Ferrobase's counterpart. Every struct carries the union
/// field set (see [`AuthFlow`]); only the fields documented for its flow are
/// honored and read back.
///
/// # Approximation: `e.Written()`
///
/// Each struct also carries the opaque [`HookResponse`] slot: a handler may
/// answer the auth request itself through the generated `set_response`, and the
/// API returns that response instead of issuing the token, sending the mail,
/// writing the `_otps` row or applying the confirmation. See [`HookResponse`].
macro_rules! auth_request_event {
    (
        $(#[$doc:meta])*
        $name:ident
    ) => {
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $name {
            /// The auth collection the request addressed.
            pub collection: Collection,
            /// The auth record, when the flow resolved one before the hook.
            pub record: Option<Record>,
            /// Submitted identity (email/username), when the flow accepts one.
            pub identity: Option<String>,
            /// The identity field to authenticate against (PocketBase's
            /// `RecordAuthWithPasswordRequestEvent.IdentityField`).
            pub identity_field: Option<String>,
            /// Submitted or replacement password.
            ///
            /// The `WithPassword` flow verifies it, the `RequestOtp` flow carries
            /// the plaintext of the newly generated one-time password
            /// (PocketBase's `RecordRequestOTPRequestEvent.Password`), and
            /// `ConfirmPasswordReset` applies it.
            pub password: Option<String>,
            /// Flow token (signed auth token, refresh token or confirmation
            /// token).
            pub token: Option<String>,
            /// The `_otps` record the submitted OTP id resolved to
            /// (PocketBase's `RecordAuthWithOTPRequestEvent.OTP`). Only the
            /// `WithOtp` flow honors it; the submitted code is verified against
            /// it.
            pub otp: Option<Record>,
            /// Requested/replacement email for the email-change flows.
            pub new_email: Option<String>,
            /// OAuth2 provider name (PocketBase's
            /// `RecordAuthWithOAuth2RequestEvent.ProviderName`). Only the
            /// `WithOAuth2` flow honors it.
            pub provider: Option<String>,
            /// Whether the OAuth2 auth creates a new auth record (PocketBase's
            /// `RecordAuthWithOAuth2RequestEvent.IsNewRecord`). Only the
            /// `WithOAuth2` flow honors it.
            pub is_new_record: bool,
            /// Flow-specific extra data (PocketBase's
            /// `RecordAuthRequestEvent.Meta`); [`Value::Null`] when the flow
            /// carries none. The `WithOAuth2` flow puts the provider user info
            /// here (PocketBase's `RecordAuthWithOAuth2RequestEvent.OAuth2User`).
            pub meta: Value,
            /// Authenticated actor, `None` for an anonymous caller.
            pub actor: Option<Actor>,
            /// Request metadata (see [`RecordEvent::context`]).
            pub context: RecordRequestContext,
            /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
            ///
            /// `None` when the event was built without an HTTP request (the Rust
            /// service path or a directly constructed event). Read it through
            /// the generated `request()` accessor; [`RequestContext`] exposes the method, path, query,
            /// headers, cookies, remote IP, body bytes and staged uploads.
            pub request: Option<Arc<RequestContext>>,
            /// Handle to the running app (PocketBase's `e.App`).
            ///
            /// `None` when no composition root installed the weak self handle yet
            /// (for example an app bootstrapped directly in a unit test, or the
            /// very early bootstrap window); see
            /// [`crate::App::install_self_handle`]. Handlers upgrade it with
            /// [`crate::AppHandle::upgrade`]; the field is informational and
            /// never takes part in event comparisons.
            pub app: Option<crate::AppHandle>,
            /// Response a handler wrote (PocketBase's `e.Written()`
            /// approximation).
            ///
            /// `None` means no handler wrote a response and the API runs the
            /// flow's default logic. See [`HookResponse`] and this struct's
            /// generated `set_response`.
            response: Option<HookResponse>,
            /// The remainder of the hook chain (PocketBase's `Event.next`).
            ///
            /// Armed by [`crate::async_hooks::AsyncHook::trigger_chain`] and consumed by
            /// [`ChainEvent::next`]; `None` outside a chain trigger, where
            /// `event.next().await` is a no-op.
            next: Option<NextFn<Self>>,
            /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
            ///
            /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
            /// handler let the chain proceed.
            next_called: bool,
            /// Timestamp of the hook.
            pub at: DateTime<Utc>,
        }

        impl $name {
            /// Builds an event with every flow-specific field unset, taking the
            /// timestamp now.
            ///
            /// The triggering handler fills the fields its flow honors with the
            /// `with_*` builders below.
            #[must_use]
            pub fn new(
                collection: Collection,
                actor: Option<Actor>,
                context: RecordRequestContext,
            ) -> Self {
                Self {
                    collection,
                    record: None,
                    identity: None,
                    identity_field: None,
                    password: None,
                    token: None,
                    otp: None,
                    new_email: None,
                    provider: None,
                    is_new_record: false,
                    meta: Value::Null,
                    actor,
                    context,
                    request: None,
                    app: None,
                            response: None,
                    next: None,
                    next_called: false,
                    at: Utc::now(),
                }
            }

            /// Attaches the resolved auth record.
            #[must_use]
            pub fn with_record(mut self, record: Option<Record>) -> Self {
                self.record = record;
                self
            }

            /// Attaches the submitted identity and its field name.
            #[must_use]
            pub fn with_identity(
                mut self,
                identity: impl Into<String>,
                identity_field: impl Into<String>,
            ) -> Self {
                self.identity = Some(identity.into());
                self.identity_field = Some(identity_field.into());
                self
            }

            /// Attaches the submitted password.
            #[must_use]
            pub fn with_password(mut self, password: impl Into<String>) -> Self {
                self.password = Some(password.into());
                self
            }

            /// Attaches the flow token.
            #[must_use]
            pub fn with_token(mut self, token: impl Into<String>) -> Self {
                self.token = Some(token.into());
                self
            }

            /// Attaches the `_otps` record of an OTP auth request.
            #[must_use]
            pub fn with_otp(mut self, otp: Option<Record>) -> Self {
                self.otp = otp;
                self
            }

            /// Attaches the requested/replacement email.
            #[must_use]
            pub fn with_new_email(mut self, new_email: impl Into<String>) -> Self {
                self.new_email = Some(new_email.into());
                self
            }

            /// Attaches the OAuth2 provider name and whether a record is created.
            #[must_use]
            pub fn with_oauth2(mut self, provider: impl Into<String>, is_new_record: bool) -> Self {
                self.provider = Some(provider.into());
                self.is_new_record = is_new_record;
                self
            }

            /// Attaches the flow-specific extra data.
            #[must_use]
            pub fn with_meta(mut self, meta: Value) -> Self {
                self.meta = meta;
                self
            }

            /// Stores the API response this auth request should return.
            ///
            /// # Approximation: `e.Written()`
            ///
            /// PocketBase's `e.JSON`/`e.String` write the HTTP response in
            /// place; a Ferrobase core event cannot hold one, so it holds it
            /// opaquely. After the handler chain returns, the API downcasts the
            /// slot to `axum::response::Response` and returns it instead of
            /// issuing the token, sending the mail, writing the `_otps` row or
            /// applying the confirmation. Only request/auth hooks that have a
            /// default response expose this slot.
            pub fn set_response<R: std::any::Any + Send>(&mut self, response: R) {
                self.response = Some(std::sync::Arc::new(std::sync::Mutex::new(response)));
            }

            /// Takes the response a handler stored, leaving the slot empty.
            pub fn take_response(&mut self) -> Option<HookResponse> {
                self.response.take()
            }
        }

        // PocketBase's `e.App` for this flow's event; generated once here so a
        // new auth event inherits the accessor.
        event_app_accessor!($name);

        // PocketBase's `e.Request` for this flow's event; generated once here
        // so a new auth event inherits `request()`/`with_request()`.
        event_request_accessor!($name);

        // `outcome()` for the request-level evaluation order (response wins,
        // then the derived skip, then the flow's default logic).
        request_outcome!($name);

        // The chain cursor (`Event.next` in PocketBase); generated once so a
        // new auth event inherits it.
        chain_event_impl!($name);

        // The opaque response slot (PocketBase's `e.Written()`); generated
        // once here so a new auth event inherits `take_response`/`set_response`
        // and the request snapshot accessor.
        response_slot_impl!($name);

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("collection", &self.collection)
                    .field("record", &self.record)
                    .field("identity", &self.identity)
                    .field("identity_field", &self.identity_field)
                    .field("password", &self.password)
                    .field("token", &self.token)
                    .field("otp", &self.otp)
                    .field("new_email", &self.new_email)
                    .field("provider", &self.provider)
                    .field("is_new_record", &self.is_new_record)
                    .field("meta", &self.meta)
                    .field("actor", &self.actor)
                    .field("context", &self.context)
                    .field("request", &self.request.as_ref().map(|_| "<set>"))
                    .field("app", &self.app)
                            .field("response", &self.response.as_ref().map(|_| "<set>"))
                    .field("next", &self.next.as_ref().map(|_| "<set>"))
                    .field("next_called", &self.next_called)
                    .field("at", &self.at)
                    .finish()
            }
        }
    };
}

auth_request_event! {
    /// Event fired after a record authenticated successfully and before the
    /// auth token response is built.
    ///
    /// PocketBase's `OnRecordAuthRequest`. Tag = the auth collection name.
    /// Honored fields: `record`, `token` (the signed token), `meta` and
    /// `actor`; see [`AuthFlow`] for the full field/flow matrix and the
    /// read-back contract.
    RecordAuthRequestEvent
}

auth_request_event! {
    /// Event fired before the identity/password credential check.
    ///
    /// PocketBase's `OnRecordAuthWithPasswordRequest`. Tag = the auth
    /// collection name. Honored fields: `password` and `record` (set once
    /// resolved); `identity`/`identity_field` are informational because
    /// PocketBase never re-resolves them after the hook. See [`AuthFlow`] for
    /// the full field/flow matrix.
    RecordAuthWithPasswordRequestEvent
}

auth_request_event! {
    /// Event fired before the one-time-password code is verified.
    ///
    /// PocketBase's `OnRecordAuthWithOTPRequest`. The event carries the `_otps`
    /// record the submitted id resolved to. Tag = the auth collection name.
    /// Honored fields: `otp` and `record`; see [`AuthFlow`] for the full
    /// field/flow matrix.
    RecordAuthWithOtpRequestEvent
}

auth_request_event! {
    /// Event fired before an auth token is refreshed.
    ///
    /// PocketBase's `OnRecordAuthRefreshRequest`. Tag = the auth collection
    /// name. Honored fields: `record` and `token`; see [`AuthFlow`] for the
    /// full field/flow matrix.
    RecordAuthRefreshRequestEvent
}

auth_request_event! {
    /// Event fired after the OAuth2 provider user info was fetched and before
    /// the external-auth record is created or updated.
    ///
    /// PocketBase's `OnRecordAuthWithOAuth2Request`. Tag = the auth collection
    /// name. Honored fields: `provider`, `is_new_record`, `meta` (the provider
    /// user info) and `record`; see [`AuthFlow`] for the full field/flow
    /// matrix.
    RecordAuthWithOAuth2RequestEvent
}

auth_request_event! {
    /// Event fired before a new one-time password is created and mailed.
    ///
    /// PocketBase's `OnRecordRequestOTPRequest`. `password` carries the
    /// plaintext of the generated one-time password. Tag = the auth collection
    /// name. Honored fields: `identity`, `password` and `record`; see
    /// [`AuthFlow`] for the full field/flow matrix.
    RecordRequestOtpRequestEvent
}

auth_request_event! {
    /// Event fired before a password-reset token and mail are created.
    ///
    /// PocketBase's `OnRecordRequestPasswordResetRequest`. Tag = the auth
    /// collection name. Honored fields: `identity` and `record`; see
    /// [`AuthFlow`] for the full field/flow matrix.
    RecordRequestPasswordResetRequestEvent
}

auth_request_event! {
    /// Event fired before a verification token and mail are created.
    ///
    /// PocketBase's `OnRecordRequestVerificationRequest`. Tag = the auth
    /// collection name. Honored fields: `identity` and `record`; see
    /// [`AuthFlow`] for the full field/flow matrix.
    RecordRequestVerificationRequestEvent
}

auth_request_event! {
    /// Event fired before an email-change token and mail are created.
    ///
    /// PocketBase's `OnRecordRequestEmailChangeRequest`. `new_email` is the
    /// address the change mail is sent to. Tag = the auth collection name.
    /// Honored fields: `new_email`, `identity` and `record`; see [`AuthFlow`]
    /// for the full field/flow matrix.
    RecordRequestEmailChangeRequestEvent
}

auth_request_event! {
    /// Event fired before a password reset is confirmed and applied.
    ///
    /// PocketBase's `OnRecordConfirmPasswordResetRequest`. `token` and
    /// `password` are mutable. Tag = the auth collection name. Honored fields:
    /// `token`, `password` and `record`; see [`AuthFlow`] for the full
    /// field/flow matrix.
    RecordConfirmPasswordResetRequestEvent
}

auth_request_event! {
    /// Event fired before a verification is confirmed.
    ///
    /// PocketBase's `OnRecordConfirmVerificationRequest`. `token` is mutable.
    /// Tag = the auth collection name. Honored fields: `token` and `record`;
    /// see [`AuthFlow`] for the full field/flow matrix.
    RecordConfirmVerificationRequestEvent
}

auth_request_event! {
    /// Event fired before an email change is confirmed and applied.
    ///
    /// PocketBase's `OnRecordConfirmEmailChangeRequest`. `token` and
    /// `new_email` are mutable. Tag = the auth collection name. Honored
    /// fields: `token`, `new_email` and `record`; see [`AuthFlow`] for the full
    /// field/flow matrix.
    RecordConfirmEmailChangeRequestEvent
}

/// Description of one file staged for a batch sub-request.
///
/// Ferrobase's counterpart of the `*filesystem.File` values PocketBase keeps in
/// `InternalRequest.Body`: the staged bytes never leave the API layer, only this
/// descriptor is exposed to handlers. A handler may delete the entry (the file
/// is then not submitted), reorder the vector (the sub-request submits the files
/// in that order) or replace its bytes (see [`UploadDescriptor::set_bytes`]).
///
/// A descriptor does not carry the staged bytes. When the hook returns, an entry
/// that was not replaced is matched back to its staged part by
/// [`UploadDescriptor::name`] and [`UploadDescriptor::size`]; an entry the
/// handler invented or renamed has nothing to submit and is dropped. A replaced
/// entry carries the new bytes in a staged file and is matched by name only, so
/// its size may differ from the original part.
///
/// [`UploadDescriptor::field`] names the multipart form field the part was
/// submitted under, which is the key PocketBase's `e.FindUploadedFiles(field)`
/// looks up. A descriptor built without one reports `None` and matches no field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadDescriptor {
    /// Filename the sub-request submits (PocketBase's `filesystem.File.Name`).
    ///
    /// The name was already normalized when the outer multipart form was
    /// parsed, exactly like `filesystem.NewFileFromMultipart` does, so it can
    /// differ from the filename the client sent.
    pub name: String,
    /// Multipart form field the file was submitted under
    /// (PocketBase's `e.FindUploadedFiles(field)` key).
    ///
    /// The batch parser fills it from the `requests.N.<field>` part key. `None`
    /// means the field is unknown, and a descriptor with an unknown field never
    /// matches [`RequestContext::find_uploaded_files`].
    pub field: Option<String>,
    /// Size of the staged bytes.
    pub size: u64,
    /// Content type of the upload.
    ///
    /// The client-declared multipart type when there is one, otherwise the type
    /// detected from the bytes (the value storage would record).
    pub mime: String,
    /// Temporary file holding the staged bytes, when the upload is staged on
    /// disk.
    ///
    /// `None` for an untouched batch upload: Ferrobase keeps the parsed parts in
    /// memory instead of Go's multipart temporary files (documented deviation).
    /// [`UploadDescriptor::set_bytes`] writes the replacement bytes to a fresh
    /// temporary file and stores its path here, so the API can read them back
    /// when it rebuilds the sub-request.
    pub temp_path: Option<PathBuf>,
}

impl UploadDescriptor {
    /// Builds a descriptor for an in-memory staged upload with an unknown
    /// multipart field ([`UploadDescriptor::field`] is `None`).
    ///
    /// Attach the field with [`UploadDescriptor::with_field`] when the endpoint
    /// knows it (the batch parser does).
    #[must_use]
    pub fn new(name: impl Into<String>, size: u64, mime: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            field: None,
            size,
            mime: mime.into(),
            temp_path: None,
        }
    }

    /// Attaches the multipart field name the upload was submitted under.
    ///
    /// PocketBase's `e.FindUploadedFiles(field)` keys the staged files by that
    /// field, so this is what [`RequestContext::find_uploaded_files`] matches.
    #[must_use]
    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    /// Replaces the bytes this descriptor submits.
    ///
    /// Ferrobase's counterpart of mutating the content of PocketBase's
    /// `*filesystem.File`: the new bytes are written to a fresh temporary file
    /// (PocketBase's staged multipart file), [`UploadDescriptor::temp_path`] is
    /// pointed at it and [`UploadDescriptor::size`] is updated to the new
    /// length. [`UploadDescriptor::name`], [`UploadDescriptor::field`] and
    /// [`UploadDescriptor::mime`] are left untouched, so the sub-request still
    /// targets the same upload slot.
    ///
    /// Calling it again replaces the previous temporary file. The API reads the
    /// file back when it rebuilds the sub-request and deletes it afterwards.
    ///
    /// # Errors
    ///
    /// Returns the underlying [`std::io::Error`] when the temporary file cannot
    /// be written; the descriptor keeps its previous bytes and size then.
    pub fn set_bytes(&mut self, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
        let bytes = bytes.as_ref();
        let path = replacement_temp_path();
        std::fs::write(&path, bytes)?;
        let previous = self.temp_path.replace(path);
        self.size = bytes.len() as u64;
        if let Some(previous) = previous {
            // The previous replacement is no longer referenced by this
            // descriptor; the API never saw it.
            let _ = std::fs::remove_file(previous);
        }
        Ok(())
    }
}

/// Path of a fresh temporary file for [`UploadDescriptor::set_bytes`].
fn replacement_temp_path() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("ferrobase-upload-{}-{id}.tmp", std::process::id()))
}

/// One sub-request of a `POST /api/batch` call.
///
/// PocketBase exposes the parsed `core.RequestInfo` with the staged uploads as
/// `[]*filesystem.File`; Ferrobase keeps the bytes private and exposes
/// [`BatchItem::uploads`] as [`UploadDescriptor`] values instead. A handler may
/// delete, reorder or replace the bytes of the entries and the sub-request
/// submits exactly the resulting list.
#[derive(Debug, Clone)]
pub struct BatchItem {
    /// HTTP method (`POST`, `PATCH`, `DELETE`, ...).
    pub method: String,
    /// Request URL, normally a relative `/api/...` path.
    pub url: String,
    /// Parsed JSON body, when the sub-request has one.
    pub body: Option<Map<String, Value>>,
    /// Request headers keyed by their lowercased name.
    pub headers: BTreeMap<String, String>,
    /// Files the sub-request uploads, in submission order.
    pub uploads: Vec<UploadDescriptor>,
}

impl BatchItem {
    /// Builds an item without a body, headers or uploads, taking no timestamp
    /// because the item is part of [`BatchRequestEvent`].
    #[must_use]
    pub fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            body: None,
            headers: BTreeMap::new(),
            uploads: Vec::new(),
        }
    }

    /// Number of files the sub-request uploads.
    #[must_use]
    pub fn upload_count(&self) -> usize {
        self.uploads.len()
    }
}

/// Event fired at the start of `POST /api/batch`, before any sub-request runs.
///
/// Ferrobase's counterpart of PocketBase's `OnBatchRequest`
/// (`core.BatchRequestEvent`). The hook is untagged. [`BatchRequestEvent::items`]
/// is mutable: a handler may change a method/URL/body/headers, delete, reorder
/// or replace the bytes of an item's [`BatchItem::uploads`], or drop/add items,
/// and the resulting list is what executes. A handler error aborts the whole batch before the first
/// sub-request, and the API maps it to PocketBase's generic error envelope.
///
/// # Approximation: `e.Written()`
///
/// A handler may answer the batch request itself:
/// [`BatchRequestEvent::set_response`] stores an `axum` response in the opaque
/// [`HookResponse`] slot and the API returns it instead of executing the
/// sub-requests. See [`HookResponse`].
#[derive(Clone)]
pub struct BatchRequestEvent {
    /// Sub-requests about to run, in execution order. Handlers may replace the
    /// list (see [`UploadDescriptor`] for how files are matched back to the
    /// staged bytes).
    pub items: Vec<BatchItem>,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`BatchRequestEvent::request`]; [`RequestContext`] exposes the method, path, query,
    /// headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote (PocketBase's `e.Written()` approximation).
    ///
    /// `None` means no handler wrote a response and the API executes the
    /// sub-requests. See [`BatchRequestEvent::set_response`] and
    /// [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by [`crate::async_hooks::AsyncHook::trigger_chain`] and consumed by
    /// [`ChainEvent::next`]; `None` outside a chain trigger, where
    /// `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    ///
    /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
    /// handler let the chain proceed.
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl BatchRequestEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(items: Vec<BatchItem>, actor: Option<Actor>, context: RecordRequestContext) -> Self {
        Self {
            items,
            actor,
            context,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Stores the API response this batch request should return.
    ///
    /// # Approximation: `e.Written()`
    ///
    /// PocketBase's `e.JSON`/`e.String` write the HTTP response in place; a
    /// Ferrobase core event cannot hold one, so it holds it opaquely. After the
    /// handler chain returns, the API downcasts the slot to
    /// `axum::response::Response` and returns it instead of opening the batch
    /// transaction. Only request/auth hooks that have a default response expose
    /// this slot.
    pub fn set_response<R: std::any::Any + Send>(&mut self, response: R) {
        self.response = Some(std::sync::Arc::new(std::sync::Mutex::new(response)));
    }

    /// Takes the response a handler stored, leaving the slot empty.
    pub fn take_response(&mut self) -> Option<HookResponse> {
        self.response.take()
    }
}

response_slot_impl!(BatchRequestEvent);

impl std::fmt::Debug for BatchRequestEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchRequestEvent")
            .field("items", &self.items)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired at the start of `GET /api/settings`.
///
/// Ferrobase's counterpart of PocketBase's `OnSettingsListRequest`
/// (`core.SettingsListRequestEvent`). The hook is untagged. The event carries
/// the current snapshot, which a handler may inspect but not replace (PocketBase
/// exposes the loaded settings read-only here as well). A handler error aborts
/// the response, and the API maps it to PocketBase's settings error envelope.
///
/// # Approximation: `e.Written()`
///
/// A handler may answer the list request itself:
/// [`SettingsListRequestEvent::set_response`] stores an `axum` response in the
/// opaque [`HookResponse`] slot and the API returns it instead of serializing
/// the snapshot. See [`HookResponse`].
#[derive(Clone)]
pub struct SettingsListRequestEvent {
    /// Settings snapshot about to be returned.
    pub settings: SharedSettings,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`SettingsListRequestEvent::request`]; [`RequestContext`] exposes the method, path, query,
    /// headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote (PocketBase's `e.Written()` approximation).
    ///
    /// `None` means no handler wrote a response and the API serializes the
    /// snapshot. See [`SettingsListRequestEvent::set_response`] and
    /// [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by [`crate::async_hooks::AsyncHook::trigger_chain`] and consumed by
    /// [`ChainEvent::next`]; `None` outside a chain trigger, where
    /// `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    ///
    /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
    /// handler let the chain proceed.
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl SettingsListRequestEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        settings: SharedSettings,
        actor: Option<Actor>,
        context: RecordRequestContext,
    ) -> Self {
        Self {
            settings,
            actor,
            context,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Stores the API response this list request should return.
    ///
    /// # Approximation: `e.Written()`
    ///
    /// PocketBase's `e.JSON`/`e.String` write the HTTP response in place; a
    /// Ferrobase core event cannot hold one, so it holds it opaquely. After the
    /// handler chain returns, the API downcasts the slot to
    /// `axum::response::Response` and returns it instead of serializing the
    /// settings snapshot. Only request/auth hooks that have a default response
    /// expose this slot.
    pub fn set_response<R: std::any::Any + Send>(&mut self, response: R) {
        self.response = Some(std::sync::Arc::new(std::sync::Mutex::new(response)));
    }

    /// Takes the response a handler stored, leaving the slot empty.
    pub fn take_response(&mut self) -> Option<HookResponse> {
        self.response.take()
    }
}

response_slot_impl!(SettingsListRequestEvent);

impl std::fmt::Debug for SettingsListRequestEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsListRequestEvent")
            .field("settings", &self.settings)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired at the start of `PATCH /api/settings`, before the patch is
/// applied and persisted.
///
/// Ferrobase's counterpart of PocketBase's `OnSettingsUpdateRequest`
/// (`core.SettingsUpdateRequestEvent`). The hook is untagged. [`SettingsUpdateRequestEvent::new`]
/// is mutable: the snapshot a handler leaves there is the one validated and
/// saved (PocketBase's `event.New`). A handler error aborts the update before
/// anything is persisted, and the API maps it to PocketBase's settings error
/// envelope.
///
/// # Approximation: `e.Written()`
///
/// A handler may answer the update request itself:
/// [`SettingsUpdateRequestEvent::set_response`] stores an `axum` response in the
/// opaque [`HookResponse`] slot and the API returns it instead of validating and
/// persisting the snapshot. See [`HookResponse`].
#[derive(Clone)]
pub struct SettingsUpdateRequestEvent {
    /// Snapshot before the update (PocketBase's `event.Old`).
    pub old: SharedSettings,
    /// Snapshot to apply. Handlers may replace it.
    pub new: SharedSettings,
    /// Authenticated actor, `None` for an anonymous caller.
    pub actor: Option<Actor>,
    /// Request metadata (see [`RecordEvent::context`]).
    pub context: RecordRequestContext,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`SettingsUpdateRequestEvent::request`]; [`RequestContext`] exposes the method, path, query,
    /// headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote (PocketBase's `e.Written()` approximation).
    ///
    /// `None` means no handler wrote a response and the API validates and
    /// persists [`SettingsUpdateRequestEvent::new`]. See
    /// [`SettingsUpdateRequestEvent::set_response`] and [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by [`crate::async_hooks::AsyncHook::trigger_chain`] and consumed by
    /// [`ChainEvent::next`]; `None` outside a chain trigger, where
    /// `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    ///
    /// Set by [`ChainEvent::next`] and read after the chain to tell whether the
    /// handler let the chain proceed.
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl SettingsUpdateRequestEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        old: SharedSettings,
        new: SharedSettings,
        actor: Option<Actor>,
        context: RecordRequestContext,
    ) -> Self {
        Self {
            old,
            new,
            actor,
            context,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Stores the API response this update request should return.
    ///
    /// # Approximation: `e.Written()`
    ///
    /// PocketBase's `e.JSON`/`e.String` write the HTTP response in place; a
    /// Ferrobase core event cannot hold one, so it holds it opaquely. After the
    /// handler chain returns, the API downcasts the slot to
    /// `axum::response::Response` and returns it instead of validating and
    /// persisting the snapshot. Only request/auth hooks that have a default
    /// response expose this slot.
    pub fn set_response<R: std::any::Any + Send>(&mut self, response: R) {
        self.response = Some(std::sync::Arc::new(std::sync::Mutex::new(response)));
    }

    /// Takes the response a handler stored, leaving the slot empty.
    pub fn take_response(&mut self) -> Option<HookResponse> {
        self.response.take()
    }
}

response_slot_impl!(SettingsUpdateRequestEvent);

impl std::fmt::Debug for SettingsUpdateRequestEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsUpdateRequestEvent")
            .field("old", &self.old)
            .field("new", &self.new)
            .field("actor", &self.actor)
            .field("context", &self.context)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

// Request-level events with a response slot all expose the same `outcome()`
// accessor; the twelve auth events expand the same macro inside
// `auth_request_event!`. The import event joined the set with its response
// slot, so every request-level event now reads the same `HookOutcome`.
request_outcome!(
    RecordRequestEvent,
    CollectionRequestEvent,
    CollectionsListRequestEvent,
    CollectionsImportRequestEvent,
    BatchRequestEvent,
    SettingsListRequestEvent,
    SettingsUpdateRequestEvent,
);

// The same seven request events carry the chain cursor, plus the two record
// query events (the query is their chain's terminal element); the twelve auth
// events expand `chain_event_impl!` inside `auth_request_event!`. The lifecycle
// events whose trigger owns the operation remainder as its terminal default
// follow: model (collection save/delete + `write_other_model`), record,
// collection, mailer (generic + record flows), file (download/token) and the
// three realtime events (connect registers and streams, subscribe applies the
// list, message writes the frame).
chain_event_impl!(
    RecordRequestEvent,
    CollectionRequestEvent,
    CollectionsListRequestEvent,
    CollectionsImportRequestEvent,
    BatchRequestEvent,
    SettingsListRequestEvent,
    SettingsUpdateRequestEvent,
    RecordQueryEvent,
    RecordsListQueryEvent,
    ModelEvent,
    RecordEvent,
    CollectionEvent,
    MailerEvent,
    MailerRecordEvent,
    FileEvent,
    RealtimeConnectEvent,
    RealtimeSubscribeEvent,
    RealtimeMessageEvent,
);

/// Reference to a stored record file.
///
/// The fields are the values PocketBase exposes through
/// `FileDownloadRequestEvent.Record`/`FileField`: the collection and record the
/// request addressed (for a view collection that is the view record, not the
/// underlying base record) and the file field/filename being served. A file
/// token event has no file field or filename, so those stay empty.
///
/// [`FileRef::served_name`] is a deprecated compatibility copy of
/// [`FileEvent::served_name`]: the event field is the source of truth and the
/// API reads it after the hook, so renaming a response means setting the event
/// field, not this copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileRef {
    /// Collection id the request addressed.
    pub collection_id: String,
    /// Collection name the request addressed.
    pub collection_name: String,
    /// Record id the request addressed.
    pub record_id: String,
    /// File field name (`""` for a file token event).
    pub field: String,
    /// Requested filename (`""` for a file token event).
    pub filename: String,
    /// Name of the representation actually served (`<thumb>_<filename>` when a
    /// thumbnail was selected, the requested filename otherwise or `""` for a
    /// file token event). PocketBase's `FileDownloadRequestEvent.ServedName`.
    ///
    /// Deprecated compatibility copy: [`FileEvent::with_served_name`] keeps it
    /// in sync so handlers that still read `event.file.served_name` observe the
    /// same value, but a mutation here is not read back by the API. Use
    /// [`FileEvent::served_name`] instead.
    #[deprecated(note = "use FileEvent::served_name")]
    pub served_name: String,
}

#[allow(deprecated)]
impl FileRef {
    /// Creates a reference for a record, without a file field/filename.
    #[must_use]
    pub fn for_record(
        collection_id: impl Into<String>,
        collection_name: impl Into<String>,
        record_id: impl Into<String>,
    ) -> Self {
        Self {
            collection_id: collection_id.into(),
            collection_name: collection_name.into(),
            record_id: record_id.into(),
            field: String::new(),
            filename: String::new(),
            served_name: String::new(),
        }
    }

    /// Adds the file field and requested filename.
    #[must_use]
    pub fn with_file(mut self, field: impl Into<String>, filename: impl Into<String>) -> Self {
        self.field = field.into();
        self.filename = filename.into();
        self
    }

    /// Sets the name of the representation actually served.
    ///
    /// Deprecated: the API reads [`FileEvent::served_name`] after the hook, so
    /// this copy is kept for source compatibility only (the event builders copy
    /// it into the event field). Use [`FileEvent::with_served_name`] instead.
    #[deprecated(note = "use FileEvent::served_name")]
    #[must_use]
    pub fn with_served_name(mut self, served_name: impl Into<String>) -> Self {
        self.served_name = served_name.into();
        self
    }
}

/// Event fired around a file download or file-token request.
///
/// PocketBase uses two dedicated events (`OnFileDownloadRequest` and
/// `OnFileTokenRequest`) that share the originating record; Ferrobase keeps one
/// plain-data payload and distinguishes the operation through the slot that
/// fired (`on_file_download` vs `on_file_token`) and the optional `token`
/// value:
///
/// * download: fired after the collection/record/field and protected-file
///   authorization checks, after thumbnail resolution, and before any bytes are
///   read or streamed. [`FileEvent::token`] carries the `?token=` query value
///   when present. [`FileEvent::served_path`]/[`FileEvent::served_name`] carry
///   the representation the API is about to serve and
///   [`FileEvent::thumb_error`] explains why a requested `?thumb=` fell back to
///   the original (PocketBase's `ServedPath`/`ServedName`/`ThumbError`): a
///   handler may replace the first two to reroute the response.
/// * token: fired after the short-lived JWT was signed and before the
///   `{"token": ...}` response. [`FileEvent::token`] is the signed value and a
///   handler may replace it (PocketBase's `event.Token`). The served
///   path/name/thumb-error fields stay `None` because no file is served.
///
/// A handler error aborts the operation before streaming/responding, **unless**
/// the handler already stored a response ([`FileEvent::set_response`]): the API
/// then returns that response and ignores the error, like Go's `Written()`
/// guard (`tools/router/router.go:166`).
///
/// Both PocketBase file events embed `*RequestEvent`, so this event carries the
/// HTTP request snapshot ([`FileEvent::request`]) and the opaque response slot
/// (`set_json`/`set_file`/... through [`ResponseSlot`]): a handler can answer
/// the file request itself instead of letting the API stream or sign. The slot
/// follows Go's `net/http` write order rather than replacing the default body:
/// the first response keeps its status and headers and every later body (a
/// second handler write, or the default file/token body when the chain reaches
/// `event.next()`) is **appended** after it (see [`HookResponse`]). A first
/// response that streams cannot be concatenated, so it keeps its stream and the
/// later body is discarded. PocketBase's record-auth chain is the exception: its
/// terminal returns early on `e.Written()` (`apis/record_helpers.go:72`); the
/// file chain always merges.
///
/// The event carries the PocketBase chain cursor (see [`ChainEvent`]): the API
/// layer passes the response action (the byte-range/`http.ServeContent` stream
/// for a download, the `{"token": ...}` JSON for a token) as the chain's
/// terminal default, so a handler that returns without `event.next()` answers
/// PocketBase's empty `200 OK` and serves nothing.
#[derive(Clone)]
pub struct FileEvent {
    /// Collection/record/file the request addressed.
    pub file: FileRef,
    /// Hydrated addressed record, when it could be built.
    pub record: Option<Record>,
    /// Addressed collection snapshot.
    pub collection: Option<Collection>,
    /// Signed token for a token request, or the `?token=` query value for a
    /// protected download.
    pub token: Option<String>,
    /// Storage-relative key of the representation the response serves
    /// (PocketBase's `FileDownloadRequestEvent.ServedPath`).
    ///
    /// The value is the flat storage key, `<collectionId>/<recordId>/<filename>`
    /// for the original file or `<collectionId>/<recordId>/thumbs_<filename>/
    /// <size>_<filename>` for a thumbnail, so it maps to the same path under
    /// `<data_dir>/storage` that PocketBase hands to `fsys.Serve`. `None` for a
    /// file-token event. A handler may replace it to serve another stored
    /// object; the API resolves the final value after the hook and answers a
    /// missing or invalid key with PocketBase's generic `404`.
    pub served_path: Option<String>,
    /// Name used for the response's content-type negotiation and
    /// `Content-Disposition` (PocketBase's `ServedName`: `<size>_<filename>` for
    /// a thumbnail, the requested filename otherwise).
    ///
    /// `None` for a file-token event. A handler may replace it (for example to
    /// offer a download under a friendly name) without changing the bytes.
    pub served_name: Option<String>,
    /// Why a requested `?thumb=` was not served (PocketBase's `ThumbError`).
    ///
    /// `None` when no thumbnail was requested or the thumbnail was generated.
    /// A text value is filled when the requested size/format is unsupported or
    /// generation failed; the API has already fallen back to the original file,
    /// exactly like PocketBase (`apis/file.go:190`, `:198`). A handler can read
    /// it to provide its own thumbnail generation.
    pub thumb_error: Option<String>,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`FileEvent::request`]; [`RequestContext`] exposes the method, path,
    /// query, headers, cookies, remote IP, body bytes and staged uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote (Ferrobase's counterpart to PocketBase's
    /// `e.Written()`).
    ///
    /// `None` means no handler wrote a response and the API runs its default
    /// streaming/token logic. A stored response does **not** replace the default
    /// body once the chain reaches `next()`: the first status/headers win and
    /// the default bytes are appended after the stored body (Go's `net/http`
    /// write order, `merge_default_response`); a stored stream keeps the stream
    /// and discards the later body. PocketBase's record-auth chain is the one
    /// exception, returning early on `e.Written()`
    /// (`apis/record_helpers.go:72`). See [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the file chain and consumed by [`ChainEvent::next`]; `None`
    /// outside a chain trigger, where `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl FileEvent {
    /// Builds a download event, taking the timestamp now.
    #[must_use]
    pub fn download(file: FileRef, collection: Collection, record: Option<Record>) -> Self {
        Self {
            file,
            record,
            collection: Some(collection),
            token: None,
            served_path: None,
            served_name: None,
            thumb_error: None,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Builds a file-token event, taking the timestamp now.
    #[must_use]
    pub fn token(
        file: FileRef,
        collection: Collection,
        record: Option<Record>,
        token: impl Into<String>,
    ) -> Self {
        Self {
            file,
            record,
            collection: Some(collection),
            token: Some(token.into()),
            served_path: None,
            served_name: None,
            thumb_error: None,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }

    /// Adds the `?token=` query value (used by protected downloads).
    #[must_use]
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }

    /// Sets the storage key of the representation the response serves.
    #[must_use]
    pub fn with_served_path(mut self, served_path: impl Into<String>) -> Self {
        self.served_path = Some(served_path.into());
        self
    }

    /// Sets the name used for content negotiation and `Content-Disposition`.
    ///
    /// This is the source of truth; the deprecated [`FileRef::served_name`]
    /// copy is refreshed too so handlers that still read it see the same value.
    #[allow(deprecated)]
    #[must_use]
    pub fn with_served_name(mut self, served_name: impl Into<String>) -> Self {
        let served_name = served_name.into();
        self.file.served_name.clone_from(&served_name);
        self.served_name = Some(served_name);
        self
    }

    /// Sets the thumbnail failure that made the API fall back to the original.
    #[must_use]
    pub fn with_thumb_error(mut self, thumb_error: impl Into<String>) -> Self {
        self.thumb_error = Some(thumb_error.into());
        self
    }
}

impl std::fmt::Debug for FileEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileEvent")
            .field("file", &self.file)
            .field("record", &self.record)
            .field("collection", &self.collection)
            .field("token", &self.token)
            .field("served_path", &self.served_path)
            .field("served_name", &self.served_name)
            .field("thumb_error", &self.thumb_error)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired when a realtime SSE client is about to be registered.
///
/// Mirrors PocketBase's `OnRealtimeConnectRequest` (`RealtimeConnectRequestEvent`):
/// the client exists, its IP metadata is populated and the SSE headers are
/// about to be returned, but the broker does not know the client yet. A handler
/// error aborts the connect before registration, so no dangling client is left
/// behind (PocketBase returns the generic `400` envelope for a raw hook error) —
/// unless the handler already stored a response
/// ([`RealtimeConnectEvent::set_response`]): the API then returns that response
/// and ignores the error, like Go's `Written()` guard
/// (`tools/router/router.go:166`).
///
/// `subscriptions` is empty for a fresh connection; a handler may add entries
/// and they are applied before the stream starts, matching PocketBase's
/// mutable client.
///
/// PocketBase's event embeds `*RequestEvent`, so it carries the HTTP request
/// snapshot ([`RealtimeConnectEvent::request`]) and the opaque response slot
/// (`set_json`/`set_text`/... through [`ResponseSlot`]): a handler can answer
/// the connect request itself instead of starting the stream. Like Go's
/// `net/http`, a written response keeps its status and headers and the default
/// body is appended when the handler calls `event.next()`; returning without
/// `next()` leaves only the written response. See [`HookResponse`].
///
/// The event carries the PocketBase chain cursor (see [`ChainEvent`]): the API
/// connect handler passes the register-and-stream action as the chain's
/// terminal default, so a handler that returns without `event.next()` answers
/// the empty `200 OK` and never registers the client.
#[derive(Clone)]
pub struct RealtimeConnectEvent {
    /// Id of the client that is about to connect.
    pub client_id: String,
    /// Subscriptions the client starts with (empty by default).
    pub subscriptions: Vec<String>,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`RealtimeConnectEvent::request`]; [`RequestContext`] exposes the
    /// method, path, query, headers, cookies, remote IP, body bytes and staged
    /// uploads.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote (PocketBase's `e.Written()` approximation).
    ///
    /// `None` means no handler wrote a response and the API registers the
    /// client and starts the SSE stream. See [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the connect chain and consumed by [`ChainEvent::next`]; `None`
    /// outside a chain trigger, where `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RealtimeConnectEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(client_id: impl Into<String>, subscriptions: Vec<String>) -> Self {
        Self {
            client_id: client_id.into(),
            subscriptions,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }
}

impl std::fmt::Debug for RealtimeConnectEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealtimeConnectEvent")
            .field("client_id", &self.client_id)
            .field("subscriptions", &self.subscriptions)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired when a realtime client updates its subscriptions.
///
/// Mirrors PocketBase's `OnRealtimeSubscribeRequest`
/// (`RealtimeSubscribeRequestEvent`): the form was validated, the client was
/// resolved and the auth transition was checked, but the new list has not been
/// applied. A handler may replace [`RealtimeSubscribeEvent::subscriptions`];
/// the resulting list is what the broker stores (and replaces **all** previous
/// subscriptions, like `POST /api/realtime`). A handler error aborts the update
/// and leaves the client's current subscriptions untouched — unless the handler
/// already stored a response ([`RealtimeSubscribeEvent::set_response`]): the API
/// then returns that response and ignores the error, like Go's `Written()`
/// guard (`tools/router/router.go:166`).
///
/// PocketBase's event embeds `*RequestEvent`, so it carries the HTTP request
/// snapshot ([`RealtimeSubscribeEvent::request`]) and the opaque response slot
/// (`set_json`/`set_text`/... through [`ResponseSlot`]).
///
/// The event carries the PocketBase chain cursor (see [`ChainEvent`]): the API
/// subscribe handler passes the apply-subscriptions action as the chain's
/// terminal default, so a handler that returns without `event.next()` leaves
/// the client's subscriptions untouched (PocketBase answers the un-written
/// `200 OK`).
#[derive(Clone)]
pub struct RealtimeSubscribeEvent {
    /// Id of the client whose subscriptions are changing.
    pub client_id: String,
    /// Submitted subscriptions; handlers may replace the list.
    pub subscriptions: Vec<String>,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// `None` when the event was built without an HTTP request (the Rust
    /// service path or a directly constructed event). Read it through
    /// [`RealtimeSubscribeEvent::request`].
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote.
    ///
    /// # Residual: this is a Ferrobase extension, not PocketBase parity
    ///
    /// PocketBase does **not** check `e.Written()` for the realtime hooks: the
    /// only `Written()` guards in v0.42.3 are `apis/record_helpers.go:72` and
    /// the JSVM bridge. Go's handler default would still run and `net/http`
    /// would append its body to the response the hook already wrote. Ferrobase
    /// makes a stored response win over the default body instead; see
    /// [`HookResponse`].
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the subscribe chain and consumed by [`ChainEvent::next`];
    /// `None` outside a chain trigger, where `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RealtimeSubscribeEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(client_id: impl Into<String>, subscriptions: Vec<String>) -> Self {
        Self {
            client_id: client_id.into(),
            subscriptions,
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }
}

impl std::fmt::Debug for RealtimeSubscribeEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealtimeSubscribeEvent")
            .field("client_id", &self.client_id)
            .field("subscriptions", &self.subscriptions)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

/// Event fired before a realtime SSE frame is written to a client.
///
/// Mirrors PocketBase's `OnRealtimeMessageSend` (`RealtimeMessageEvent`). It
/// fires for every outgoing frame, including the initial `PB_CONNECT` message
/// and every subscription broadcast. [`RealtimeMessageEvent::name`] is the SSE
/// `event:` value (the raw subscription string for record broadcasts) and
/// [`RealtimeMessageEvent::message`] is the `data:` JSON payload; a handler may
/// replace either one. A handler error closes the connection without writing
/// the frame (PocketBase's message-send abort path).
///
/// PocketBase's event embeds `*RequestEvent`, so it carries the HTTP request
/// snapshot ([`RealtimeMessageEvent::request`]) and the opaque response slot
/// (`set_json`/`set_text`/... through [`ResponseSlot`]).
///
/// The event carries the PocketBase chain cursor (see [`ChainEvent`]): writing
/// the frame is the chain's terminal default, so a handler that returns without
/// `event.next()` drops the frame and the connection stays open (PocketBase
/// never reaches `Message.WriteSSE`). A handler that calls `next()` sends the
/// possibly rewritten name/payload.
#[derive(Clone)]
pub struct RealtimeMessageEvent {
    /// Id of the client the frame is for.
    pub client_id: String,
    /// Subscriptions the client had when the frame was queued, sorted by name.
    pub subscriptions: Vec<String>,
    /// SSE event name (PocketBase's `Message.Name`); handlers may replace it.
    pub name: String,
    /// SSE data payload (PocketBase's `Message.Data`, UTF-8 JSON); handlers may
    /// replace it.
    pub message: String,
    /// HTTP request snapshot for this hook (PocketBase's `e.Request`).
    ///
    /// The message hook fires from the streaming task, after the connect
    /// request completed; the snapshot is the originating request when the API
    /// layer attached one.
    pub request: Option<Arc<RequestContext>>,
    /// Handle to the running app (PocketBase's `e.App`).
    ///
    /// `None` when no composition root installed the weak self handle yet
    /// (for example an app bootstrapped directly in a unit test, or the very
    /// early bootstrap window); see [`crate::App::install_self_handle`].
    /// Handlers upgrade it with [`crate::AppHandle::upgrade`]; the field is
    /// informational and never takes part in event comparisons.
    pub app: Option<crate::AppHandle>,
    /// Response a handler wrote.
    ///
    /// # Residual: this slot has no consumer for the message hook
    ///
    /// PocketBase's only `e.Written()` checks are `apis/record_helpers.go:72`
    /// and the JSVM bridge; it never consults `Written()` when sending a
    /// realtime frame. Ferrobase keeps the slot because the event mirrors
    /// `*RequestEvent`, but the frame is skipped by not calling `next()`, not by
    /// this slot. Unlike the other request events, a stored response here is
    /// **not** returned to the HTTP client (the SSE response is already being
    /// streamed).
    response: Option<HookResponse>,
    /// The remainder of the hook chain (PocketBase's `Event.next`).
    ///
    /// Armed by the message chain and consumed by [`ChainEvent::next`]; `None`
    /// outside a chain trigger, where `event.next().await` is a no-op.
    next: Option<NextFn<Self>>,
    /// Whether a handler reached `event.next()` (PocketBase's `e.Next()`).
    next_called: bool,
    /// Timestamp of the hook.
    pub at: DateTime<Utc>,
}

impl RealtimeMessageEvent {
    /// Builds an event, taking the timestamp now.
    #[must_use]
    pub fn new(
        client_id: impl Into<String>,
        subscriptions: Vec<String>,
        name: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            subscriptions,
            name: name.into(),
            message: message.into(),
            request: None,
            app: None,
            response: None,
            next: None,
            next_called: false,
            at: Utc::now(),
        }
    }
}

impl std::fmt::Debug for RealtimeMessageEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealtimeMessageEvent")
            .field("client_id", &self.client_id)
            .field("subscriptions", &self.subscriptions)
            .field("name", &self.name)
            .field("message", &self.message)
            .field("request", &self.request.as_ref().map(|_| "<set>"))
            .field("app", &self.app)
            .field("response", &self.response.as_ref().map(|_| "<set>"))
            .field("next", &self.next.as_ref().map(|_| "<set>"))
            .field("next_called", &self.next_called)
            .field("at", &self.at)
            .finish()
    }
}

// The handler-facing writer for the file/realtime response slots (the record
// and auth events already declare the same inherent `set_response`).
event_set_response!(FileEvent, RealtimeConnectEvent, RealtimeSubscribeEvent);

// The response slot for the file and realtime events (PocketBase's events embed
// `*RequestEvent`, so `e.Written()` is available on them too).
response_slot_impl!(
    FileEvent,
    RealtimeConnectEvent,
    RealtimeSubscribeEvent,
    RealtimeMessageEvent,
);

// `outcome()` for the file and realtime chains: a handler that returns
// without `next()` skips the terminal default, exactly like the other chain
// events. The message chain's default is the frame write, so its derived skip
// means "drop this frame" rather than "answer the empty 200".
request_outcome!(
    FileEvent,
    RealtimeConnectEvent,
    RealtimeSubscribeEvent,
    RealtimeMessageEvent
);

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ferrobase_schema::{Collection, Field};

    use super::*;

    /// Asserts an event exposes the PocketBase-style `e.App` slot and that the
    /// constructors leave it unset (the composition root installs it later).
    ///
    /// Also asserts the accessor agrees with the field: no installed handle
    /// means `app()` reports `None` instead of panicking.
    macro_rules! assert_app_slot_none {
        ($event:expr) => {{
            let event = $event;
            assert!(
                event.app.is_none(),
                "{} must default app to None until a router installs the handle",
                stringify!($event)
            );
            assert!(
                event.app().is_none(),
                "{}::app() must be None while no self handle is installed",
                stringify!($event)
            );
        }};
    }

    #[test]
    fn every_event_defaults_the_app_slot_to_none() {
        let collection = Collection::new_base("posts");
        let record = Record::new(Arc::new(collection.clone()));
        let context = RecordRequestContext::default();
        let settings = Arc::new(crate::settings::Settings::default());

        assert_app_slot_none!(SettingsEvent::new(
            Arc::clone(&settings),
            Arc::clone(&settings),
            SettingsReloadSource::Save,
        ));
        assert_app_slot_none!(BackupEvent::new("archive.zip", BackupAction::Create));
        assert_app_slot_none!(CollectionEvent::new(
            collection.clone(),
            CollectionAction::Create,
        ));
        assert_app_slot_none!(RecordEvent::new(
            record.clone(),
            None,
            context.clone(),
            RecordAction::Create,
        ));
        assert_app_slot_none!(RecordRequestEvent::new(
            collection.clone(),
            None,
            None,
            context.clone(),
        ));
        assert_app_slot_none!(RecordErrorEvent::new(
            record.clone(),
            None,
            context.clone(),
            RecordAction::Create,
            "failed",
        ));
        assert_app_slot_none!(RecordEnrichEvent::new(
            record.clone(),
            None,
            context.clone(),
        ));
        assert_app_slot_none!(RecordQueryEvent::new(
            collection.clone(),
            None,
            None,
            context.clone(),
        ));
        assert_app_slot_none!(RecordsListQueryEvent::new(
            collection.clone(),
            None,
            None,
            context.clone(),
            Some(1),
            Some(30),
            false,
        ));
        assert_app_slot_none!(ModelEvent::new(
            ModelValue::Record(record.clone()),
            ModelAction::Create,
        ));
        assert_app_slot_none!(ModelErrorEvent::new(
            ModelValue::Record(record.clone()),
            ModelAction::Create,
            "failed",
        ));
        assert_app_slot_none!(MailerEvent::new(Message::new()));
        assert_app_slot_none!(MailerRecordEvent::new(
            MailerRecordFlow::Otp,
            Message::new(),
            record.clone(),
            Map::new(),
        ));
        assert_app_slot_none!(CollectionRequestEvent::new(
            Some(collection.clone()),
            None,
            context.clone(),
        ));
        assert_app_slot_none!(CollectionsListRequestEvent::new(None, context.clone()));
        assert_app_slot_none!(CollectionsImportRequestEvent::new(
            Vec::new(),
            false,
            None,
            context.clone(),
        ));
        assert_app_slot_none!(CollectionErrorEvent::new(
            collection.clone(),
            CollectionAction::Create,
            "failed",
        ));
        assert_app_slot_none!(RecordAuthRequestEvent::new(
            collection.clone(),
            None,
            context.clone(),
        ));
        assert_app_slot_none!(BatchRequestEvent::new(
            vec![BatchItem::new("POST", "/api/collections/posts/records")],
            None,
            context.clone(),
        ));
        assert_app_slot_none!(SettingsListRequestEvent::new(
            Arc::clone(&settings),
            None,
            context.clone(),
        ));
        assert_app_slot_none!(SettingsUpdateRequestEvent::new(
            Arc::clone(&settings),
            Arc::clone(&settings),
            None,
            context.clone(),
        ));
        assert_app_slot_none!(FileEvent::download(
            FileRef::for_record(&collection.id, &collection.name, "post1"),
            collection.clone(),
            None,
        ));
        assert_app_slot_none!(FileEvent::token(
            FileRef::for_record(&collection.id, &collection.name, "post1"),
            collection.clone(),
            None,
            "token",
        ));
        assert_app_slot_none!(RealtimeConnectEvent::new("client-1", Vec::new()));
        assert_app_slot_none!(RealtimeSubscribeEvent::new("client-1", Vec::new()));
        assert_app_slot_none!(RealtimeMessageEvent::new(
            "client-1",
            Vec::new(),
            "posts/*",
            "{}",
        ));
    }

    /// A directly bootstrapped app has no self handle, so a bare event reports
    /// `None`; once the composition root installs one, `app()` hands back the
    /// very same `Arc<App>` the router owns.
    ///
    /// Covers a record event and a batch-created event, the two shapes the
    /// spec names, plus the dropped-app case (the weak handle outlives the
    /// app, so `app()` must answer `None` rather than panic).
    #[test]
    fn app_accessor_upgrades_the_installed_self_handle() {
        let app = Arc::new(crate::App::new(crate::Config::new(
            std::env::temp_dir().join("ferrobase-core-events-app-accessor"),
            "127.0.0.1:0".parse().expect("valid socket addr"),
            false,
        )));

        let collection = Collection::new_base("posts");
        let mut record_event = RecordEvent::new(
            Record::new(Arc::new(collection)),
            None,
            RecordRequestContext::default(),
            RecordAction::Create,
        );
        assert!(
            record_event.app().is_none(),
            "a directly bootstrapped app installed no handle, so app() is None"
        );

        app.install_self_handle(&app);
        record_event.app = app.handle();
        let upgraded = record_event.app().expect("installed handle upgrades");
        assert!(
            Arc::ptr_eq(&upgraded, &app),
            "app() must point at the app the router owns"
        );

        let mut batch = BatchRequestEvent::new(
            vec![BatchItem::new("POST", "/api/collections/posts/records")],
            None,
            RecordRequestContext::default(),
        );
        assert!(batch.app().is_none());
        batch.app = app.handle();
        let upgraded_batch = batch.app().expect("installed handle upgrades");
        assert!(Arc::ptr_eq(&upgraded_batch, &app));

        // The handle is weak: once the last `Arc` goes, the accessor degrades
        // to `None` instead of panicking.
        drop(upgraded);
        drop(upgraded_batch);
        drop(app);
        assert!(record_event.app().is_none());
        assert!(batch.app().is_none());
    }

    /// The settings/batch request events expose the same opaque response slot
    /// (`e.Written()` approximation) as the record/collection/auth events: a
    /// handler stores an axum response, the API takes it, and the slot is not
    /// part of the printable payload beyond a `<set>` marker.
    #[test]
    fn settings_and_batch_events_expose_a_response_slot() {
        let settings = Arc::new(crate::settings::Settings::default());
        let context = RecordRequestContext::default();

        let mut batch = BatchRequestEvent::new(
            vec![BatchItem::new("POST", "/api/collections/posts/records")],
            None,
            context.clone(),
        );
        assert!(ResponseSlot::take_response(&mut batch).is_none());
        batch.set_response("batch-response");
        assert!(
            format!("{batch:?}").contains("response: Some(\"<set>\")"),
            "Debug must not leak the stored response: {batch:?}"
        );
        assert!(
            ResponseSlot::take_response(&mut batch).is_some(),
            "the stored response must be retrievable through ResponseSlot"
        );
        assert!(ResponseSlot::take_response(&mut batch).is_none());

        let mut list = SettingsListRequestEvent::new(Arc::clone(&settings), None, context.clone());
        assert!(list.take_response().is_none());
        list.set_response("list-response");
        assert!(list.take_response().is_some());

        let mut update =
            SettingsUpdateRequestEvent::new(Arc::clone(&settings), settings, None, context);
        assert!(update.take_response().is_none());
        update.set_response("update-response");
        assert!(update.take_response().is_some());
    }

    /// PocketBase `e.Written()`: `written()` and `response()` borrow the slot, so
    /// a handler can observe the written response and the endpoint can still take
    /// it afterwards. Taking it is the only thing that clears the slot.
    #[test]
    fn written_and_response_borrow_the_slot_without_consuming_it() {
        let mut batch = BatchRequestEvent::new(
            vec![BatchItem::new("POST", "/api/collections/posts/records")],
            None,
            RecordRequestContext::default(),
        );
        assert!(!batch.written(), "nothing written yet");
        assert!(batch.response().is_none());

        batch.set_response("batch-response");
        assert!(batch.written(), "a stored response is reported as written");
        assert!(
            batch.response().is_some(),
            "the response must be borrowable while it is written"
        );
        assert!(
            batch.written(),
            "reading must not consume: e.Written() stays true"
        );

        assert!(batch.take_response().is_some());
        assert!(
            !batch.written(),
            "after the endpoint takes the response, e.Written() is false again"
        );
        assert!(batch.response().is_none());

        let mut outcome = HookOutcome {
            response: None,
            skip_default: false,
        };
        assert!(!outcome.written());
        ResponseSlot::set_response(&mut outcome, Arc::new("outcome-response"));
        assert!(outcome.written());
        assert!(outcome.response().is_some());
        assert!(outcome.take_response().is_some());
        assert!(!outcome.written());
    }

    /// A foreign `ResponseSlot` implementation written before `response()`
    /// existed must keep compiling: the read side and `written()` are defaulted,
    /// so such a slot reports "nothing written" without overriding them.
    #[test]
    fn a_minimal_response_slot_defaults_to_unwritten() {
        struct MinimalSlot;

        impl ResponseSlot for MinimalSlot {
            fn take_response(&mut self) -> Option<HookResponse> {
                None
            }

            fn set_response(&mut self, _response: HookResponse) {}
        }

        let slot = MinimalSlot;
        assert!(slot.response().is_none());
        assert!(!slot.written());
    }

    #[test]
    fn collection_event_carries_the_saved_model() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let event = CollectionEvent::new(collection.clone(), CollectionAction::Update);

        assert_eq!(event.collection, collection);
        assert_eq!(event.action, CollectionAction::Update);
    }

    #[test]
    fn model_event_exposes_the_model_view_and_table_name() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let mut record = Record::new(Arc::new(collection.clone()));
        record.set_id("post1");
        record.set("title", "Hello");

        let event = ModelEvent::new(ModelValue::Record(record.clone()), ModelAction::Create);
        assert_eq!(event.action, ModelAction::Create);
        assert_eq!(event.table_name(), "posts");
        assert_eq!(event.model.model_id(), "post1");
        assert_eq!(
            event.model.as_record().map(|value| value.get_str("title")),
            Some("Hello".to_owned())
        );
        assert!(event.model.as_collection().is_none());

        let collection_event = ModelEvent::new(
            ModelValue::Collection(collection.clone()),
            ModelAction::Update,
        );
        assert_eq!(collection_event.table_name(), "posts");
        assert_eq!(collection_event.model.model_id(), collection.id);
        assert_eq!(
            collection_event
                .model
                .as_collection()
                .map(|value| value.name.as_str()),
            Some("posts")
        );
    }

    #[test]
    fn model_value_other_addresses_an_arbitrary_table_row() {
        let value = ModelValue::Other {
            table: "custom_rows".to_owned(),
            value: serde_json::json!({"id": "row1"}),
        };
        assert_eq!(value.table_name(), "custom_rows");
        assert_eq!(value.model_id(), "row1");
        assert!(value.as_record().is_none());

        let missing = ModelValue::Other {
            table: "custom_rows".to_owned(),
            value: serde_json::Value::Null,
        };
        assert_eq!(missing.model_id(), "");
    }

    #[test]
    fn model_error_event_carries_the_failed_model_and_message() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let mut record = Record::new(Arc::new(collection));
        record.set_id("post1");

        let event = ModelErrorEvent::new(
            ModelValue::Record(record),
            ModelAction::Delete,
            "Failed to delete record.",
        );
        assert_eq!(event.action, ModelAction::Delete);
        assert_eq!(event.error, "Failed to delete record.");
        assert_eq!(event.raw, None);
        assert_eq!(event.table_name(), "posts");
        assert_eq!(event.model.model_id(), "post1");

        // The driver text rides next to the pipeline message.
        let event = event.with_raw("sqlite error: UNIQUE constraint failed: posts.title");
        assert_eq!(event.error, "Failed to delete record.");
        assert_eq!(
            event.raw.as_deref(),
            Some("sqlite error: UNIQUE constraint failed: posts.title")
        );
    }

    #[test]
    fn record_error_event_keeps_the_driver_text_next_to_the_message() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let record = Record::new(Arc::new(collection));
        let event = RecordErrorEvent::new(
            record,
            None,
            RecordRequestContext::default(),
            RecordAction::Create,
            "Failed to create record.",
        )
        .with_raw("sqlite error: UNIQUE constraint failed: posts.title");
        assert_eq!(event.error, "Failed to create record.");
        assert_eq!(
            event.raw.as_deref(),
            Some("sqlite error: UNIQUE constraint failed: posts.title")
        );
    }

    #[test]
    fn record_event_carries_actor_context_and_action() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let record = Record::new(Arc::new(collection));
        let context = RecordRequestContext::default();
        let event = RecordEvent::new(
            record,
            Some(Actor::superuser()),
            context.clone(),
            RecordAction::Create,
        );

        assert_eq!(event.action, RecordAction::Create);
        assert_eq!(event.actor, Some(Actor::superuser()));
        assert_eq!(event.context, context);
    }

    #[test]
    fn record_request_event_carries_collection_actor_and_context() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let mut record = Record::new(Arc::new(collection.clone()));
        record.set_id("post1");
        let context = RecordRequestContext::new("PATCH", "/api/collections/posts/records/post1");
        let event = RecordRequestEvent::new(
            collection.clone(),
            Some(record),
            Some(Actor::superuser()),
            context.clone(),
        );

        assert_eq!(event.collection.name, "posts");
        assert_eq!(
            event.record.as_ref().map(|record| record.id()),
            Some("post1")
        );
        assert_eq!(event.actor, Some(Actor::superuser()));
        assert_eq!(event.context.method, "PATCH");
        assert_eq!(event.context.path, "/api/collections/posts/records/post1");
    }

    #[test]
    fn settings_event_exposes_old_and_new_snapshots() {
        let old = Arc::new(crate::settings::Settings::default());
        let mut new_settings = (*old).clone();
        new_settings.meta.app_name = "Changed".to_owned();
        let new = Arc::new(new_settings);

        let event = SettingsEvent::new(
            Arc::clone(&old),
            Arc::clone(&new),
            SettingsReloadSource::Save,
        );
        assert_eq!(event.old.meta.app_name, old.meta.app_name);
        assert_eq!(event.new.meta.app_name, "Changed");
        assert_eq!(event.source, SettingsReloadSource::Save);
    }

    #[test]
    fn mailer_event_owns_a_plain_message_clone() {
        let message = Message::new()
            .with_from("support@example.com")
            .with_to("user@example.com")
            .with_subject("Hello");
        let event = MailerEvent::new(message.clone());

        assert_eq!(event.message.to[0].address, "user@example.com");
        assert_eq!(event.message.subject, "Hello");

        // The event payload is independent from the original value.
        let changed = message.with_subject("Changed");
        assert_eq!(changed.subject, "Changed");
        assert_eq!(event.message.subject, "Hello");
    }

    #[test]
    fn file_event_carries_the_addressed_file_and_token() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::file("doc", 0));
        let file = FileRef::for_record(&collection.id, &collection.name, "post1")
            .with_file("doc", "notes.txt");
        let served_path = format!("{}/post1/thumbs_notes.txt/100x100_notes.txt", collection.id);
        let event = FileEvent::download(file.clone(), collection.clone(), None)
            .with_token(Some("download-token".to_owned()))
            .with_served_path(served_path.clone())
            .with_served_name("100x100_notes.txt")
            .with_thumb_error(
                "the thumb size \"nope\" or the original file format are not supported",
            );

        // The address fields are unchanged; the served-name *copy* follows the
        // event field, so the whole `FileRef` is compared field by field.
        assert_eq!(event.file.collection_id, file.collection_id);
        assert_eq!(event.file.collection_name, file.collection_name);
        assert_eq!(event.file.record_id, file.record_id);
        assert_eq!(event.file.field, "doc");
        assert_eq!(event.file.filename, "notes.txt");
        assert_eq!(event.served_path.as_deref(), Some(served_path.as_str()));
        assert_eq!(event.served_name.as_deref(), Some("100x100_notes.txt"));
        assert_eq!(
            event.thumb_error.as_deref(),
            Some("the thumb size \"nope\" or the original file format are not supported")
        );
        assert_eq!(event.collection.expect("collection").name, "posts");
        assert_eq!(event.token.as_deref(), Some("download-token"));

        let token_event = FileEvent::token(file, collection, None, "signed-token".to_owned());
        assert_eq!(token_event.token.as_deref(), Some("signed-token"));
        assert!(token_event.served_path.is_none());
        assert!(token_event.served_name.is_none());
        assert!(token_event.thumb_error.is_none());
    }

    /// `FileRef::served_name` / `with_served_name` were public before the
    /// download event grew its own `served_name` field. They stay as deprecated
    /// forwarders so downstream code keeps compiling: the builder still stores
    /// the name, and the event builder refreshes the copy from the event field.
    #[test]
    #[allow(deprecated)]
    fn file_ref_served_name_stays_as_a_deprecated_forwarder() {
        let collection = Collection::new_base("legacy_files");
        let file = FileRef::for_record(&collection.id, &collection.name, "rec1")
            .with_file("doc", "notes.txt")
            .with_served_name("100x100_notes.txt");
        assert_eq!(
            file.served_name, "100x100_notes.txt",
            "the deprecated builder still stores the name"
        );

        let event =
            FileEvent::download(file, collection, None).with_served_name("200x200_notes.txt");
        assert_eq!(
            event.served_name.as_deref(),
            Some("200x200_notes.txt"),
            "the event field stays the source of truth"
        );
        assert_eq!(
            event.file.served_name, "200x200_notes.txt",
            "the deprecated FileRef copy follows the event field"
        );
    }

    #[test]
    fn realtime_connect_event_is_plain_and_mutable() {
        let mut event = RealtimeConnectEvent::new("client-1", Vec::new());
        assert_eq!(event.client_id, "client-1");
        assert!(event.subscriptions.is_empty());

        event.subscriptions.push("users/*".to_owned());
        assert_eq!(event.subscriptions, vec!["users/*".to_owned()]);
    }

    #[test]
    fn realtime_subscribe_event_exposes_the_mutable_replacement_list() {
        let mut event = RealtimeSubscribeEvent::new(
            "client-1",
            vec!["posts/1".to_owned(), "@oauth2".to_owned()],
        );
        assert_eq!(event.client_id, "client-1");
        assert_eq!(event.subscriptions.len(), 2);

        event.subscriptions = vec!["users/*".to_owned()];
        assert_eq!(event.subscriptions, vec!["users/*".to_owned()]);
    }

    #[test]
    fn realtime_message_event_can_replace_name_and_payload() {
        let mut event = RealtimeMessageEvent::new(
            "client-1",
            vec!["posts/*".to_owned()],
            "posts/*",
            r#"{"record":{"id":"1"},"action":"create"}"#,
        );
        assert_eq!(event.client_id, "client-1");
        assert_eq!(event.subscriptions, vec!["posts/*".to_owned()]);
        assert_eq!(event.name, "posts/*");
        assert!(event.message.contains("\"action\":\"create\""));

        event.name = "custom".to_owned();
        event.message = "{\"hooked\":true}".to_owned();
        assert_eq!(event.name, "custom");
        assert_eq!(event.message, "{\"hooked\":true}");
    }

    #[test]
    fn record_query_event_chains_and_where_expressions() {
        let mut event = RecordQueryEvent::new(
            Collection::new_base("posts"),
            None,
            Some(Actor::superuser()),
            RecordRequestContext::default(),
        );
        assert!(event.condition().is_none());
        assert!(event.extra.is_empty());
        assert!(
            event.sort().is_none(),
            "a handler that did not set a sort leaves the request's ordering"
        );

        event.and_where(RawExpr::new(
            "status = ?",
            vec![serde_json::json!("active")],
        ));
        let first = event.condition().expect("first condition");
        assert_eq!(first.sql(), "status = ?");
        assert_eq!(first.params().to_vec(), vec![serde_json::json!("active")]);

        event.and_where(RawExpr::new("views > ?", vec![serde_json::json!(10)]));
        event.or_where(RawExpr::new("pinned = ?", vec![serde_json::json!(true)]));
        let condition = event.condition().expect("combined condition");
        assert_eq!(
            condition.sql(),
            "((status = ? AND views > ?) OR pinned = ?)"
        );
        assert_eq!(
            condition.params().to_vec(),
            vec![
                serde_json::json!("active"),
                serde_json::json!(10),
                serde_json::json!(true),
            ]
        );

        event
            .extra
            .insert("custom".to_owned(), serde_json::json!(1));
        assert_eq!(event.extra.get("custom"), Some(&serde_json::json!(1)));

        event.set_sort("-created");
        assert_eq!(event.sort(), Some("-created"));
        event.set_sort("");
        assert_eq!(
            event.sort(),
            Some(""),
            "an empty sort is kept so the caller can clear the request's ordering"
        );
    }

    #[test]
    fn query_events_chain_pocketbase_style_builders() {
        let mut list = RecordsListQueryEvent::new(
            Collection::new_base("posts"),
            None,
            None,
            RecordRequestContext::default(),
            None,
            None,
            false,
        );
        // A PocketBase handler port: `e.AndWhere(expr).SetPage(2)...` reads as
        // one expression. The chained setters return `&mut Self`, and the
        // legacy condition facet is still stored where the endpoint AND-s it.
        list.and_where(RawExpr::new(
            "title LIKE ?",
            vec![serde_json::json!("keep%")],
        ))
        .set_page(2)
        .set_per_page(1)
        .set_skip_total(true);
        assert_eq!(list.condition().expect("condition").sql(), "title LIKE ?");
        assert_eq!(
            (list.page(), list.per_page(), list.skip_total()),
            (2, 1, true)
        );

        let mut single = RecordQueryEvent::new(
            Collection::new_base("posts"),
            None,
            None,
            RecordRequestContext::default(),
        );
        single
            .and_where(RawExpr::new(
                "status = ?",
                vec![serde_json::json!("active")],
            ))
            .or_where(RawExpr::new("pinned = ?", vec![serde_json::json!(true)]))
            .set_sort("-created");
        assert_eq!(
            single.condition().expect("condition").sql(),
            "(status = ? OR pinned = ?)"
        );
        assert_eq!(single.sort(), Some("-created"));
    }

    #[test]
    fn query_builders_without_a_handle_are_noops() {
        // The event builders never require the query handle and must not
        // panic when the endpoint did not install one (a unit-test event or a
        // non-record trigger).
        let mut single = RecordQueryEvent::new(
            Collection::new_base("posts"),
            None,
            None,
            RecordRequestContext::default(),
        );
        assert!(single.query_mut().is_none());
        single
            .and_where(RawExpr::new("title = ?", vec![serde_json::json!("a")]))
            .or_where(RawExpr::new("title = ?", vec![serde_json::json!("b")]))
            .set_sort("-created");
        assert_eq!(
            single.condition().expect("condition").sql(),
            "(title = ? OR title = ?)"
        );
        assert!(single.query().is_none(), "no handle was ever installed");

        let mut list = RecordsListQueryEvent::new(
            Collection::new_base("posts"),
            None,
            None,
            RecordRequestContext::default(),
            None,
            None,
            false,
        );
        assert!(list.query_mut().is_none());
        list.set_page(3).set_per_page(10).set_skip_total(false);
        assert_eq!((list.page(), list.per_page()), (3, 10));
        assert!(list.query().is_none(), "no handle was ever installed");
    }

    #[test]
    fn record_query_event_carries_the_built_query_and_resolver() {
        let collection = Collection::new_base("posts");
        let mut event = RecordQueryEvent::new(
            collection.clone(),
            None,
            None,
            RecordRequestContext::default(),
        );
        assert!(event.query().is_none(), "a plain event carries no query");
        assert!(
            event.query_mut().is_none(),
            "the handle is absent until the endpoint installs the query"
        );
        assert!(event.resolver().is_none());
        assert!(event.resolver_mut().is_none());

        event.set_query(SelectQuery::select_all_from("posts").limit(1).offset(0));
        assert_eq!(
            event.query().expect("query installed").limit_value(),
            Some(1),
            "the built point-read query keeps its LIMIT"
        );
        event
            .query_mut()
            .expect("query installed")
            .and_where_mut(RawExpr::new(
                "title LIKE ?",
                vec![serde_json::json!("keep%")],
            ));
        let rendered = event
            .query()
            .expect("query installed")
            .to_sql()
            .expect("render the mutated query");
        assert!(
            rendered.sql.contains("title LIKE"),
            "the guard must store the rebuilt query back into the event: {}",
            rendered.sql
        );
        assert!(rendered.sql.contains("LIMIT"), "{}", rendered.sql);

        event.set_resolver(OwnedRecordFilterResolver::owned(
            Arc::new(collection.clone()),
            Arc::new(vec![collection]),
            None,
        ));
        assert!(event.resolver().is_some());
        assert!(
            event
                .resolver_mut()
                .expect("resolver installed")
                .resolve("id")
                .is_ok(),
            "the owned resolver answers a plain column"
        );
        let cloned = event.resolver().expect("resolver installed").clone();
        assert!(
            cloned.resolve("id").is_ok(),
            "the owned resolver can be cloned into a handler's compile step"
        );

        // PocketBase-named accessors: `field` registers a handler column and
        // `resolve` returns identifier + joins + params.
        cloned.field("computed_score", "1 + 1");
        let registered = cloned.resolve("computed_score").expect("registered field");
        assert_eq!(registered.identifier, "1 + 1");
        assert!(registered.joins.is_empty());
        assert!(registered.params.is_empty());
        assert!(
            cloned.resolve("unknown_field").is_err(),
            "an unregistered, undeclared field must report an error"
        );
        assert_eq!(
            event
                .resolver_mut()
                .expect("resolver installed")
                .resolve("computed_score")
                .expect("the trait alias sees the registration")
                .sql(),
            "1 + 1"
        );

        let taken = event.take_query().expect("take the built query");
        assert!(event.query().is_none(), "take_query leaves the slot empty");
        assert!(taken.to_sql().is_ok());
    }

    #[test]
    fn records_list_query_event_exposes_pagination_and_conditions() {
        let mut event = RecordsListQueryEvent::new(
            Collection::new_base("posts"),
            None,
            None,
            RecordRequestContext::default(),
            Some(1),
            Some(30),
            false,
        );
        assert_eq!(
            (event.page(), event.per_page(), event.skip_total()),
            (1, 30, false)
        );
        assert!(event.sort().is_none());

        event.set_page(2);
        event.set_per_page(50);
        event.set_skip_total(true);
        event.set_sort("-created");
        assert_eq!(
            (event.page(), event.per_page(), event.skip_total()),
            (2, 50, true)
        );
        assert_eq!(event.sort(), Some("-created"));

        event.and_where(RawExpr::new(
            "status = ?",
            vec![serde_json::json!("active")],
        ));
        assert_eq!(event.condition().expect("condition").sql(), "status = ?");
    }

    #[test]
    fn records_list_query_event_paging_defaults_match_the_search_provider() {
        // PocketBase's `search.NewProvider` starts at page 1 / perPage 30.
        // `None` is "the request did not send the parameter", so the provider
        // default applies.
        let mut event = RecordsListQueryEvent::new(
            Collection::new_base("posts"),
            None,
            None,
            RecordRequestContext::default(),
            None,
            None,
            false,
        );
        assert_eq!(
            (event.page(), event.per_page()),
            (1, 30),
            "an absent ?page/?perPage reports the search.Provider defaults"
        );

        // `search.Provider.Page`/`PerPage` store the value as given and only
        // `Exec` normalizes it ("Normalization ... is done during Exec()",
        // tools/search/provider.go:137-151), so the event reports the raw value.
        event.set_page(0);
        event.set_per_page(-5);
        assert_eq!(
            (event.page(), event.per_page()),
            (0, -5),
            "the event exposes the provider's pre-Exec value, not a normalized one"
        );

        event.set_page(3);
        event.set_per_page(5000);
        assert_eq!(
            (event.page(), event.per_page()),
            (3, 5000),
            "an above-max perPage stays visible until Exec clamps it"
        );
    }

    #[test]
    fn records_list_query_event_carries_the_built_query_and_resolver() {
        let collection = Collection::new_base("posts");
        let mut event = RecordsListQueryEvent::new(
            collection.clone(),
            None,
            None,
            RecordRequestContext::default(),
            Some(1),
            Some(30),
            false,
        );
        assert!(event.query().is_none(), "a plain event carries no query");
        assert!(
            event.query_mut().is_none(),
            "the handle is absent until the endpoint installs the query"
        );
        assert!(event.resolver().is_none());

        event.set_query(
            SelectQuery::select_all_from("posts")
                .order_by_terms(vec![r#""_rowid_" ASC"#.to_owned()])
                .limit(30)
                .offset(0),
        );
        event
            .query_mut()
            .expect("query installed")
            .and_where_mut(RawExpr::new(
                "status = ?",
                vec![serde_json::json!("active")],
            ))
            .limit_mut(10)
            .offset_mut(20);
        let query = event.query().expect("query");
        assert_eq!(query.limit_value(), Some(10));
        assert_eq!(query.offset_value(), Some(20));
        assert_eq!(
            query.to_sql().expect("render").sql,
            r#"SELECT "posts".* FROM "posts" WHERE status = ?1 ORDER BY "_rowid_" ASC LIMIT ?2 OFFSET ?3"#
        );

        event.set_resolver(OwnedRecordFilterResolver::owned(
            Arc::new(collection),
            Arc::new(Vec::new()),
            None,
        ));
        assert!(event.resolver_mut().is_some(), "the resolver is exposed");
        assert!(
            event
                .resolver_mut()
                .expect("resolver")
                .resolve("author.name")
                .is_err(),
            "a path the collection does not define reports an error"
        );

        assert!(
            event.take_query().is_some(),
            "the endpoint takes the query back after the hook"
        );
        assert!(event.query().is_none(), "the slot is emptied by take_query");
    }

    #[test]
    fn auth_and_batch_payloads_are_mutable() {
        let collection = Collection::new_base("users");
        let mut record = Record::new(Arc::new(collection.clone()));
        record.set_id("user1");

        let mut auth = RecordAuthWithOAuth2RequestEvent::new(
            collection,
            Some(Actor::superuser()),
            RecordRequestContext::default(),
        )
        .with_oauth2("github", true)
        .with_record(Some(record))
        .with_meta(serde_json::json!({"email": "user@example.com"}));
        assert_eq!(auth.provider.as_deref(), Some("github"));
        assert!(auth.is_new_record);
        assert_eq!(auth.record.as_ref().map(Record::id), Some("user1"));
        assert_eq!(auth.meta["email"], serde_json::json!("user@example.com"));
        assert!(auth.otp.is_none());

        auth.identity = Some("user@example.com".to_owned());
        assert_eq!(auth.identity.as_deref(), Some("user@example.com"));

        let mut item = BatchItem::new("POST", "/api/collections/posts/records");
        item.uploads
            .push(UploadDescriptor::new("photo_ab12cd.png", 3, "image/png"));
        item.headers.insert("x-test".to_owned(), "1".to_owned());

        let mut batch = BatchRequestEvent::new(vec![item], None, RecordRequestContext::default());
        assert_eq!(batch.items.len(), 1);
        batch.items[0].method = "PATCH".to_owned();
        assert_eq!(batch.items[0].method, "PATCH");
        assert_eq!(batch.items[0].upload_count(), 1);
        assert_eq!(batch.items[0].uploads[0].name, "photo_ab12cd.png");
        assert_eq!(batch.items[0].uploads[0].size, 3);
        assert_eq!(batch.items[0].uploads[0].mime, "image/png");
        assert!(batch.items[0].uploads[0].temp_path.is_none());
        assert_eq!(
            batch.items[0].headers.get("x-test").map(String::as_str),
            Some("1")
        );
    }

    /// `outcome()` derives the default-skip decision from the chain cursor:
    /// a handler that has not reached `next()` skips the default, and one that
    /// has reached it runs the default — for every request-level event.
    #[test]
    fn outcome_derives_the_skip_from_the_chain_cursor() {
        let collection = Collection::new_base("posts");
        let context = RecordRequestContext::default();
        let settings = Arc::new(crate::settings::Settings::default());

        let mut record = RecordRequestEvent::new(collection.clone(), None, None, context.clone());
        assert!(
            record.outcome().skip_default,
            "a handler that did not call next() skips the default"
        );
        assert!(record.outcome().response.is_none());

        record.set_response(42u32);
        let outcome = record.outcome();
        assert!(
            outcome.skip_default,
            "the derived skip is independent of the response slot"
        );
        assert!(
            outcome.response.is_some(),
            "outcome() must take the stored response out of the slot"
        );

        // Calling `next()` runs the default: `next_called` is the only switch.
        let mut reached = RecordRequestEvent::new(collection.clone(), None, None, context.clone());
        reached.mark_next_called();
        assert!(
            !reached.outcome().skip_default,
            "next() is the only switch that runs the default"
        );

        let mut batch = BatchRequestEvent::new(
            vec![BatchItem::new("POST", "/api/collections/posts/records")],
            None,
            context.clone(),
        );
        assert!(batch.outcome().skip_default);
        batch.mark_next_called();
        assert!(!batch.outcome().skip_default);

        let mut auth = RecordAuthRequestEvent::new(collection.clone(), None, context.clone());
        assert!(auth.outcome().skip_default);
        auth.mark_next_called();
        assert!(!auth.outcome().skip_default);

        let mut list = CollectionsListRequestEvent::new(None, context.clone());
        assert!(list.outcome().skip_default);
        list.mark_next_called();
        assert!(!list.outcome().skip_default);

        let mut collection_request =
            CollectionRequestEvent::new(Some(collection.clone()), None, context.clone());
        assert!(collection_request.outcome().skip_default);
        collection_request.mark_next_called();
        assert!(!collection_request.outcome().skip_default);

        let mut settings_list =
            SettingsListRequestEvent::new(Arc::clone(&settings), None, context.clone());
        assert!(settings_list.outcome().skip_default);
        settings_list.mark_next_called();
        assert!(!settings_list.outcome().skip_default);

        let mut settings_update = SettingsUpdateRequestEvent::new(
            Arc::clone(&settings),
            Arc::clone(&settings),
            None,
            context.clone(),
        );
        assert!(settings_update.outcome().skip_default);
        settings_update.mark_next_called();
        assert!(!settings_update.outcome().skip_default);

        let mut import =
            CollectionsImportRequestEvent::new(Vec::new(), false, None, context.clone());
        assert!(import.outcome().skip_default);
        import.mark_next_called();
        assert!(!import.outcome().skip_default);
        import.set_response(7u32);
        assert!(
            import.outcome().response.is_some(),
            "the import event must carry a response slot like every other request event"
        );
    }

    /// The macro-generated [`ChainEvent`] impl on a real request event: a
    /// handler continues the chain, the default runs exactly once, and the
    /// handler still owns the event afterwards. This is the surface the API
    /// migration tickets build on.
    #[tokio::test]
    async fn request_event_supports_a_hook_chain() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::async_hooks::AsyncHook;

        let default_runs = Arc::new(AtomicUsize::new(0));
        let mut hook: AsyncHook<CollectionsListRequestEvent> = AsyncHook::new();
        hook.bind(|event| {
            Box::pin(async move {
                event.page = 2;
                event.next().await?;
                event.total_items += 1;
                Ok(())
            })
        });

        let mut event = CollectionsListRequestEvent::new(None, RecordRequestContext::default());
        let runs = Arc::clone(&default_runs);
        hook.trigger_chain(&mut event, move |event| {
            let runs = Arc::clone(&runs);
            Box::pin(async move {
                runs.fetch_add(1, Ordering::SeqCst);
                event.per_page = 50;
                Ok(())
            })
        })
        .await
        .unwrap();

        assert_eq!(event.page, 2);
        assert_eq!(event.per_page, 50);
        assert_eq!(
            event.total_items, 1,
            "the handler keeps mutating after the default ran"
        );
        assert_eq!(default_runs.load(Ordering::SeqCst), 1);
        assert!(event.next_called());
        assert!(
            !event.outcome().skip_default,
            "a chain that reached next() runs the default"
        );
    }
    /// PocketBase's `e.Request`: the framework-neutral snapshot the API layer
    /// builds once per request.
    #[test]
    fn request_context_exposes_the_http_request_like_pocketbase() {
        let mut query = BTreeMap::new();
        query.insert("expand".to_owned(), "author".to_owned());
        let mut headers = BTreeMap::new();
        headers.insert("X-Token".to_owned(), "abc".to_owned());
        let mut cookies = BTreeMap::new();
        cookies.insert("sid".to_owned(), "s1".to_owned());
        let context = RequestContext::new(
            "PATCH",
            "/api/collections/posts/records/post1",
            query,
            headers,
            cookies,
            Some("203.0.113.7".to_owned()),
            Some(br#"{"title":"hello"}"#.to_vec()),
        );

        assert_eq!(context.method(), "PATCH");
        assert_eq!(context.path(), "/api/collections/posts/records/post1");
        assert_eq!(context.query("expand"), Some("author"));
        // Header names are normalized on construction and looked up
        // case-insensitively.
        assert_eq!(context.header("x-token"), Some("abc"));
        assert_eq!(context.header("X-Token"), Some("abc"));
        assert_eq!(context.cookie("sid"), Some("s1"));
        assert_eq!(context.remote_ip(), Some("203.0.113.7"));
        assert_eq!(
            context.body_bytes(),
            Some(br#"{"title":"hello"}"#.as_slice())
        );

        #[derive(serde::Deserialize)]
        struct Payload {
            title: String,
        }
        let payload: Payload = context.json().expect("json body binds");
        assert_eq!(payload.title, "hello");
    }

    /// PocketBase's `e.RealIP()`: forwarded headers are ignored while
    /// `settings.trustedProxy.headers` is empty, so the connection address is
    /// the answer.
    #[test]
    fn request_context_real_ip_ignores_forwarded_headers_without_a_trusted_proxy() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "x-forwarded-for".to_owned(),
            "203.0.113.9, 10.0.0.1".to_owned(),
        );
        let context = RequestContext::new(
            "GET",
            "/api/collections/posts/records",
            BTreeMap::new(),
            headers,
            BTreeMap::new(),
            Some("127.0.0.1".to_owned()),
            None,
        );

        assert_eq!(context.remote_ip(), Some("127.0.0.1"));
        assert_eq!(
            context.real_ip(&crate::settings::TrustedProxyConfig::default()),
            "127.0.0.1",
            "an unconfigured trusted proxy must ignore X-Forwarded-For"
        );
        assert_eq!(
            RequestContext::default().real_ip(&crate::settings::TrustedProxyConfig::default()),
            "",
            "an unknown connection address falls back to the empty string"
        );
    }

    /// `real_ip` mirrors PocketBase's `e.RealIP()` header walk: configured
    /// headers in order, leftmost or rightmost valid address, then the
    /// connection address.
    #[test]
    fn request_context_real_ip_selects_leftmost_or_rightmost_from_the_configured_header() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "x-forwarded-for".to_owned(),
            "203.0.113.9, 10.0.0.1, not-an-ip".to_owned(),
        );
        headers.insert("x-real-ip".to_owned(), "192.0.2.7".to_owned());
        let context = RequestContext::new(
            "GET",
            "/api/collections/posts/records",
            BTreeMap::new(),
            headers,
            BTreeMap::new(),
            Some("127.0.0.1".to_owned()),
            None,
        );

        let leftmost = crate::settings::TrustedProxyConfig {
            headers: vec!["X-Forwarded-For".to_owned()],
            use_leftmost_ip: true,
        };
        assert_eq!(context.real_ip(&leftmost), "203.0.113.9");

        let rightmost = crate::settings::TrustedProxyConfig {
            headers: vec!["x-forwarded-for".to_owned()],
            use_leftmost_ip: false,
        };
        assert_eq!(
            context.real_ip(&rightmost),
            "10.0.0.1",
            "a non-IP entry is skipped instead of returned"
        );

        let second_config = crate::settings::TrustedProxyConfig {
            headers: vec!["x-client-ip".to_owned(), "x-real-ip".to_owned()],
            use_leftmost_ip: true,
        };
        assert_eq!(
            context.real_ip(&second_config),
            "192.0.2.7",
            "a missing configured header falls through to the next one"
        );

        let nothing = crate::settings::TrustedProxyConfig {
            headers: vec!["x-client-ip".to_owned()],
            use_leftmost_ip: false,
        };
        assert_eq!(
            context.real_ip(&nothing),
            "127.0.0.1",
            "no configured header yields an IP, so e.RemoteIP is the fallback"
        );
    }

    /// PocketBase takes the **last** repetition of a trusted-proxy header
    /// (`Header.Values`: `headerValues[len(headerValues)-1]`) and ignores the
    /// earlier lines instead of merging them
    /// (`core/event_request.go:41-52`).
    #[test]
    fn request_context_real_ip_uses_the_last_repetition_of_a_header() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "X-Forwarded-For".to_owned(),
            vec![
                "203.0.113.9, 10.0.0.1".to_owned(),
                "198.51.100.5, 192.0.2.1".to_owned(),
            ],
        );
        let context = RequestContext::new_with_header_values(
            "GET",
            "/api/collections/posts/records",
            BTreeMap::new(),
            headers,
            BTreeMap::new(),
            Some("127.0.0.1".to_owned()),
            None,
        );

        // Every line is preserved in submission order, like Go's http.Header.
        assert_eq!(
            context.header_values("x-forwarded-for"),
            [
                "203.0.113.9, 10.0.0.1".to_owned(),
                "198.51.100.5, 192.0.2.1".to_owned()
            ]
        );
        assert_eq!(
            context.header("x-forwarded-for"),
            Some("203.0.113.9, 10.0.0.1"),
            "Header.Get keeps the first line"
        );

        let leftmost = crate::settings::TrustedProxyConfig {
            headers: vec!["X-Forwarded-For".to_owned()],
            use_leftmost_ip: true,
        };
        assert_eq!(
            context.real_ip(&leftmost),
            "198.51.100.5",
            "the last repetition is the one the nearest proxy appended"
        );

        let rightmost = crate::settings::TrustedProxyConfig {
            headers: vec!["x-forwarded-for".to_owned()],
            use_leftmost_ip: false,
        };
        assert_eq!(context.real_ip(&rightmost), "192.0.2.1");
    }

    /// Forwarded addresses are rendered like Go's
    /// `netip.Addr.StringExpanded`: IPv6 expands to all eight zero-padded
    /// groups, including an IPv4-mapped address (`core/event_request.go:66`).
    #[test]
    fn request_context_real_ip_expands_forwarded_ipv6() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "x-forwarded-for".to_owned(),
            "2001:db8::1, ::ffff:203.0.113.9".to_owned(),
        );
        let context = RequestContext::new(
            "GET",
            "/api/collections/posts/records",
            BTreeMap::new(),
            headers,
            BTreeMap::new(),
            Some("127.0.0.1".to_owned()),
            None,
        );

        let leftmost = crate::settings::TrustedProxyConfig {
            headers: vec!["x-forwarded-for".to_owned()],
            use_leftmost_ip: true,
        };
        assert_eq!(
            context.real_ip(&leftmost),
            "2001:0db8:0000:0000:0000:0000:0000:0001"
        );

        let rightmost = crate::settings::TrustedProxyConfig {
            headers: vec!["x-forwarded-for".to_owned()],
            use_leftmost_ip: false,
        };
        assert_eq!(
            context.real_ip(&rightmost),
            "0000:0000:0000:0000:0000:ffff:cb00:7109",
            "an IPv4-mapped address expands like StringExpanded, it is not unmapped"
        );
    }

    /// An entry that does not parse is skipped; an empty last repetition is
    /// skipped as a whole header; when nothing yields an address the
    /// connection address is the fallback (`core/event_request.go:46-75`).
    #[test]
    fn request_context_real_ip_skips_invalid_entries_and_empty_lines() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "x-forwarded-for".to_owned(),
            vec!["not-an-ip, also-bad".to_owned(), String::new()],
        );
        headers.insert("x-real-ip".to_owned(), vec!["192.0.2.7".to_owned()]);
        let context = RequestContext::new_with_header_values(
            "GET",
            "/api/collections/posts/records",
            BTreeMap::new(),
            headers,
            BTreeMap::new(),
            Some("127.0.0.1".to_owned()),
            None,
        );

        // The last X-Forwarded-For line is empty, so PocketBase moves on to the
        // next configured header instead of falling back to RemoteIP.
        let fallthrough = crate::settings::TrustedProxyConfig {
            headers: vec!["x-forwarded-for".to_owned(), "x-real-ip".to_owned()],
            use_leftmost_ip: true,
        };
        assert_eq!(context.real_ip(&fallthrough), "192.0.2.7");

        // Every entry of the only configured header is invalid: RemoteIP.
        let empty_second = RequestContext::new(
            "GET",
            "/api/collections/posts/records",
            BTreeMap::new(),
            BTreeMap::from([(
                "x-forwarded-for".to_owned(),
                "not-an-ip, also-bad".to_owned(),
            )]),
            BTreeMap::new(),
            Some("127.0.0.1".to_owned()),
            None,
        );
        let invalid = crate::settings::TrustedProxyConfig {
            headers: vec!["x-forwarded-for".to_owned()],
            use_leftmost_ip: false,
        };
        assert_eq!(
            empty_second.real_ip(&invalid),
            "127.0.0.1",
            "no parseable entry falls back to e.RemoteIP"
        );
    }

    /// PocketBase's file and realtime events embed `*RequestEvent`, so they
    /// expose the same `e.Request` and (Ferrobase extension) response slot as
    /// the record/collection/settings events (`core/events.go:418-437,474-514`).
    /// The three realtime events are chains with the handler's `e.Next()`
    /// switch: skipping the default is PocketBase parity, and a written
    /// response keeps its status/headers while `next()` appends the default
    /// body (see [`HookResponse`]).
    #[test]
    fn file_and_realtime_events_carry_the_request_and_response_slot() {
        let collection = Collection::new_base("docs_hook_dx");
        let context = Arc::new(RequestContext::new(
            "GET",
            "/api/files/docs_hook_dx/rec1/doc.txt",
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            Some("127.0.0.1".to_owned()),
            None,
        ));
        let file = FileRef::for_record("docs_hook_dx", "docs_hook_dx", "rec1");

        let mut file_event = FileEvent::download(file, collection.clone(), None);
        assert!(file_event.request().is_none());
        assert!(file_event.request_snapshot().is_none());
        assert!(file_event.outcome().skip_default, "no next() call yet");

        file_event = file_event.with_request(Some(Arc::clone(&context)));
        assert_eq!(
            file_event.request().map(RequestContext::path),
            Some("/api/files/docs_hook_dx/rec1/doc.txt")
        );
        assert_eq!(
            file_event.request_snapshot().map(RequestContext::path),
            file_event.request().map(RequestContext::path),
            "the response slot reports the same request as request()"
        );

        let payload: HookResponse = Arc::new(std::sync::Mutex::new("json"));
        ResponseSlot::set_response(&mut file_event, payload);
        assert!(
            ResponseSlot::take_response(&mut file_event).is_some(),
            "a file handler can answer the request itself"
        );
        assert!(ResponseSlot::take_response(&mut file_event).is_none());

        let mut connect = RealtimeConnectEvent::new("client-1", Vec::new());
        assert!(connect.request().is_none());
        assert!(connect.request_snapshot().is_none());
        assert!(connect.outcome().skip_default);
        connect = connect.with_request(Some(Arc::clone(&context)));
        assert!(connect.request_snapshot().is_some());
        connect.mark_next_called();
        assert!(
            !connect.outcome().skip_default,
            "the connect default (register and stream) runs after next()"
        );

        let mut subscribe = RealtimeSubscribeEvent::new("client-1", Vec::new());
        assert!(subscribe.request().is_none());
        assert!(subscribe.request_snapshot().is_none());
        assert!(
            subscribe.outcome().skip_default,
            "no next() call yet: applying the subscription list is skipped"
        );
        subscribe = subscribe.with_request(Some(Arc::clone(&context)));
        assert!(subscribe.request_snapshot().is_some());
        subscribe.mark_next_called();
        assert!(
            !subscribe.outcome().skip_default,
            "the subscribe default (apply the list) runs after next()"
        );

        let mut message = RealtimeMessageEvent::new("client-1", Vec::new(), "PB_CONNECT", "{}");
        assert!(message.request().is_none());
        assert!(message.request_snapshot().is_none());
        assert!(
            message.outcome().skip_default,
            "no next() call yet: the frame write is skipped"
        );
        message = message.with_request(Some(Arc::clone(&context)));
        assert!(message.request_snapshot().is_some());
        message.mark_next_called();
        assert!(
            !message.outcome().skip_default,
            "the message default (write the frame) runs after next()"
        );
    }

    /// Every response-slot impl answers `request_snapshot` from its `request`
    /// field (the macro-generated record/auth events included), while an event
    /// with no request keeps the trait default `None`.
    #[test]
    fn response_slot_impls_report_the_request_snapshot() {
        let collection = Collection::new_base("posts");
        let context = Arc::new(RequestContext::default());

        let record = RecordRequestEvent::new(
            collection.clone(),
            None,
            None,
            RecordRequestContext::default(),
        )
        .with_request(Some(Arc::clone(&context)));
        assert!(record.request_snapshot().is_some());

        let auth =
            RecordAuthRequestEvent::new(collection.clone(), None, RecordRequestContext::default())
                .with_request(Some(Arc::clone(&context)));
        assert!(auth.request_snapshot().is_some());

        let batch = BatchRequestEvent::new(Vec::new(), None, RecordRequestContext::default())
            .with_request(Some(Arc::clone(&context)));
        assert!(batch.request_snapshot().is_some());

        let outcome = HookOutcome {
            response: None,
            skip_default: false,
        };
        assert!(outcome.request_snapshot().is_none());
    }

    /// The generated `real_ip()` needs both halves of PocketBase's
    /// `RequestEvent`: the HTTP request and the `e.App` handle that owns the
    /// settings. A service-path event carries neither.
    #[test]
    fn request_events_expose_real_ip_only_with_a_request_and_an_app() {
        let collection = Collection::new_base("posts");
        let event =
            RecordRequestEvent::new(collection, None, None, RecordRequestContext::default());
        assert_eq!(event.real_ip(), None, "no HTTP request");

        let event = event.with_request(Some(Arc::new(RequestContext::default())));
        assert_eq!(
            event.real_ip(),
            None,
            "no app handle, so there is no settings snapshot to read"
        );
    }

    #[test]
    fn request_context_json_reports_a_missing_or_invalid_body() {
        let missing = RequestContext::default();
        let error = missing.json::<Value>().expect_err("no body snapshot");
        assert!(
            error.to_string().contains("body is not available"),
            "unexpected error: {error}"
        );

        let invalid = RequestContext::default().with_body("{".as_bytes().to_vec());
        assert!(invalid.json::<Value>().is_err());
    }

    #[test]
    fn request_context_store_is_request_scoped() {
        let context = Arc::new(RequestContext::default());
        assert_eq!(context.get("user"), None);
        context.set("user", serde_json::json!({"id": "u1"}));
        assert_eq!(context.get("user"), Some(serde_json::json!({"id": "u1"})));
        // The store lives behind the shared `Arc`, so a later handler sees the
        // value a previous one wrote.
        let shared = Arc::clone(&context);
        assert_eq!(shared.get("user"), Some(serde_json::json!({"id": "u1"})));
    }

    #[test]
    fn request_context_carries_staged_uploads() {
        let context = RequestContext::default().with_uploads(vec![UploadDescriptor::new(
            "a.txt",
            5,
            "text/plain",
        )]);
        assert_eq!(context.uploads().len(), 1);
        assert_eq!(context.uploads()[0].name, "a.txt");
        assert!(RequestContext::default().uploads().is_empty());
    }

    /// `find_uploaded_files` keys the staged parts by multipart field
    /// (PocketBase's `e.FindUploadedFiles`): every file of a multi-file field,
    /// in submission order, an empty list for an unknown field, and no match at
    /// all for a descriptor whose field is unknown.
    #[test]
    fn find_uploaded_files_matches_the_multipart_field() {
        let context = RequestContext::default().with_uploads(vec![
            UploadDescriptor::new("first.txt", 5, "text/plain").with_field("files"),
            UploadDescriptor::new("second.txt", 6, "text/plain").with_field("files"),
            UploadDescriptor::new("avatar.png", 7, "image/png").with_field("avatar"),
            UploadDescriptor::new("unknown.txt", 8, "text/plain"),
        ]);

        let files: Vec<&str> = context
            .find_uploaded_files("files")
            .iter()
            .map(|upload| upload.name.as_str())
            .collect();
        assert_eq!(
            files,
            vec!["first.txt", "second.txt"],
            "a multi-file field returns every part in submission order"
        );
        assert_eq!(
            context.find_uploaded_files("avatar").len(),
            1,
            "each field is looked up independently"
        );
        assert!(
            context.find_uploaded_files("unknown.txt").is_empty(),
            "the lookup is by field, not by filename"
        );
        assert!(
            context.find_uploaded_files("missing").is_empty(),
            "PocketBase returns http.ErrMissingFile; Ferrobase returns an empty list"
        );
        assert_eq!(
            context.uploads().last().expect("descriptor").field,
            None,
            "a descriptor without a field never matches a field lookup"
        );
    }

    /// `set_bytes` only replaces the bytes and their size: the multipart field
    /// and the filename stay untouched, so the sub-request still targets the
    /// same form field.
    #[test]
    fn upload_descriptor_set_bytes_preserves_the_multipart_field() {
        let mut upload = UploadDescriptor::new("a.txt", 5, "text/plain").with_field("files");
        upload
            .set_bytes(b"replaced")
            .expect("stage replacement bytes");
        assert_eq!(upload.field.as_deref(), Some("files"));
        assert_eq!(upload.name, "a.txt");
        assert_eq!(upload.size, 8);
        if let Some(path) = upload.temp_path.take() {
            std::fs::remove_file(path).expect("remove staged replacement");
        }
    }

    /// Every request-level event defaults to no HTTP request (the service path
    /// and direct construction) and accepts one through `with_request`.
    #[test]
    fn request_events_default_to_no_request_and_can_carry_one() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let context = Arc::new(RequestContext::new(
            "POST",
            "/api/collections/posts/records",
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            None,
            None,
        ));

        let record = RecordRequestEvent::new(
            collection.clone(),
            None,
            None,
            RecordRequestContext::default(),
        );
        assert!(record.request().is_none());
        let record = record.with_request(Some(Arc::clone(&context)));
        assert_eq!(record.request().map(RequestContext::method), Some("POST"));

        let settings = SettingsListRequestEvent::new(
            SharedSettings::default(),
            None,
            RecordRequestContext::default(),
        );
        assert!(settings.request().is_none());

        let batch = BatchRequestEvent::new(Vec::new(), None, RecordRequestContext::default());
        assert!(batch.request().is_none());

        let auth = RecordAuthRequestEvent::new(collection, None, RecordRequestContext::default());
        assert!(auth.request().is_none());
        let auth = auth.with_request(Some(context));
        assert_eq!(
            auth.request().map(RequestContext::path),
            Some("/api/collections/posts/records")
        );
    }

    /// `try_app` is the `?`-friendly twin of `app`: no handle is an error, not
    /// a panic, so a handler can choose between skipping and failing.
    #[test]
    fn try_app_reports_the_missing_handle() {
        let event = BackupEvent::new("archive.zip", BackupAction::Create);
        let message = event.try_app().unwrap_err().to_string();
        assert!(message.contains("BackupEvent"), "{message}");
        assert!(message.contains("no app handle"), "{message}");
    }

    /// `app_required` panics with the event name when no composition root
    /// installed a handle (the bare `App` construction used by the corpus).
    #[test]
    #[should_panic(expected = "no app handle installed")]
    fn app_required_panics_without_a_handle() {
        let event = BackupEvent::new("archive.zip", BackupAction::Create);
        let _ = event.app_required();
    }

    /// Both accessors resolve the installed handle to the same app.
    #[test]
    fn app_required_and_try_app_upgrade_the_installed_handle() {
        let dir =
            std::env::temp_dir().join(format!("ferrobase-core-event-app-{}", std::process::id()));
        let config = crate::config::Config::new(&dir, "127.0.0.1:0".parse().expect("addr"), true);
        let app = Arc::new(crate::App::new(config));
        app.install_self_handle(&app);

        let mut event = BackupEvent::new("archive.zip", BackupAction::Create);
        event.app = app.handle();
        assert!(Arc::ptr_eq(&event.app_required(), &app));
        assert!(Arc::ptr_eq(
            &event.try_app().expect("installed handle"),
            &app
        ));
    }

    /// The second panic arm distinguishes "handle present but app dropped".
    #[test]
    #[should_panic(expected = "already dropped app")]
    fn app_required_reports_a_dropped_app() {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-core-event-dropped-{}",
            std::process::id()
        ));
        let config = crate::config::Config::new(&dir, "127.0.0.1:0".parse().expect("addr"), true);
        let app = Arc::new(crate::App::new(config));
        app.install_self_handle(&app);
        let mut event = BackupEvent::new("archive.zip", BackupAction::Create);
        event.app = app.handle();
        drop(app);
        let _ = event.app_required();
    }

    /// `Original()` is opt-in: a create/no-snapshot event reads `None`, and an
    /// attached snapshot exposes both one field and the full row.
    #[test]
    fn record_event_exposes_the_pre_write_row() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title"));
        let mut record = Record::new(Arc::new(collection));
        record.set_id("post1");
        record.set("title", "new");

        let mut event = RecordEvent::new(
            record,
            None,
            RecordRequestContext::default(),
            RecordAction::Update,
        );
        assert!(event.original().is_none());
        assert_eq!(event.original_str("title"), None);
        assert!(event.original_json().is_none());

        let mut original = Record::new(Arc::new(event.record.collection().clone()));
        original.set_id("post1");
        original.set("title", "old");
        event.set_original(original);

        assert_eq!(event.original_str("title").as_deref(), Some("old"));
        assert_eq!(
            event.original_str("missing").as_deref(),
            Some(""),
            "missing fields read as the empty string, like PocketBase"
        );
        let json = event.original_json().expect("original json");
        assert_eq!(json["id"], serde_json::json!("post1"));
        assert_eq!(json["title"], serde_json::json!("old"));
    }
}
