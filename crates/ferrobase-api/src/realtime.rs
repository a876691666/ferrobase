//! `/api/realtime` SSE connect and subscription endpoints.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::{
    App, RealtimeConnectEvent, RealtimeMessageEvent, RealtimeSubscribeEvent, RequestContext,
};
use ferrobase_realtime::{
    AuthIdentity, BrokerError, CLIENT_IP_METADATA_KEY, Client, Message, MessageHook,
    MessageHookFuture, OAUTH2_SUBSCRIPTION_IP_METADATA_KEY, OAUTH2_TOPIC, RealtimeSse,
    SubscribeForm, ValidationError, sse_response_headers,
};
use http_body::Body as _;
use serde_json::json;

use crate::auth::AuthContext;
use crate::connection::{
    GO_MAX_POST_HANDLER_READ_BYTES, go_unsupported_body_limit, request_keep_alive,
};
use crate::error::ApiError;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Go's `net/http` `maxFormSize`: `request.ParseForm` reads at most
/// `maxFormSize + 1` bytes and rejects anything longer with
/// `http: POST too large`.
const FORM_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Dispatches GET (SSE), POST (subscribe) and OPTIONS.
pub(crate) async fn dispatch(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::GET => connect(State(app), request).await,
        Method::POST => subscribe(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

async fn connect(State(app): State<Arc<App>>, request: Request) -> Response {
    let client = Arc::new(Client::new());
    // PocketBase stores the connection IP so the OAuth2 redirect relay can
    // compare it with the redirect request IP.
    if let Some(ip) = crate::request_log::client_ip(&app, &request) {
        client.set_metadata(CLIENT_IP_METADATA_KEY, serde_json::json!(ip));
    }

    // PocketBase's `OnRealtimeConnectRequest`: the client exists, but it is not
    // registered and no SSE headers/frames have been produced yet. A hook error
    // aborts here, so the broker never sees the client.
    //
    // Registering the client and starting the stream is the chain's terminal
    // default (`apis/realtime.go:84` passes it as the one-off handler), so a
    // handler that returns without `next()` answers PocketBase's empty `200 OK`
    // and never connects. PocketBase handlers may subscribe the fresh client
    // before it is registered; the event exposes that mutable list, read at
    // `next()` time.
    let request_context = Arc::new(crate::request_context::from_request(&request, None));
    let mut event =
        RealtimeConnectEvent::new(client.id(), Vec::new()).with_request(Some(request_context));
    event.app = app.handle();
    let out: Arc<std::sync::Mutex<Option<Response>>> = Arc::new(std::sync::Mutex::new(None));
    let connect = Arc::new(std::sync::Mutex::new(Some((
        Arc::clone(&app),
        Arc::clone(&client),
    ))));
    let result = app
        .hooks()
        .on_realtime_connect
        .trigger_chain(&mut event, {
            let out = Arc::clone(&out);
            let connect = Arc::clone(&connect);
            move |event: &mut RealtimeConnectEvent| {
                let out = Arc::clone(&out);
                let connect = connect.lock().unwrap().take();
                Box::pin(async move {
                    // PocketBase always runs the register-and-stream default
                    // after `e.Next()` (`apis/realtime.go:84`); a handler
                    // response written first keeps its status/headers and the
                    // SSE stream is appended after it (Go's `net/http`).
                    if let Some((app, client)) = connect {
                        // The message frames inherit the connect event's
                        // request snapshot (PocketBase keeps `ce.RequestEvent`
                        // for every `msgEvent`), read at `next()` time so a
                        // handler replacement is honoured.
                        let response = connect_default(
                            app,
                            client,
                            event.subscriptions.clone(),
                            event.request.clone(),
                        )
                        .await;
                        *out.lock().unwrap() = Some(response);
                    }
                    Ok(())
                })
            }
        })
        .await;
    if let Err(error) = result {
        tracing::warn!(%error, "realtime connect hook failed");
        // `apis/realtime.go:84` returns the raw hook error, which the router
        // maps to the generic `400`. Anything already written wins over that
        // error: Go's `ErrorHandler` returns early on `Written()`
        // (`tools/router/router.go:166`) because the bytes are on the wire and
        // cannot be recalled. That includes the register-and-stream default: a
        // handler that calls `next()` and only then returns an error has
        // already registered the client and queued the SSE stream, so both
        // responses merge in write order before the envelope is considered
        // (dropping the stream body still unregisters the client).
        let hook_response = crate::hook_errors::response_override(&mut event);
        let default_response = out.lock().unwrap().take();
        if let Some(response) =
            crate::hook_response::merge_default_response(hook_response, default_response)
        {
            return response;
        }
        return hook_error_envelope(error).into_response();
    }
    // PocketBase always runs the register-and-stream default after `e.Next()`;
    // a handler response written first keeps its status/headers and the SSE
    // stream is appended after it, Go's `net/http` write order.
    let hook_response = crate::hook_errors::response_override(&mut event);
    let default_response = out.lock().unwrap().take();
    crate::hook_response::merge_default_response(hook_response, default_response)
        .unwrap_or_else(crate::record_hooks::default_skipped_response)
}

/// Registers the realtime client and builds the SSE response.
///
/// This is PocketBase's `OnRealtimeConnectRequest` default body: register the
/// client on the broker, queue `PB_CONNECT` and return the SSE stream with its
/// headers. Kept as a free function so the chain terminal can own its inputs.
async fn connect_default(
    app: Arc<App>,
    client: Arc<Client>,
    subscriptions: Vec<String>,
    request: Option<Arc<RequestContext>>,
) -> Response {
    if !subscriptions.is_empty() {
        client.subscribe(subscriptions.iter().map(String::as_str));
    }

    match RealtimeSse::connect(app.realtime_broker(), client) {
        Ok(stream) => {
            let stream = install_message_hook(Arc::clone(&app), stream, request);
            let mut response = Response::new(stream.into_body());
            *response.status_mut() = StatusCode::OK;
            *response.headers_mut() = sse_response_headers();
            response
        }
        Err(error) => {
            tracing::error!(%error, "failed to initialize realtime SSE stream");
            ApiError::internal("Failed to initialize SSE connection.").into_response()
        }
    }
}

/// Installs the `on_realtime_message` interceptor on an SSE stream.
///
/// The no-hook path returns the untouched [`RealtimeSse`], preserving the exact
/// wire bytes and cost. When the slot has a handler, every outgoing frame
/// (`PB_CONNECT` included, like PocketBase) is routed through the chain: the
/// handler may rewrite the event name or payload, and **writing the frame is
/// the chain's terminal default**. A handler that returns without
/// `event.next()` therefore drops that frame (PocketBase never reaches
/// `Message.WriteSSE`) while the connection stays open; one that calls `next()`
/// sends the possibly rewritten frame. An error closes the stream without
/// writing the frame, like PocketBase's message-send abort path.
fn install_message_hook(
    app: Arc<App>,
    stream: RealtimeSse,
    request: Option<Arc<RequestContext>>,
) -> RealtimeSse {
    if app.hooks().on_realtime_message.is_empty() {
        return stream;
    }

    let hook: MessageHook = Arc::new(move |client, message| {
        let app = Arc::clone(&app);
        // PocketBase's message event embeds the connect event's
        // `*RequestEvent` (`apis/realtime.go:101-102`), so every frame of the
        // stream carries the originating HTTP request snapshot.
        let request = request.clone();
        let future: MessageHookFuture = Box::pin(async move {
            let mut subscriptions: Vec<String> = client.subscriptions().into_keys().collect();
            subscriptions.sort();

            let mut event = RealtimeMessageEvent::new(
                client.id(),
                subscriptions,
                message.name,
                String::from_utf8_lossy(&message.data).into_owned(),
            )
            .with_request(request);
            event.app = app.handle();
            // The default body is the frame write: it stores the frame the
            // stream should emit, so a stopped chain (no `next()`) leaves the
            // slot empty and the frame is dropped.
            let frame: Arc<std::sync::Mutex<Option<Message>>> =
                Arc::new(std::sync::Mutex::new(None));
            let frame_out = Arc::clone(&frame);
            app.hooks()
                .on_realtime_message
                .trigger_chain(&mut event, move |event: &mut RealtimeMessageEvent| {
                    let frame = Arc::clone(&frame_out);
                    Box::pin(async move {
                        *frame.lock().unwrap() = Some(Message::new(
                            event.name.clone(),
                            event.message.clone().into_bytes(),
                        ));
                        Ok(())
                    })
                })
                .await
                .map_err(|error| error.to_string())?;

            Ok(frame
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take())
        });
        future
    });

    stream.with_message_hook(hook)
}

/// Maps a rejected connect/subscribe hook to PocketBase's generic `400`.
///
/// Go's realtime handlers return the raw `OnRealtime*` error; the router wraps
/// non-API errors in `NewBadRequestError("", err)`, which yields the generic
/// message with an empty `data` object. A typed `Error::Api` from the handler is
/// rendered verbatim by the shared hook-error mapping.
fn hook_error_envelope(error: ferrobase_core::Error) -> ApiError {
    crate::hook_errors::hook_error(crate::hook_errors::HookStage::Request, &error)
}

async fn subscribe(State(app): State<Arc<App>>, request: Request) -> Response {
    let auth = request.extensions().get::<AuthContext>().cloned();
    // Captured before the request body is consumed.
    let client_ip = crate::request_log::client_ip(&app, &request);
    // PocketBase's subscribe event embeds the live `*RequestEvent`
    // (`core/events.go:508-513`); snapshot it before `read_subscribe_form`
    // consumes the request.
    let request_context = Arc::new(crate::request_context::from_request(&request, None));
    // Per-connection abort handle, installed by `abort_aware_make_service`
    // (plain HTTP) or `abort_aware_acceptor` (TLS). Absent when the router is
    // driven through `oneshot` (unit tests).

    let form = match read_subscribe_form(request).await {
        Ok(form) => form,
        // Go leaves the unsupported payload unread; `net/http` closes the
        // connection while the body is still in flight, so the client observes
        // a reset instead of the 400 body. Abort the socket before hyper runs
        // its graceful write shutdown, otherwise the 400 would still be
        // delivered whenever hyper had already buffered the payload.
        Err(ReadFormError::Abort) => {
            // Go writes the generic 400 and then closes the connection even
            // when the unread payload forces an RST. Do not abort before the
            // response: raw clients (curl, Go's own client) still receive the
            // 400, and only a capture that discards buffered bytes sees status 0.
            let mut response = bad_request().into_response();
            response.headers_mut().insert(
                axum::http::header::CONNECTION,
                axum::http::HeaderValue::from_static("close"),
            );
            return response;
        }
        // The payload was rejected after reading it, but the unread remainder
        // is larger than Go's `maxPostHandlerReadBytes`: `net/http` answers
        // with `Connection: close` and drops the rest of the payload.
        Err(ReadFormError::Close) => {
            let mut response = bad_request().into_response();
            response.headers_mut().insert(
                axum::http::header::CONNECTION,
                axum::http::HeaderValue::from_static("close"),
            );
            return response;
        }
        Err(ReadFormError::BadRequest) => return bad_request().into_response(),
    };

    let validated = match form.into_validated() {
        Ok(form) => form,
        Err(error) => return validation_error(error).into_response(),
    };

    let broker = app.realtime_broker();
    // PocketBase resolves the client and checks the auth transition before it
    // builds the subscribe event, so 404/403 keep their exact envelopes and do
    // not observe a hook.
    let client = match broker.client_by_id(validated.client_id()) {
        Ok(client) => client,
        Err(BrokerError::ClientNotFound { .. }) => {
            return ApiError::new(
                StatusCode::NOT_FOUND,
                "Missing or invalid client id.",
                json!({}),
            )
            .into_response();
        }
        Err(error) => {
            tracing::warn!(%error, "realtime subscription client lookup failed");
            return ApiError::internal("Something went wrong while processing your request.")
                .into_response();
        }
    };
    let auth_identity = auth
        .as_ref()
        .map(|auth| AuthIdentity::new(auth.record.collection_id.clone(), auth.record.id.clone()));
    if !client.can_switch_auth(auth_identity.as_ref()) {
        return ApiError::forbidden(
            "The current and the previous request authorization don't match.",
        )
        .into_response();
    }

    // PocketBase's `OnRealtimeSubscribeRequest`: the submitted list has been
    // validated but has not replaced the client's subscriptions yet. A handler
    // may rewrite the list; an error aborts before anything is applied. Applying
    // the list is the chain's terminal default, so a handler that returns
    // without `event.next()` leaves the client untouched and answers Go's
    // un-written `200 OK` (PocketBase's one-off default never runs).
    let mut event = RealtimeSubscribeEvent::new(client.id(), validated.subscriptions().to_vec())
        .with_request(Some(request_context));
    event.app = app.handle();
    let out: Arc<std::sync::Mutex<Option<Response>>> = Arc::new(std::sync::Mutex::new(None));
    let result = app
        .hooks()
        .on_realtime_subscribe
        .trigger_chain(&mut event, {
            let broker = Arc::clone(&broker);
            let client = Arc::clone(&client);
            let auth_identity = auth_identity.clone();
            let client_ip = client_ip.clone();
            let out = Arc::clone(&out);
            move |event: &mut RealtimeSubscribeEvent| {
                let broker = Arc::clone(&broker);
                let client = Arc::clone(&client);
                let auth_identity = auth_identity.clone();
                let client_ip = client_ip.clone();
                let out = Arc::clone(&out);
                Box::pin(async move {
                    let subscriptions = event.subscriptions.clone();

                    // Store the IP of the first `@oauth2` subscription request
                    // so the redirect relay can fall back to it when the
                    // connection IP changed (PocketBase
                    // `realtimeSetSubscriptions`). Use the hook-mutated list,
                    // matching the list the broker is about to apply.
                    if subscriptions.len() == 1
                        && subscriptions[0] == OAUTH2_TOPIC
                        && client.subscription_count() == 0
                        && let Some(ip) = client_ip
                    {
                        client.set_metadata(OAUTH2_SUBSCRIPTION_IP_METADATA_KEY, json!(ip));
                    }

                    let response = match broker.update_subscriptions(
                        client.id(),
                        &subscriptions,
                        auth_identity,
                    ) {
                        // The broker stored the new auth identity (or cleared it
                        // for a guest request); per-subscription access checks
                        // read it directly.
                        Ok(()) => StatusCode::NO_CONTENT.into_response(),
                        Err(BrokerError::ClientNotFound { .. }) => ApiError::new(
                            StatusCode::NOT_FOUND,
                            "Missing or invalid client id.",
                            json!({}),
                        )
                        .into_response(),
                        Err(BrokerError::AuthMismatch) => ApiError::forbidden(
                            "The current and the previous request authorization don't match.",
                        )
                        .into_response(),
                        Err(error) => {
                            tracing::warn!(%error, "realtime subscription update failed");
                            ApiError::internal(
                                "Something went wrong while processing your request.",
                            )
                            .into_response()
                        }
                    };
                    *out.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(response);
                    Ok(())
                })
            }
        })
        .await;
    if let Err(error) = result {
        tracing::warn!(%error, "realtime subscribe hook failed");
        // `apis/realtime.go:222` returns the raw hook error, which the router
        // maps to the generic `400`. Anything already written wins over that
        // error: Go's `ErrorHandler` returns early on `Written()`
        // (`tools/router/router.go:166`) because the bytes are on the wire and
        // cannot be recalled. That includes the list-apply default: a handler
        // that calls `next()` and only then returns an error has already
        // applied the (hook-mutated) subscriptions, so both responses merge in
        // write order before the envelope is considered.
        let hook_response = crate::hook_errors::response_override(&mut event);
        let default_response = out
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(response) =
            crate::hook_response::merge_default_response(hook_response, default_response)
        {
            return response;
        }
        return hook_error_envelope(error).into_response();
    }
    // PocketBase always applies the (hook-mutated) list after `e.Next()`, even
    // when the handler wrote a response: the handler's status/headers win and
    // the default body (`204` on success, an error envelope otherwise) is
    // appended after it, Go's `net/http` write order.
    let hook_response = crate::hook_errors::response_override(&mut event);
    let default_response = out
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    crate::hook_response::merge_default_response(hook_response, default_response)
        .unwrap_or_else(crate::record_hooks::default_skipped_response)
}

enum ReadFormError {
    /// The request was read (or fits Go's read buffer) and the generic 400 must
    /// be returned on a healthy connection.
    BadRequest,
    /// Go never reads this payload: it is still unread when `net/http` closes
    /// the connection, so the peer observes a reset (or a bare EOF on platforms
    /// where the abort cannot be turned into an RST) instead of the 400.
    Abort,
    /// Go reads the payload but leaves more than `maxPostHandlerReadBytes`
    /// unread; it answers 400 with `Connection: close` and drops the rest.
    Close,
}

/// Binds `POST /api/realtime`'s body like Go's `e.BindBody(form)`:
///
/// - an empty body (`Content-Length: 0`) leaves the zero-value form, so
///   validation rejects the missing `clientId`;
/// - `application/json` uses case-insensitive field names;
/// - `application/x-www-form-urlencoded` and `multipart/form-data` bind the
///   form tags, with repeated `subscriptions` fields collected in order;
/// - any other content type is a 400, like Go's `ErrUnsupportedContentType` —
///   with Go's exact transport boundary (see [`read_unsupported`]).
async fn read_subscribe_form(request: Request) -> Result<SubscribeForm, ReadFormError> {
    use axum::http::header;

    // Go keeps the connection alive for HTTP/1.1 unless the client asked for
    // `Connection: close`; the body handling after a rejected payload depends
    // on it (see `read_unsupported` and the urlencoded branch below).
    let keep_alive = request_keep_alive(&request);

    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let content_length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    // Go treats a missing `Content-Length` on an HTTP/1 request as an empty
    // body (`Request.ContentLength == 0`), which makes `BindBody` a no-op.
    let chunked = request.headers().contains_key(header::TRANSFER_ENCODING);
    let empty_body = content_length == Some(0)
        || (content_length.is_none() && !chunked && request.body().size_hint().exact() == Some(0));

    if empty_body {
        return Ok(SubscribeForm::default());
    }

    if content_type.starts_with("multipart/form-data") {
        return read_multipart_form(request)
            .await
            .map_err(|()| ReadFormError::BadRequest);
    }

    if !content_type.starts_with("application/json")
        && !content_type.starts_with("application/x-www-form-urlencoded")
    {
        return read_unsupported(request, keep_alive).await;
    }

    if content_type.starts_with("application/json") {
        let body = to_bytes(request.into_body(), MAX_BODY_BYTES)
            .await
            .map_err(|_| ReadFormError::BadRequest)?;
        return SubscribeForm::from_json(&body).map_err(|_| ReadFormError::BadRequest);
    }

    // `application/x-www-form-urlencoded`: Go's `ParseForm` reads at most
    // `maxFormSize + 1` bytes. A body of exactly 10 MiB + 1 is fully consumed
    // and answered with the generic 400; anything longer leaves the rest
    // unread. What happens to that remainder is the same `net/http`
    // post-handler drain rule as for unsupported bodies: on a keep-alive
    // connection up to `maxPostHandlerReadBytes` are drained (400, reusable),
    // a larger remainder forces `Connection: close`; on a `Connection: close`
    // request the connection is aborted like before.
    read_form_urlencoded(request, keep_alive).await
}

/// Applies Go's `request.ParseForm` (`maxFormSize` = 10 MiB) and the
/// `net/http` post-handler drain rules for the unread remainder.
async fn read_form_urlencoded(
    request: Request,
    keep_alive: bool,
) -> Result<SubscribeForm, ReadFormError> {
    use axum::http::header;
    use http_body_util::BodyExt as _;

    let content_length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());

    if !keep_alive {
        let (body, exceeded) = read_body_until(request.into_body(), FORM_MAX_BYTES + 1).await?;
        if exceeded {
            return Err(ReadFormError::Abort);
        }
        if body.len() > FORM_MAX_BYTES {
            return Err(ReadFormError::BadRequest);
        }
        return Ok(SubscribeForm::from_pairs(&parse_urlencoded(&body)));
    }

    // Declared length: Go knows the unread remainder up front, so it can skip
    // the drain entirely when it exceeds the tolerance.
    if let Some(length) = content_length {
        let length = usize::try_from(length).unwrap_or(usize::MAX);
        if length <= FORM_MAX_BYTES {
            let body = to_bytes(request.into_body(), FORM_MAX_BYTES + 1)
                .await
                .map_err(|_| ReadFormError::BadRequest)?;
            return Ok(SubscribeForm::from_pairs(&parse_urlencoded(&body)));
        }
        let remainder = length.saturating_sub(FORM_MAX_BYTES + 1);
        if remainder > GO_MAX_POST_HANDLER_READ_BYTES {
            return Err(ReadFormError::Close);
        }
        // Drain the remainder so the connection stays reusable, then answer
        // Go's generic 400 (`http: POST too large`).
        let (_, exceeded) = read_body_until(
            request.into_body(),
            FORM_MAX_BYTES + 1 + GO_MAX_POST_HANDLER_READ_BYTES,
        )
        .await?;
        if exceeded {
            return Err(ReadFormError::Close);
        }
        return Err(ReadFormError::BadRequest);
    }

    // Chunked/unknown length: `ParseForm` stops after `maxFormSize + 1` bytes;
    // `net/http` then drains up to another `maxPostHandlerReadBytes`.
    let mut total = 0usize;
    let mut body = Vec::new();
    let mut frames = request.into_body();
    while let Some(frame) = frames.frame().await {
        let frame = frame.map_err(|_| ReadFormError::BadRequest)?;
        let Some(chunk) = frame.data_ref() else {
            continue;
        };
        if total <= FORM_MAX_BYTES {
            body.extend_from_slice(chunk);
        }
        total = total.saturating_add(chunk.len());
        if total > FORM_MAX_BYTES + 1 + GO_MAX_POST_HANDLER_READ_BYTES {
            return Err(ReadFormError::Close);
        }
    }
    if total <= FORM_MAX_BYTES {
        return Ok(SubscribeForm::from_pairs(&parse_urlencoded(&body)));
    }
    Err(ReadFormError::BadRequest)
}

/// Reproduces Go's `ErrUnsupportedContentType` transport boundary.
///
/// Go's `BindBody` rejects the content type without reading the body. Its
/// `net/http` connection owns a 4 KiB `bufio.Reader`, filled once while the
/// request head is parsed; everything that arrives in that read is already out
/// of the kernel socket buffer, so closing the connection is a graceful FIN.
/// Body bytes beyond the buffer stay unread, so the close is an RST and the
/// client never sees the 400. The boundary is therefore exactly
/// `4096 - request_head_len`.
///
/// For bodies that fit we drain them and answer Go's generic 400. For anything
/// larger we abort before the payload is consumed (Go never reads it either).
async fn read_unsupported(
    request: Request,
    keep_alive: bool,
) -> Result<SubscribeForm, ReadFormError> {
    use axum::http::header;

    let content_length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let chunked = request.headers().contains_key(header::TRANSFER_ENCODING);
    let Some(buffer_limit) = go_unsupported_body_limit(&request) else {
        // HTTP/2 has no shared 4 KiB read buffer; Go answers on the stream and
        // hyper resets the stream when the unread body is dropped.
        return Err(ReadFormError::BadRequest);
    };

    if keep_alive {
        // `net/http` keeps the connection: after the 400 it drains up to
        // `maxPostHandlerReadBytes` of the unread body, which is enough to
        // reuse the connection. Only a larger remainder is dropped.
        // (PocketBase's middleware leaves one byte accounted for differently,
        // so the measured inclusive limit is Go's `maxPostHandlerReadBytes`.)
        if content_length.is_some_and(|length| length > GO_MAX_POST_HANDLER_READ_BYTES as u64) {
            return Err(ReadFormError::Close);
        }
        let (_body, exceeded) =
            read_body_until(request.into_body(), GO_MAX_POST_HANDLER_READ_BYTES).await?;
        return if exceeded {
            Err(ReadFormError::Close)
        } else {
            Err(ReadFormError::BadRequest)
        };
    }

    // Chunked bodies take Go's `doEarlyClose` path even when the connection is
    // closing: the request body has a trailer (`body.hdr != nil`), so
    // `net/http` drains up to `maxPostHandlerReadBytes` and the 400 is
    // delivered for every probed size (the remainder, if any, is closed
    // afterwards). Drain the same amount so the response is written before the
    // socket goes away.
    if chunked {
        let (_body, _exceeded) =
            read_body_until(request.into_body(), GO_MAX_POST_HANDLER_READ_BYTES).await?;
        return Err(ReadFormError::Close);
    }

    // `Connection: close` with a `Content-Length` body: Go closes the
    // connection with the body unread, so only a payload that fits the 4 KiB
    // request buffer is drained and gets the 400; larger payloads abort (the
    // client sees no HTTP response).
    if content_length.is_some_and(|length| length > buffer_limit as u64) {
        return Err(ReadFormError::Abort);
    }
    let (_body, exceeded) = read_body_until(request.into_body(), buffer_limit).await?;
    if exceeded {
        Err(ReadFormError::Abort)
    } else {
        Err(ReadFormError::BadRequest)
    }
}

/// Reads `body` until EOF or until more than `limit` bytes are available.
///
/// Returns the bytes read so far and whether the body exceeded `limit`. The
/// body is not drained further once the limit is crossed: the caller aborts the
/// connection instead (matching Go, which also leaves the payload unread).
async fn read_body_until(mut body: Body, limit: usize) -> Result<(Vec<u8>, bool), ReadFormError> {
    use http_body_util::BodyExt;

    let mut data = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| ReadFormError::BadRequest)?;
        let Some(chunk) = frame.data_ref() else {
            continue;
        };
        if data.len().saturating_add(chunk.len()) > limit {
            return Ok((data, true));
        }
        data.extend_from_slice(chunk);
    }
    Ok((data, false))
}

async fn read_multipart_form(request: Request) -> Result<SubscribeForm, ()> {
    use axum::extract::{FromRequest, Multipart};

    let mut multipart = Multipart::from_request(request, &())
        .await
        .map_err(|_| ())?;
    let mut pairs = Vec::new();

    while let Some(field) = multipart.next_field().await.map_err(|_| ())? {
        let Some(name) = field.name().map(str::to_owned) else {
            continue;
        };
        if field.file_name().is_some() {
            // The realtime form has no file fields; drain and ignore.
            let _ = field.bytes().await.map_err(|_| ())?;
            continue;
        }
        let value = field.text().await.map_err(|_| ())?;
        pairs.push((name, value));
    }

    Ok(SubscribeForm::from_pairs(&pairs))
}

/// Minimal `application/x-www-form-urlencoded` decoder (Go's `ParseForm`).
fn parse_urlencoded(body: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(body);

    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

/// Decodes `%XX` escapes and `+` in a form component.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16);
                let low = (bytes[index + 2] as char).to_digit(16);
                match (high, low) {
                    (Some(high), Some(low)) => {
                        out.push((high * 16 + low) as u8);
                        index += 3;
                    }
                    _ => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }

    String::from_utf8_lossy(&out).into_owned()
}

fn bad_request() -> ApiError {
    ApiError::bad_request("Something went wrong while processing your request.")
}

fn validation_error(error: ValidationError) -> ApiError {
    let field = error.field();
    let mut item = serde_json::Map::new();
    item.insert("code".to_owned(), json!(error.code()));
    item.insert("message".to_owned(), json!(error.message()));
    if let Some((min, max)) = error.length_bounds() {
        item.insert("params".to_owned(), json!({ "max": max, "min": min }));
    }
    let item = serde_json::Value::Object(item);

    let data = match error.index() {
        Some(index) => json!({ field: { index.to_string(): item } }),
        None => json!({ field: item }),
    };

    ApiError::new(
        StatusCode::BAD_REQUEST,
        "Something went wrong while processing your request.",
        data,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use ferrobase_core::ChainEvent;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use crate::router;

    async fn test_app() -> App {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-realtime-{}-{}-{}",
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
        app
    }

    async fn test_router() -> axum::Router {
        router(Arc::new(test_app().await))
    }

    /// Opens a realtime connection through the router and returns the live body
    /// (which keeps the client registered) plus the id from `PB_CONNECT`.
    async fn open_connection(router: &axum::Router) -> (Body, String) {
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/realtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let frame = next_frame(&mut body).await;
        let client_id = frame_client_id(&frame);
        (body, client_id)
    }

    /// Reads one SSE frame as text, failing on timeout or a closed body.
    async fn next_frame(body: &mut Body) -> String {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .expect("frame timeout")
            .expect("frame")
            .expect("frame payload");
        String::from_utf8_lossy(&frame.into_data().expect("data frame")).into_owned()
    }

    /// Reads the next frame, returning `None` when the body ended.
    async fn next_frame_or_end(body: &mut Body) -> Option<String> {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .expect("frame timeout")?;
        let frame = frame.expect("frame payload");
        Some(String::from_utf8_lossy(&frame.into_data().expect("data frame")).into_owned())
    }

    fn frame_client_id(frame: &str) -> String {
        let data = frame
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .expect("data line");
        let value: serde_json::Value = serde_json::from_str(data).expect("connect payload");
        value["clientId"].as_str().expect("client id").to_owned()
    }

    async fn post_subscription_update(
        router: &axum::Router,
        client_id: &str,
        subscriptions: &[&str],
    ) -> (StatusCode, serde_json::Value) {
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "clientId": client_id,
                            "subscriptions": subscriptions,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(&bytes).unwrap_or_default()
        };
        (status, value)
    }

    fn sorted_subscriptions(client: &Client) -> Vec<String> {
        let mut subscriptions: Vec<String> = client.subscriptions().into_keys().collect();
        subscriptions.sort();
        subscriptions
    }

    #[tokio::test]
    async fn connect_returns_sse_headers() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/realtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");
    }

    #[tokio::test]
    async fn connect_emits_pb_connect_frame() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/realtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let mut body = response.into_body();
        let text = next_frame(&mut body).await;
        let client_id = frame_client_id(&text);

        // With no message hook the frame must keep PocketBase's exact bytes.
        assert_eq!(
            text,
            format!("id:{client_id}\nevent:PB_CONNECT\ndata:{{\"clientId\":\"{client_id}\"}}\n\n")
        );
    }

    #[tokio::test]
    async fn connect_hook_fires_once_before_registration() {
        let mut app = test_app().await;
        type Seen = Arc<std::sync::Mutex<Vec<(String, Vec<String>)>>>;
        let seen: Seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_hook = Arc::clone(&seen);
        app.hooks_mut().on_realtime_connect.bind(move |event| {
            let seen = Arc::clone(&seen_hook);
            Box::pin(async move {
                seen.lock()
                    .unwrap()
                    .push((event.client_id.clone(), event.subscriptions.clone()));
                // The connect default (register + stream) is the chain terminal.
                event.next().await
            })
        });

        let app = Arc::new(app);
        let router = router(Arc::clone(&app));
        let (_body, client_id) = open_connection(&router).await;

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, client_id);
        assert!(seen[0].1.is_empty());
        assert!(app.realtime_broker().contains(&client_id));
    }

    #[tokio::test]
    async fn connect_hook_error_maps_to_the_pb_400_envelope_and_registers_nothing() {
        let mut app = test_app().await;
        app.hooks_mut()
            .on_realtime_connect
            .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("blocked")) }));

        let app = Arc::new(app);
        let response = router(Arc::clone(&app))
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/realtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["message"], crate::hook_errors::GENERIC_HOOK_MESSAGE);
        assert_eq!(value["data"], json!({}));
        assert_eq!(app.realtime_broker().total_clients(), 0);
    }

    #[tokio::test]
    async fn subscribe_hook_next_applies_the_replacement_list() {
        let mut app = test_app().await;
        type Seen = Arc<std::sync::Mutex<Vec<(String, Vec<String>)>>>;
        let seen: Seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_hook = Arc::clone(&seen);
        app.hooks_mut().on_realtime_subscribe.bind(move |event| {
            let seen = Arc::clone(&seen_hook);
            Box::pin(async move {
                seen.lock()
                    .unwrap()
                    .push((event.client_id.clone(), event.subscriptions.clone()));
                event.subscriptions = vec!["hooked/one".to_owned(), "hooked/two".to_owned()];
                // Applying the list is the chain default: `next()` runs it.
                event.next().await
            })
        });

        let app = Arc::new(app);
        let router = router(Arc::clone(&app));
        let (_body, client_id) = open_connection(&router).await;

        let (status, _) = post_subscription_update(&router, &client_id, &["users/rec1"]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, client_id);
        assert_eq!(seen[0].1, vec!["users/rec1".to_owned()]);

        let client = app
            .realtime_broker()
            .client_by_id(&client_id)
            .expect("registered client");
        assert_eq!(
            sorted_subscriptions(&client),
            vec!["hooked/one".to_owned(), "hooked/two".to_owned()]
        );
        assert!(!client.has_subscription("users/rec1"));
    }

    /// A handler that returns without `next()` stops the chain: the submitted
    /// (or hook-rewritten) list is **not** applied and the endpoint answers Go's
    /// un-written empty `200 OK` instead of the default `204 No Content`.
    #[tokio::test]
    async fn subscribe_without_next_leaves_the_subscriptions_untouched() {
        let mut app = test_app().await;
        app.hooks_mut().on_realtime_subscribe.bind(|event| {
            // A rewrite that must never reach the broker.
            event.subscriptions = vec!["hooked/one".to_owned(), "hooked/two".to_owned()];
            Box::pin(async { Ok(()) })
        });

        let app = Arc::new(app);
        let router = router(Arc::clone(&app));
        let (_body, client_id) = open_connection(&router).await;
        let client = app
            .realtime_broker()
            .client_by_id(&client_id)
            .expect("registered client");
        client.subscribe(["keep/one"]);

        let (status, value) = post_subscription_update(&router, &client_id, &["users/rec1"]).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a stopped chain answers 200, not the default 204"
        );
        assert_eq!(value, json!({}), "the stopped chain writes no body");
        assert_eq!(
            sorted_subscriptions(&client),
            vec!["keep/one".to_owned()],
            "the submitted list must not replace the existing subscriptions"
        );
        assert!(!client.has_subscription("users/rec1"));
        assert!(!client.has_subscription("hooked/one"));
    }

    #[tokio::test]
    async fn subscribe_hook_error_preserves_the_existing_subscriptions_and_status() {
        let mut app = test_app().await;
        app.hooks_mut()
            .on_realtime_subscribe
            .bind(|_| Box::pin(async { Err(ferrobase_core::hooks::hook_error("blocked")) }));

        let app = Arc::new(app);
        let router = router(Arc::clone(&app));
        let (_body, client_id) = open_connection(&router).await;
        let client = app
            .realtime_broker()
            .client_by_id(&client_id)
            .expect("registered client");
        client.subscribe(["keep/one"]);

        let (status, value) = post_subscription_update(&router, &client_id, &["users/rec1"]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["message"], crate::hook_errors::GENERIC_HOOK_MESSAGE);
        assert_eq!(value["data"], json!({}));
        assert_eq!(sorted_subscriptions(&client), vec!["keep/one".to_owned()]);
        assert!(app.realtime_broker().contains(&client_id));
    }

    #[tokio::test]
    async fn subscribe_hook_is_not_reached_for_an_unknown_client() {
        let mut app = test_app().await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        app.hooks_mut().on_realtime_subscribe.bind(move |_| {
            calls_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        });

        let router = router(Arc::new(app));
        let (status, value) = post_subscription_update(&router, "nope", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["message"], "Missing or invalid client id.");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn message_hook_can_rewrite_outgoing_broker_messages() {
        let mut app = test_app().await;
        type Seen = Arc<std::sync::Mutex<Vec<(String, String, String, Vec<String>)>>>;
        let seen: Seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_hook = Arc::clone(&seen);
        app.hooks_mut().on_realtime_message.bind(move |event| {
            let seen = Arc::clone(&seen_hook);
            Box::pin(async move {
                seen.lock().unwrap().push((
                    event.name.clone(),
                    event.message.clone(),
                    event.client_id.clone(),
                    event.subscriptions.clone(),
                ));
                // Leave PB_CONNECT untouched and rewrite the broadcast frame.
                if event.name != ferrobase_realtime::PB_CONNECT {
                    event.name = "renamed".to_owned();
                    event.message = "rewritten".to_owned();
                }
                // Writing the (rewritten) frame is the chain default.
                event.next().await
            })
        });

        let app = Arc::new(app);
        let router = router(Arc::clone(&app));
        let (mut body, client_id) = open_connection(&router).await;

        let (status, _) = post_subscription_update(&router, &client_id, &["users/rec1"]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        app.realtime_broker().broadcast("users/rec1?", "original");
        let frame = next_frame(&mut body).await;
        assert_eq!(
            frame,
            format!("id:{client_id}\nevent:renamed\ndata:rewritten\n\n")
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, ferrobase_realtime::PB_CONNECT);
        assert_eq!(seen[0].2, client_id);
        assert_eq!(seen[1].0, "users/rec1");
        assert_eq!(seen[1].1, "original");
        assert_eq!(seen[1].2, client_id);
        assert_eq!(seen[1].3, vec!["users/rec1".to_owned()]);
    }

    /// A message handler that returns without `next()` drops that frame: it is
    /// never written to the stream, the connection stays open, and the next
    /// delivered frame is the one whose handler called `next()`.
    #[tokio::test]
    async fn message_without_next_drops_the_frame() {
        let mut app = test_app().await;
        app.hooks_mut().on_realtime_message.bind(|event| {
            Box::pin(async move {
                if event.name == "skip/me" {
                    // No `next()`: the default frame write must not run.
                    Ok(())
                } else {
                    event.next().await
                }
            })
        });

        let app = Arc::new(app);
        let router = router(Arc::clone(&app));
        let (mut body, client_id) = open_connection(&router).await;

        let (status, _) =
            post_subscription_update(&router, &client_id, &["skip/me", "keep/me"]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        app.realtime_broker().broadcast("skip/me?", "dropped");
        app.realtime_broker().broadcast("keep/me?", "kept");

        let frame = next_frame(&mut body).await;
        assert_eq!(
            frame,
            format!("id:{client_id}\nevent:keep/me\ndata:kept\n\n"),
            "the skipped frame must not be written; the next one must be"
        );
        assert_eq!(
            app.realtime_broker().total_clients(),
            1,
            "skipping a frame must keep the connection open"
        );
    }

    #[tokio::test]
    async fn message_hook_error_closes_the_stream_and_unregisters_the_client() {
        let mut app = test_app().await;
        let seen_id = Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_id_hook = Arc::clone(&seen_id);
        app.hooks_mut().on_realtime_message.bind(move |event| {
            *seen_id_hook.lock().unwrap() = Some(event.client_id.clone());
            Box::pin(async { Err(ferrobase_core::hooks::hook_error("blocked by message hook")) })
        });

        let app = Arc::new(app);
        let response = router(Arc::clone(&app))
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/realtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );

        let mut body = response.into_body();
        assert!(next_frame_or_end(&mut body).await.is_none());
        let client_id = seen_id
            .lock()
            .unwrap()
            .clone()
            .expect("hook saw the client");
        assert_eq!(app.realtime_broker().total_clients(), 0);
        assert!(!app.realtime_broker().contains(&client_id));
    }

    #[tokio::test]
    async fn subscribe_unknown_client_is_404() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"clientId":"nope","subscriptions":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            r#"{"data":{},"message":"Missing or invalid client id.","status":404}"#
        );
    }

    #[tokio::test]
    async fn subscribe_blank_client_is_validation_error() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"subscriptions":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            value["message"],
            "Something went wrong while processing your request."
        );
        assert_eq!(value["data"]["clientId"]["code"], "validation_required");
        assert_eq!(value["data"]["clientId"]["message"], "Cannot be blank.");
    }

    async fn post_subscribe(
        content_type: Option<&str>,
        body: Body,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = HttpRequest::builder().method("POST").uri("/api/realtime");
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let response = test_router()
            .await
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(&bytes).unwrap_or_default()
        };
        (status, value)
    }

    #[tokio::test]
    async fn subscribe_empty_body_is_a_validation_error() {
        // Go's `BindBody` returns nil for `ContentLength == 0`, leaving the
        // zero-value form, so the request fails `clientId` validation.
        // `oneshot` bypasses the HTTP client, so set the header a real
        // empty request carries.
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_LENGTH, "0")
                    .body(Body::from(""))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["data"]["clientId"]["code"], "validation_required");
    }

    /// A POST without a body at all (no `Content-Length`, no `Transfer-Encoding`)
    /// is Go's `Request.ContentLength == 0` fast path: `BindBody` is a no-op and
    /// validation rejects the blank `clientId`, not the missing content type.
    #[tokio::test]
    async fn subscribe_without_any_body_is_a_validation_error() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["data"]["clientId"]["code"], "validation_required");
    }

    #[tokio::test]
    async fn subscribe_accepts_case_insensitive_json_names() {
        let (status, value) = post_subscribe(
            Some("application/json; charset=utf-8"),
            Body::from(r#"{"CLIENTID":"nope","SUBSCRIPTIONS":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["message"], "Missing or invalid client id.");
    }

    #[tokio::test]
    async fn subscribe_accepts_urlencoded_and_multipart_forms() {
        let (status, value) = post_subscribe(
            Some("application/x-www-form-urlencoded"),
            Body::from("clientId=nope&subscriptions=users%2F1"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["message"], "Missing or invalid client id.");

        let boundary = "ferrobase-test-boundary";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"clientId\"\r\n\r\nnope\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"subscriptions\"\r\n\r\nusers/1\r\n\
             --{boundary}--\r\n"
        );
        let (status, value) = post_subscribe(
            Some(&format!("multipart/form-data; boundary={boundary}")),
            Body::from(body),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["message"], "Missing or invalid client id.");
    }

    #[tokio::test]
    async fn subscribe_rejects_unsupported_content_types() {
        let (status, value) = post_subscribe(
            Some("text/plain"),
            Body::from(r#"{"clientId":"nope","subscriptions":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["data"], json!({}));
        assert_eq!(
            value["message"],
            "Something went wrong while processing your request."
        );
    }

    /// Unsupported/missing content types above ~1 KiB are left unread so the
    /// connection is aborted (Go's `net/http` behaviour); small payloads are
    /// drained and receive the identical 400.
    #[tokio::test]
    async fn subscribe_unsupported_large_body_is_not_drained() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .header(header::CONTENT_LENGTH, 12 * 1024 * 1024)
                    .body(Body::from(vec![b'x'; 12 * 1024 * 1024]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.headers().get(header::CONNECTION).unwrap(),
            "close",
            "large unsupported payload must abort the connection"
        );

        // Same body size with JSON keeps the normal 400 response (and is
        // drained), matching the oracle's `application/json` contract.
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, 12 * 1024 * 1024)
                    .body(Body::from(vec![b'x'; 12 * 1024 * 1024]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get(header::CONNECTION).is_none());

        // A small unsupported payload is drained and answered like Go.
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .header(header::CONTENT_LENGTH, 512)
                    .body(Body::from(vec![b'x'; 512]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get(header::CONNECTION).is_none());
    }

    /// Go's 4 KiB `bufio.Reader`: 3988 bytes of body fit the buffer after the
    /// 108-byte head of the probe request, so the 400 is delivered (the router
    /// is driven without a socket here, so there is no abort handle).
    #[tokio::test]
    async fn subscribe_unsupported_body_at_go_boundary_is_a_400() {
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::HOST, "127.0.0.1:62001")
                    .header(header::CONTENT_LENGTH, 3988)
                    .body(Body::from(vec![b'a'; 3988]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.len(), 88);
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            r#"{"data":{},"message":"Something went wrong while processing your request.","status":400}"#
        );
    }

    /// A form body of exactly 10 MiB + 1 is fully read by Go's `ParseForm`
    /// before it errors, so the response is the generic 400 (not a validation
    /// envelope and not an aborted connection).
    #[tokio::test]
    async fn subscribe_form_body_over_ten_mib_is_a_generic_400() {
        let size = 10 * 1024 * 1024 + 1;
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::CONTENT_LENGTH, size)
                    .body(Body::from(vec![b'a'; size]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.len(), 88);
    }

    /// A form body longer than 10 MiB + 1 leaves a remainder that `net/http`
    /// drains on a keep-alive connection (`maxPostHandlerReadBytes`), so the
    /// generic 400 keeps the connection reusable.
    #[tokio::test]
    async fn subscribe_form_body_above_ten_mib_plus_one_drains_remainder() {
        let size = 10 * 1024 * 1024 + 2;
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::CONTENT_LENGTH, size)
                    .body(Body::from(vec![b'a'; size]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get(header::CONNECTION).is_none());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.len(), 88);
    }

    /// With `Connection: close` the remainder is not drained: the response asks
    /// to close and the socket path aborts it (Go's unread-body reset).
    #[tokio::test]
    async fn subscribe_form_body_above_ten_mib_plus_one_aborts() {
        let size = 10 * 1024 * 1024 + 2;
        let response = test_router()
            .await
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::CONNECTION, "close")
                    .header(header::CONTENT_LENGTH, size)
                    .body(Body::from(vec![b'a'; size]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers().get(header::CONNECTION).unwrap(), "close");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.len(), 88);
    }

    #[tokio::test]
    async fn subscribe_keeps_go_validation_envelopes() {
        let (status, value) = post_subscribe(
            Some("application/json"),
            Body::from(format!(
                r#"{{"clientId":"{}","subscriptions":["{}"]}}"#,
                "x".repeat(256),
                "y".repeat(2501)
            )),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // `clientId` is validated before `subscriptions`, like Go's
        // `ValidateStruct` field order.
        assert_eq!(
            value["data"]["clientId"]["code"],
            "validation_length_out_of_range"
        );
        assert_eq!(
            value["data"]["clientId"]["message"],
            "The length must be between 1 and 255."
        );
        assert_eq!(
            value["data"]["clientId"]["params"],
            json!({"max": 255, "min": 1})
        );
    }
}
