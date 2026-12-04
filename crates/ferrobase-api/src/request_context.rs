//! Builds the framework-neutral [`ferrobase_core::RequestContext`] for request
//! hooks (PocketBase's `e.Request`).
//!
//! PocketBase's request events embed `*router.Event`, so a handler reads the
//! live `*http.Request` (method, URL, headers, cookies, remote address, body,
//! multipart files) through `e.Request`. Ferrobase's core has no HTTP stack, so
//! this module snapshots the request once per HTTP request and the API attaches
//! it to the request-level events (`event.request`).
//!
//! The snapshot is deliberately read-only and cheap:
//!
//! * the method, path, the first value of every query parameter and **every
//!   line** of every header (Go's `http.Header` is `map[string][]string`, so a
//!   proxy that appends a second `X-Forwarded-For` row produces two entries),
//! * the cookies parsed from the `Cookie` header,
//! * the remote IP: the TCP peer address from `ConnectInfo<SocketAddr>` when
//!   the router installed it, rendered like Go's `netip.Addr.StringExpanded`
//!   (PocketBase's `e.RemoteIP()`). Forwarded headers are *not* consulted
//!   here: `RequestContext::real_ip` applies the configured trusted-proxy
//!   headers when the event has an app handle (PocketBase's `e.RealIP()`),
//! * the raw body bytes when the caller already read them (a handler that
//!   parses the body inside the hook chain's default element passes `None`),
//! * the staged upload descriptors the endpoint already parsed (batch; the
//!   record create/update endpoints parse a multipart form before the request
//!   hook so `find_uploaded_files(field)` matches there too).
//!
//! Every helper here is `pub(crate)`: the context is part of the public event
//! payload, the builder is an API detail.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use ferrobase_core::RequestContext;

use crate::records::RequestInfo;

/// Builds the request snapshot of a live HTTP request.
///
/// `body` is the raw submitted bytes when the caller already read (or copied)
/// them; the record create/update handlers parse the body later, so they pass
/// `None`.
pub(crate) fn from_request(request: &Request, body: Option<&[u8]>) -> RequestContext {
    RequestContext::new_with_header_values(
        request.method().as_str(),
        request.uri().path(),
        query_map(request.uri().query()),
        header_values(request.headers()),
        cookie_map(request.headers()),
        remote_ip(request.extensions()),
        body.map(<[u8]>::to_vec),
    )
}

/// Builds the request snapshot after the request was split into parts.
///
/// Batch and settings split the request to read the body first; the parts still
/// carry everything the snapshot needs.
pub(crate) fn from_parts(parts: &Parts, body: Option<&[u8]>) -> RequestContext {
    RequestContext::new_with_header_values(
        parts.method.as_str(),
        parts.uri.path(),
        query_map(parts.uri.query()),
        header_values(&parts.headers),
        cookie_map(&parts.headers),
        remote_ip(&parts.extensions),
        body.map(<[u8]>::to_vec),
    )
}

/// The shared request snapshot an event carries.
///
/// Events hold `Option<Arc<RequestContext>>` (the same context reaches every
/// handler of the request); `None` means the path has no HTTP request.
pub(crate) fn shared(request: Option<&RequestInfo>) -> Option<Arc<RequestContext>> {
    request.and_then(|info| info.hook_request.clone())
}

/// First value per query parameter, in the same shape as
/// `RequestInfo::from_http` (Go's `url.Values.Get`).
fn query_map(raw: Option<&str>) -> BTreeMap<String, String> {
    let mut query = BTreeMap::new();
    if let Some(raw) = raw {
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            query.entry(key.into_owned()).or_insert(value.into_owned());
        }
    }
    query
}

/// Every line of every header, keyed by its lowercased name and kept in
/// submission order (Go's `http.Header`, `map[string][]string`).
///
/// This is deliberately **not** Go's `Header.Get` view: repeating a header name
/// is not merged, so a proxy that appends a second `X-Forwarded-For` line
/// produces two entries. [`ferrobase_core::RequestContext::real_ip`] reads the
/// last line exactly like PocketBase's `e.RealIP()`, and
/// `RequestContext::header_values` exposes the rest of the shape to handlers.
fn header_values(headers: &HeaderMap) -> BTreeMap<String, Vec<String>> {
    let mut result: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in headers {
        let Ok(value) = value.to_str() else {
            continue;
        };
        result
            .entry(name.as_str().to_ascii_lowercase())
            .or_default()
            .push(value.to_owned());
    }
    result
}

/// Cookies parsed from the `Cookie` header (`name=value; name2=value2`).
///
/// Go's `Request.Cookie` skips malformed pairs, so an entry without `=` is
/// ignored instead of failing the request.
fn cookie_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut cookies = BTreeMap::new();
    for header in headers.get_all(axum::http::header::COOKIE) {
        let Ok(raw) = header.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let pair = pair.trim();
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            cookies
                .entry(name.to_owned())
                .or_insert_with(|| value.trim().to_owned());
        }
    }
    cookies
}

/// PocketBase's `e.RemoteIP()`: the TCP peer address, never a forwarded header.
///
/// PocketBase splits `Request.RemoteAddr` and renders the address with
/// `netip.Addr.StringExpanded`, so IPv6 is expanded (`2001:db8::1` becomes
/// `2001:0db8:0000:0000:0000:0000:0000:0001`) and an IPv4 peer stays dotted.
/// Forwarded headers are ignored on purpose; `RequestContext::real_ip`
/// (PocketBase's `e.RealIP()`) applies the configured trusted proxies.
fn remote_ip(extensions: &axum::http::Extensions) -> Option<String> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| expanded_ip(connect_info.0.ip()))
}

/// Renders one connection address like Go's `netip.Addr.StringExpanded`.
///
/// Go's `net` stack reports an IPv4 client as a 4-byte address even on a
/// dual-stack listener, so the Rust `SocketAddr` may still arrive as the
/// IPv4-mapped `::ffff:a.b.c.d`; collapsing it to the dotted form keeps the two
/// stacks observably identical. A native IPv6 address expands to all eight
/// zero-padded groups with no `::` compression, exactly like
/// `StringExpanded` (`tools/router/event.go:94-98`).
fn expanded_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ipv4) => ipv4.to_string(),
        IpAddr::V6(ipv6) => match ipv6.to_ipv4_mapped() {
            Some(ipv4) => ipv4.to_string(),
            None => {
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
        },
    }
}
