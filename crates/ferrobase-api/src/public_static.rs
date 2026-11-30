//! Static files from `--publicDir` served at `/`.
//!
//! This mirrors PocketBase's `apis.Static(os.DirFS(publicDir), indexFallback)`
//! route (the default `examples/base` app):
//!
//! * only `GET`/`HEAD` are served; all other methods keep the API's 404 envelope;
//! * directories redirect to their trailing-slash form and render their
//!   `index.html`;
//! * `.../index.html` redirects to its directory form;
//! * missing paths fall back to the root `index.html` when `--indexFallback` is
//!   enabled, and return PocketBase's `File not found.` 404 otherwise;
//! * unmatched `/api/*` paths are served here too: Go's catch-all
//!   `GET /{path...}` runs after every API route, so an unregistered
//!   `GET /api/...` (e.g. `GET /api/files/token`) resolves against the public
//!   directory exactly like any other path. This includes serving a file that
//!   happens to live under `<publicDir>/api/`; the API routes themselves are
//!   matched first by the router, so a registered route is never shadowed;
//! * `/_` (the embedded dashboard) is never served from the public directory,
//!   matching Go's separate `GET /_/{path...}` UI route.
//!
//! Responses follow Go's `http.ServeContent`: extension/sniffed `Content-Type`,
//! `Last-Modified`, `Accept-Ranges: bytes`, RFC 7232 preconditions
//! (`If-Match`/`If-Unmodified-Since` -> `412`, `If-Modified-Since`/
//! `If-None-Match: *` -> `304`) and single `Range` requests. No `Cache-Control`
//! is emitted, exactly like the upstream static route.

use std::path::Path;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use percent_encoding::percent_decode_str;

use crate::error::ApiError;
use crate::files::{EmptyUnboundedBody, Precondition, check_preconditions_for_headers};

/// Serves the request from the configured public directory, or returns the
/// PocketBase 404 envelope.
pub(crate) async fn dispatch(app: &ferrobase_core::App, request: Request) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return not_found();
    }

    let is_head = request.method() == Method::HEAD;
    let raw_path = request.uri().path();
    let Some(decoded) = percent_decode_str(raw_path).decode_utf8().ok() else {
        return not_found();
    };
    if is_reserved(&decoded) {
        return not_found();
    }

    let config = app.config();
    let index_fallback = config.index_fallback;

    let Some(relative) = normalize_relative(&decoded) else {
        return fallback_or_not_found(
            &config.public_dir,
            index_fallback,
            "..",
            request.headers(),
            is_head,
        )
        .await;
    };
    // Re-check after cleaning so `//_/...` or `/a/../_/...` cannot reach a
    // dashboard decoy either.
    if is_reserved(&format!("/{relative}")) {
        return not_found();
    }

    let public_dir = &config.public_dir;
    let mut file_path = public_dir.join(&relative);
    let mut metadata = match tokio::fs::metadata(&file_path).await {
        Ok(metadata) => metadata,
        Err(_) => {
            return fallback_or_not_found(
                public_dir,
                index_fallback,
                &relative,
                request.headers(),
                is_head,
            )
            .await;
        }
    };

    if metadata.is_dir() {
        if !raw_path.ends_with('/') {
            return redirect_to(&safe_redirect_path(&format!("{raw_path}/")));
        }
        file_path = file_path.join("index.html");
        metadata = match tokio::fs::metadata(&file_path).await {
            Ok(metadata) => metadata,
            Err(_) => {
                return fallback_or_not_found(
                    public_dir,
                    index_fallback,
                    &relative,
                    request.headers(),
                    is_head,
                )
                .await;
            }
        };
    } else if raw_path.ends_with('/') {
        let trimmed = raw_path.trim_end_matches('/');
        if !trimmed.is_empty() {
            return redirect_to(&safe_redirect_path(trimmed));
        }
    } else if let Some(stripped) = raw_path.strip_suffix("index.html") {
        return redirect_to(&safe_redirect_path(stripped));
    }

    serve_file(&file_path, &metadata, request.headers(), is_head).await
}

/// PocketBase serves its catch-all static route last, so any unregistered path
/// (including `/api/...`) can be answered from `pb_public`. The embedded
/// dashboard (`/_`) is the one prefix with its own later wildcard route and
/// must never be answered from the public directory.
fn is_reserved(path: &str) -> bool {
    path == "/_" || path.starts_with("/_/")
}

/// Lexically cleans a URL path into an `fs`-safe relative path.
///
/// Rejects NUL/backslashes and paths that escape above the public root, which
/// makes `os.DirFS.Open` fail in Go (and therefore triggers the fallback/404).
fn normalize_relative(path: &str) -> Option<String> {
    if path.contains('\0') || path.contains('\\') {
        return None;
    }

    let mut segments: Vec<&str> = Vec::new();
    for segment in path.trim_start_matches('/').split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    Some(segments.join("/"))
}

/// Missing-file behavior: SPA fallback to the root `index.html`, else 404.
async fn fallback_or_not_found(
    public_dir: &Path,
    index_fallback: bool,
    filename: &str,
    headers: &HeaderMap,
    is_head: bool,
) -> Response {
    if index_fallback && filename != "index.html" {
        let index = public_dir.join("index.html");
        if let Ok(metadata) = tokio::fs::metadata(&index).await
            && metadata.is_file()
        {
            return serve_file(&index, &metadata, headers, is_head).await;
        }
    }
    not_found()
}

fn not_found() -> Response {
    ApiError::file_not_found().into_response()
}

fn redirect_to(location: &str) -> Response {
    Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header(header::LOCATION, location)
        .header(header::CONTENT_LENGTH, 0)
        .body(Body::empty())
        .expect("static redirect response is valid")
}

/// Collapses leading `//`/`\\` so a crafted path cannot become an open
/// redirect (`safeRedirectPath` in Go's `apis/base.go`).
fn safe_redirect_path(path: &str) -> String {
    let bytes = path.as_bytes();
    if path.len() > 1 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\') {
        return format!("/{}", path.trim_start_matches(['/', '\\']));
    }
    path.to_owned()
}

/// Serves one file with Go `http.ServeContent`-compatible headers.
async fn serve_file(
    path: &Path,
    metadata: &std::fs::Metadata,
    headers: &HeaderMap,
    is_head: bool,
) -> Response {
    let Ok(bytes) = tokio::fs::read(path).await else {
        return not_found();
    };

    let modified = metadata.modified().ok();
    let len = bytes.len();

    // Go's `http.ServeContent` runs the RFC 7232 checks before anything else:
    // `If-Match`/`If-Unmodified-Since` yield `412`, then
    // `If-None-Match`/`If-Modified-Since` yield `304`.
    match check_preconditions_for_headers(headers, modified.map(DateTime::<Utc>::from)) {
        Precondition::Failed => return precondition_failed(modified),
        Precondition::NotModified => return not_modified(modified),
        Precondition::Proceed(_) => {}
    }

    let range = parse_range(headers, modified, len);
    let (status, start, end) = match range {
        RangeResult::Full => (StatusCode::OK, 0, len.saturating_sub(1)),
        RangeResult::Partial { start, end } => (StatusCode::PARTIAL_CONTENT, start, end),
        RangeResult::Unsatisfiable => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .expect("static range response is valid");
        }
    };

    let content_len = if len == 0 { 0 } else { end - start + 1 };
    let content_type = content_type_for(path, &bytes[..bytes.len().min(512)]);
    let body = if is_head {
        Body::empty()
    } else if status == StatusCode::PARTIAL_CONTENT {
        Body::from(bytes[start..=end].to_vec())
    } else {
        Body::from(bytes)
    };

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, content_len)
        .header(header::ACCEPT_RANGES, "bytes");

    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    if let Some(modified) = modified {
        builder = builder.header(header::LAST_MODIFIED, httpdate::fmt_http_date(modified));
    }

    builder.body(body).expect("static file response is valid")
}

/// The bytes used for content sniffing when the extension is unknown.
fn content_type_for(path: &Path, sniff: &[u8]) -> String {
    if let Some(content_type) = mime_guess::from_path(path).first_raw() {
        if content_type.starts_with("text/") && !content_type.contains("charset") {
            return format!("{content_type}; charset=utf-8");
        }
        return content_type.to_owned();
    }

    if sniff.is_empty() || sniff.iter().all(|byte| is_text_byte(*byte)) {
        "text/plain; charset=utf-8".to_owned()
    } else {
        "application/octet-stream".to_owned()
    }
}

fn is_text_byte(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | b'\r') || (0x20..=0x7e).contains(&byte) || byte >= 0x80
}

/// Go's `http.ServeContent` `412 Precondition Failed` reply: an empty body with
/// `Content-Length: 0` and the `Last-Modified` header the static handler set
/// before serving.
fn precondition_failed(modified: Option<SystemTime>) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::PRECONDITION_FAILED)
        .header(header::CONTENT_LENGTH, 0);
    if let Some(modified) = modified {
        builder = builder.header(header::LAST_MODIFIED, httpdate::fmt_http_date(modified));
    }
    builder
        .body(Body::empty())
        .expect("static 412 response is valid")
}

/// Go's `writeNotModified`: no `Content-Type`, `Content-Length`,
/// `Content-Encoding` or `Accept-Ranges` (the latter is only set once
/// `ServeContent` starts writing the representation). `Last-Modified` stays
/// because static responses carry no `ETag`.
fn not_modified(modified: Option<SystemTime>) -> Response {
    let mut builder = Response::builder().status(StatusCode::NOT_MODIFIED);
    if let Some(modified) = modified {
        builder = builder.header(header::LAST_MODIFIED, httpdate::fmt_http_date(modified));
    }
    // `Body::empty()` has an exact size hint of 0, which makes axum re-add
    // `content-length: 0`; use an empty body with an unknown size hint instead.
    builder
        .body(Body::new(EmptyUnboundedBody))
        .expect("static 304 response is valid")
}

enum RangeResult {
    Full,
    Partial { start: usize, end: usize },
    Unsatisfiable,
}

fn parse_range(headers: &HeaderMap, modified: Option<SystemTime>, len: usize) -> RangeResult {
    let Some(value) = header_str(headers, header::RANGE) else {
        return RangeResult::Full;
    };
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeResult::Full;
    };
    // Multiple ranges would require a multipart/byteranges body; serve the
    // whole representation instead, which is valid for a range request.
    if spec.contains(',') {
        return RangeResult::Full;
    }
    if !if_range_allows(headers, modified) {
        return RangeResult::Full;
    }

    let Some((start, end)) = spec.split_once('-') else {
        return RangeResult::Unsatisfiable;
    };
    if len == 0 {
        return RangeResult::Unsatisfiable;
    }

    if start.is_empty() {
        let Ok(suffix) = end.parse::<usize>() else {
            return RangeResult::Unsatisfiable;
        };
        if suffix == 0 {
            return RangeResult::Unsatisfiable;
        }
        let start = len.saturating_sub(suffix);
        return RangeResult::Partial {
            start,
            end: len - 1,
        };
    }

    let Ok(start) = start.parse::<usize>() else {
        return RangeResult::Unsatisfiable;
    };
    if start >= len {
        return RangeResult::Unsatisfiable;
    }

    let end = if end.is_empty() {
        len - 1
    } else {
        match end.parse::<usize>() {
            Ok(end) if end >= start => end.min(len - 1),
            _ => return RangeResult::Unsatisfiable,
        }
    };

    RangeResult::Partial { start, end }
}

fn if_range_allows(headers: &HeaderMap, modified: Option<SystemTime>) -> bool {
    let Some(if_range) = header_str(headers, header::IF_RANGE) else {
        return true;
    };
    let Some(modified) = modified else {
        return false;
    };
    httpdate::parse_http_date(if_range.trim())
        .is_ok_and(|date| date + Duration::from_secs(1) >= modified)
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}
